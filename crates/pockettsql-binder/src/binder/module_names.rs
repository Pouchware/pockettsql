//! Views, functions and synonyms by name, also those of another database.
//!
//! The names in a module belong to the database of the module, and the common
//! table expressions of the query that uses it are not visible there.
//! A statement that changes another database can run there in the same way.
use pockettsql_types::collation::Name;
use pockettsql_parser::{MergeMatchedAction, MergeWhen, StmtList, SystemTimeClause, WindowSpec};
use super::group_windows::children;
use super::*;

pub(crate) struct Module {
    pub meta: ModuleMeta,
    pub definition: Stmt,
    /// It belongs to another database.
    pub foreign: bool,
}

impl Module {
    /// The definition no longer fits its tables. The error is in the module that names the
    /// lost object, and the statement hears of the module that it uses itself.
    pub(crate) fn broken(&self, mut error: SqlError, name: &ObjectName) -> SqlError {
        if !matches!(error.number, 207 | 208 | 4121 | 8158 | 8159 | 4413) {
            return error;
        }
        let own: std::sync::Arc<str> = self.meta.name.as_str().into();
        let mut used_after_where: Vec<String> = Vec::new();
        {
            let mut cur = Some(&mut error);
            while let Some(err) = cur {
                if err.line < 0 {
                    let lost = err.message.split(['\'', '"']).nth(if err.number == 4121 { 3 } else { 1 }).unwrap_or_default();
                    let lost = lost.rsplit('.').next().unwrap_or_default().to_owned();
                    let line = if err.number == 207 {
                        let key = lost.name_key();
                        if !used_after_where.contains(&key)
                            && let Some(where_line) = line_of_after_where(&self.meta.definition, &lost)
                        {
                            used_after_where.push(key);
                            where_line
                        } else {
                            line_of(&self.meta.definition, &lost, true)
                        }
                    } else {
                        line_of(&self.meta.definition, &lost, false)
                    };
                    err.line = line;
                    err.procedure = Some(std::sync::Arc::clone(&own));
                }
                cur = err.trailing_info.as_deref_mut();
            }
        }
        let unusable = SqlError::new(4413, 16, 1, format!(
            "Could not use view or function '{}' because of binding errors.", name.display()));
        let mut last = &mut error;
        while last.trailing_info.as_ref().is_some_and(|next| next.number != 4413) {
            last = last.trailing_info.as_deref_mut().expect("the condition found it");
        }
        last.trailing_info = Some(Box::new(unusable));
        error
    }

    /// Functions with several statements run in the current database.
    pub(crate) fn require_local(&self, name: &ObjectName) -> Result<(), SqlError> {
        if self.foreign {
            return Err(SqlError::internal(format!(
                "Function '{}' of another database is unsupported because it is not a single query or expression.", name.display())));
        }
        Ok(())
    }
}

/// The line of the definition on which `name` stands after a `WHERE` keyword.
fn line_of_after_where(definition: &str, name: &str) -> Option<i32> {
    let is_part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$');
    let mut in_where = false;
    let mut before = "";
    for (at, line) in (1..).zip(definition.lines()) {
        for word in line.split(|c| !is_part(c)).filter(|word| !word.is_empty()) {
            if word.same_name("WHERE") {
                in_where = true;
            } else if in_where {
                let is_table = before.same_name("FROM") || before.same_name("JOIN");
                if word.same_name(name) && !is_table {
                    return Some(at);
                }
            }
            before = word;
        }
    }
    None
}

/// The line of the definition on which a name stands for the first time.
fn line_of(definition: &str, name: &str, is_column: bool) -> i32 {
    let is_part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$');
    let mut before = "";
    for (at, line) in (1..).zip(definition.lines()) {
        for word in line.split(|c| !is_part(c)).filter(|word| !word.is_empty()) {
            let is_table = before.same_name("FROM") || before.same_name("JOIN");
            if word.same_name(name) && !(is_column && is_table) {
                return at;
            }
            before = word;
        }
    }
    1
}

impl BindContext<'_> {
    /// The storage name of the database in `name` when it is another one that exists.
    pub(super) fn other_catalog(&self, name: &ObjectName) -> Option<String> {
        let database = name.db_name().filter(|db| !db.same_name(&self.vars.current_database()))?;
        self.vars.attach_external_db(database).ok().flatten()
    }

    fn is_other_database(&self, name: &ObjectName) -> bool {
        name.db_name().is_some_and(|db| !db.same_name(&self.vars.current_database()))
    }

    pub(super) fn find_named_synonym(&self, name: &ObjectName) -> Result<Option<String>, SqlError> {
        let schema = name.schema_name().unwrap_or(self.default_schema);
        if self.is_other_database(name) {
            let Some(alias) = self.other_catalog(name) else { return Ok(None) };
            return pockettsql_catalog::schema::find_synonym_in_catalog(self.conn, &alias, schema, name.table_name());
        }
        match self.find_synonym_cached(schema, name.table_name())? {
            None if name.schema_name().is_none() && !schema.eq_ignore_ascii_case("dbo") =>
                self.find_synonym_cached("dbo", name.table_name()),
            found => Ok(found),
        }
    }

    pub(crate) fn find_named_module(&self, name: &ObjectName, kind: Option<&str>) -> Result<Option<ModuleMeta>, SqlError> {
        let schema = name.schema_name().unwrap_or(self.default_schema);
        if self.is_other_database(name) {
            let Some(alias) = self.other_catalog(name) else { return Ok(None) };
            return pockettsql_catalog::schema::find_module_in_catalog(self.conn, &alias, schema, name.table_name(), kind);
        }
        match self.find_module_cached(schema, name.table_name(), kind)? {
            None if name.schema_name().is_none() => self.find_module_cached("dbo", name.table_name(), kind),
            found => Ok(found),
        }
    }

    /// A view or function, ready to become a part of the current statement.
    pub(crate) fn load_module(&self, name: &ObjectName, kind: &str) -> Result<Option<Module>, SqlError> {
        let Some(meta) = self.find_named_module(name, Some(kind))? else { return Ok(None) };
        let batch = pockettsql_parser::parse_batch(&meta.definition)?;
        let Some(mut definition) = batch.statements.first().cloned() else { return Ok(None) };
        let foreign = self.is_other_database(name);
        let database = name.db_name().filter(|_| foreign);
        if database.is_some() || !self.ctes.is_empty() || !meta.schema_name.same_name("dbo") {
            let mut names = ModuleNames { ctx: self, database, schema: &meta.schema_name, ctes: Vec::new() };
            match &mut definition {
                Stmt::CreateView(view) => names.select(&mut view.query),
                Stmt::CreateFunction(function) => match &mut function.kind {
                    FunctionKind::InlineTable { query } => names.select(query),
                    FunctionKind::Scalar { body, .. } => names.body(body),
                    FunctionKind::MultiStatementTable { .. } => {}
                },
                _ => {}
            }
        }
        match &mut definition {
            Stmt::CreateView(view) if view.columns.is_empty() => self.keep_columns(name, &meta, &mut view.query)?,
            Stmt::CreateFunction(pockettsql_parser::CreateFunctionStmt { kind: FunctionKind::InlineTable { query }, .. }) => self.keep_columns(name, &meta, query)?,
            _ => {}
        }
        Ok(Some(Module { meta, definition, foreign }))
    }
}

/// The database that has to run a statement.
pub struct Home {
    pub database: String,
    /// The statement fires triggers there. In its own database it would not.
    pub fires: bool,
}

/// Find the other database in which a statement belongs, because only that one
/// has the triggers and the catalog that it needs.
pub fn statement_home(stmt: &Stmt, conn: &Connection, vars: &dyn SessionVarsView) -> Result<Option<Home>, SqlError> {
    let ctx = BindContext::new(conn, vars);
    let there = |name: &ObjectName| -> Result<Option<(ObjectName, String)>, SqlError> {
        let name = ctx.resolve_synonym_target(name)?.unwrap_or_else(|| name.clone());
        if name.parts.len() != 3 || name.table_name().starts_with(['#', '@']) {
            return Ok(None);
        }
        Ok(ctx.other_catalog(&name).map(|alias| (name, alias)))
    };
    let home = |name: &ObjectName, fires| name.db_name().map(|db| Home { database: db.to_owned(), fires });
    let written = |target: &ObjectName, event: &str, joined: bool, output: &Option<OutputClause>| {
        let Some((name, alias)) = there(target)? else {
            let into = output.as_ref().and_then(|o| o.into_table.as_ref());
            return Ok(match into { Some((into, _)) => there(into)?.and_then(|(name, _)| home(&name, false)), None => None });
        };
        let schema = name.schema_name().unwrap_or("dbo");
        let table = pockettsql_catalog::schema::find_table_in_catalog(conn, &alias, schema, name.table_name())?;
        // What a view writes is not known here.
        let of_table = if table.is_some() { "t.parent_object_id = ?1" } else { "?1 IS NULL" };
        let at = sqlite_ident(&alias);
        let fires: bool = conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {at}.__sys_triggers t WHERE {of_table} AND t.parent_class = 1 AND t.{event} AND NOT t.is_disabled)"),
            [table.as_ref().map(|t| t.object_id)], |r| r.get(0)).map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(if fires || joined || table.is_none() { home(&name, fires) } else { None })
    };
    match stmt {
        Stmt::Insert(i) if !matches!(i.source, InsertSource::Exec(_)) => written(&i.table, "on_insert", false, &i.output),
        Stmt::Insert(i) => Ok(written(&i.table, "on_insert", false, &None)?.filter(|home| home.fires)),
        Stmt::Update(u) => match named_target(&u.target, &u.from, &u.ctes)? {
            Some(target) => written(target, "on_update", !u.from.is_empty(), &u.output),
            None => Ok(None),
        },
        Stmt::Delete(d) => match named_target(&d.target, &d.from, &d.ctes)? {
            Some(target) => written(target, "on_delete", !d.from.is_empty(), &d.output),
            None => Ok(None),
        },
        _ => {
            let target = match stmt {
                Stmt::Merge(m) => Some(&m.target),
                Stmt::Select(q) => q.body.into_target(),
                Stmt::CreateTable(t) => Some(&t.name),
                Stmt::AlterTable(t) => Some(&t.name),
                Stmt::CreateIndex(i) => Some(&i.table),
                Stmt::DropTables { names, .. } => names.first()
                    .filter(|first| names.iter().all(|n| n.db_name().zip(first.db_name()).is_some_and(|(a, b)| a.same_name(b)))),
                Stmt::DropStatistics { targets } => targets.first().map(|(table, _)| table).filter(|_| targets.len() == 1),
                Stmt::DropTable { name, .. } | Stmt::TruncateTable { name, .. } | Stmt::UpdateStatistics { target: name }
                | Stmt::DropIndex { table: Some(name), .. } | Stmt::AlterIndex { table: name, .. }
                | Stmt::CreateStatistics { table: name, .. } | Stmt::DbccCheckIdent { table: name, .. } => Some(name),
                _ => None,
            };
            Ok(match target { Some(target) => there(target)?.and_then(|(name, _)| home(&name, false)), None => None })
        }
    }
}

/// The same statement for a session that has moved to another database.
pub fn moved_statement(stmt: &Stmt, conn: &Connection, vars: &dyn SessionVarsView) -> Stmt {
    let ctx = BindContext::new(conn, vars);
    let database = vars.current_database();
    let mut names = ModuleNames { ctx: &ctx, database: Some(&database), schema: "dbo", ctes: Vec::new() };
    let mut stmt = stmt.clone();
    names.statement(&mut stmt);
    stmt
}

/// A statement of a module in `schema`. The server looks for the tables, views,
/// functions and sequences of a query there first, and then in `dbo`. EXECUTE
/// and DDL statements do not look there. Returns None if nothing changes.
pub fn module_statement(stmt: &Stmt, schema: Option<&str>, conn: &Connection, vars: &dyn SessionVarsView) -> Option<Stmt> {
    let schema = schema.filter(|schema| !schema.same_name("dbo"))?;
    let queries = matches!(stmt, Stmt::Select(_) | Stmt::SelectAssign(_) | Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_)
        | Stmt::Merge(_) | Stmt::If { .. } | Stmt::While { .. } | Stmt::SetVar { .. } | Stmt::Return(Some(_)) | Stmt::Print(_)
        | Stmt::DeclareCursor { .. } | Stmt::SetCursorVar { .. })
        || matches!(stmt, Stmt::Declare(items) if items.iter().any(|item| item.init.is_some()));
    queries.then(|| {
        let ctx = BindContext::new(conn, vars);
        let mut stmt = stmt.clone();
        ModuleNames { ctx: &ctx, database: None, schema, ctes: Vec::new() }.statement(&mut stmt);
        stmt
    })
}

/// The query of the view or inline function `module`.
pub fn module_query<'q>(
    query: &'q SelectStmt, module: &ObjectName, conn: &Connection, vars: &dyn SessionVarsView,
) -> std::borrow::Cow<'q, SelectStmt> {
    use std::borrow::Cow;
    let Some(schema) = module.schema_name().filter(|schema| !schema.same_name("dbo")) else { return Cow::Borrowed(query) };
    let ctx = BindContext::new(conn, vars);
    let mut query = query.clone();
    ModuleNames { ctx: &ctx, database: None, schema, ctes: Vec::new() }.select(&mut query);
    Cow::Owned(query)
}

/// Give the names in a module the parts that they need outside of it.
pub(super) struct ModuleNames<'a> {
    ctx: &'a BindContext<'a>,
    database: Option<&'a str>,
    /// The schema of the module.
    schema: &'a str,
    ctes: Vec<String>,
}

impl<'a> ModuleNames<'a> {
    /// The names of a batch for the schema of a user.
    pub(super) fn of_schema(ctx: &'a BindContext<'a>, schema: &'a str) -> Self {
        Self { ctx, database: None, schema, ctes: Vec::new() }
    }

    /// Whether the schema of the module, if it is not `dbo`, has this object.
    fn owns(&self, name: &str) -> bool {
        if self.schema.same_name("dbo") {
            return false;
        }
        let ctx = self.ctx;
        let Some(database) = self.database else {
            return ctx.find_table_cached(self.schema, name).is_ok_and(|t| t.is_some())
                || ctx.find_module_cached(self.schema, name, None).is_ok_and(|m| m.is_some())
                || ctx.find_synonym_cached(self.schema, name).is_ok_and(|s| s.is_some());
        };
        let full = ObjectName::from(vec![database.to_owned(), self.schema.to_owned(), name.to_owned()]);
        ctx.other_catalog(&full).is_some_and(|alias|
            pockettsql_catalog::schema::find_table_in_catalog(ctx.conn, &alias, self.schema, name).is_ok_and(|t| t.is_some()))
            || ctx.find_named_module(&full, None).is_ok_and(|m| m.is_some())
            || ctx.find_named_synonym(&full).is_ok_and(|s| s.is_some())
    }

    fn table(&self, name: &mut ObjectName) {
        let table = name.table_name();
        if name.parts.len() == 1 {
            if table.starts_with(['#', '@']) || self.ctes.iter().any(|cte| cte.same_name(table)) {
                return;
            }
            if self.ctx.vars.find_temp_table(table).is_none() && self.owns(table) {
                name.parts.insert(0, self.schema.to_owned());
            } else if self.database.is_some() || self.ctx.ctes.contains_key(&table.name_key()) {
                name.parts.insert(0, "dbo".into());
            }
        }
        if let (2, Some(database)) = (name.parts.len(), self.database) {
            name.parts.insert(0, database.to_owned());
        }
    }

    fn table_function(&self, name: &mut ObjectName) {
        if name.parts.len() == 1 && self.owns(name.table_name()) {
            name.parts.insert(0, self.schema.to_owned());
        }
        self.function(name);
    }

    pub(super) fn sequence(&self, name: &mut ObjectName) {
        if name.parts.len() == 1 && !self.schema.same_name("dbo") && self.ctx.has_sequence(self.schema, name.table_name()) {
            name.parts.insert(0, self.schema.to_owned());
        }
        self.table(name);
    }

    /// Built-in functions and methods of columns keep their names.
    fn function(&self, name: &mut ObjectName) {
        if let (2, Some(database)) = (name.parts.len(), self.database) {
            let mut full = name.clone();
            full.parts.insert(0, database.to_owned());
            if matches!(self.ctx.find_named_module(&full, None), Ok(Some(_))) {
                *name = full;
            }
        }
    }

    /// Functions about the current database have the one of the module.
    fn metadata(&self, name: &ObjectName, args: &mut Vec<FunctionArg>) {
        let Some(database) = self.database.filter(|_| name.parts.len() == 1) else { return };
        let text = |value: String| FunctionArg::Expr(Expr::String { value, is_unicode: true });
        let id = || FunctionArg::Expr(Expr::FunctionCall {
            name: ObjectName::single("DB_ID"), distinct: false, args: vec![text(database.to_owned())],
            within_group: None, over: None, ignore_nulls: false,
        });
        match name.table_name().to_ascii_uppercase().as_str() {
            "DB_ID" if args.is_empty() => args.push(text(database.to_owned())),
            "DB_NAME" if args.is_empty() => args.push(id()),
            "OBJECT_NAME" | "OBJECT_SCHEMA_NAME" if args.len() == 1 => args.push(id()),
            "OBJECT_ID" => if let Some(FunctionArg::Expr(Expr::String { value, .. })) = args.first_mut()
                && let Ok(mut object) = pockettsql_parser::parse_object_name(value)
                && object.parts.len() < 3 && !object.table_name().starts_with('#')
            {
                if object.parts.len() == 1 {
                    object.parts.insert(0, "dbo".into());
                }
                self.table(&mut object);
                *value = object.quoted();
            },
            _ => {}
        }
    }

    fn select(&mut self, query: &mut SelectStmt) {
        let outer = self.ctes.len();
        self.with(&mut query.ctes);
        self.set(&mut query.body);
        self.order(&mut query.order_by);
        self.exprs(query.offset.iter_mut().chain(&mut query.fetch));
        self.ctes.truncate(outer);
    }

    fn set(&mut self, set: &mut SetExpr) {
        let q = match set {
            SetExpr::Query(q) => q,
            SetExpr::SetOp { left, right, .. } => {
                self.set(left);
                return self.set(right);
            }
            SetExpr::Parenthesized(query) => return self.select(query),
        };
        if let Some(top) = &mut q.top {
            self.expr(&mut top.expr);
        }
        for item in &mut q.projection {
            if let SelectItem::Expr { expr, .. } = item {
                self.expr(expr);
            }
        }
        for table in &mut q.from {
            self.source(table);
        }
        self.exprs(q.where_clause.iter_mut().chain(&mut q.group_by)
            .chain(q.group_by_sets.iter_mut().flatten().flatten()).chain(&mut q.having));
        for window in &mut q.window_defs {
            self.window(&mut window.spec);
        }
    }

    fn source(&mut self, table: &mut TableRef) {
        self.factor(&mut table.factor);
        for join in &mut table.joins {
            self.factor(&mut join.right);
            self.exprs(&mut join.on);
        }
    }

    fn factor(&mut self, factor: &mut TableFactor) {
        match factor {
            TableFactor::Nested(inner) => self.source(inner),
            TableFactor::Table { name, system_time, tablesample, .. } => {
                self.table(name);
                use SystemTimeClause::*;
                match system_time {
                    Some(AsOf(e)) => self.expr(e),
                    Some(FromTo(a, b) | Between(a, b) | ContainedIn(a, b)) => self.exprs([a, b]),
                    Some(All) | None => {}
                }
                if let Some(sample) = tablesample {
                    self.expr(&mut sample.expr);
                    self.exprs(&mut sample.repeatable);
                }
            }
            TableFactor::Derived { query, .. } => self.select(query),
            TableFactor::Values { rows, .. } => self.exprs(rows.iter_mut().flatten()),
            TableFactor::TableFunction { name, args, .. } => {
                self.table_function(name);
                self.exprs(args);
            }
            TableFactor::XmlNodes { source, xpath, .. } => self.exprs([source, xpath]),
            TableFactor::Pivot { source, agg_col, .. } => {
                self.factor(source);
                self.expr(agg_col);
            }
            TableFactor::Unpivot { source, .. } => self.factor(source),
        }
    }

    fn window(&mut self, window: &mut WindowSpec) {
        self.exprs(&mut window.partition_by);
        self.order(&mut window.order_by);
    }

    fn order(&mut self, order: &mut [OrderByExpr]) {
        self.exprs(order.iter_mut().map(|o| &mut o.expr));
    }

    fn exprs<'e>(&mut self, exprs: impl IntoIterator<Item = &'e mut Expr>) {
        for expr in exprs {
            self.expr(expr);
        }
    }

    fn expr(&mut self, expr: &mut Expr) {
        match expr {
            Expr::Subquery(query) | Expr::Exists { subquery: query, .. } | Expr::InSubquery { subquery: query, .. }
            | Expr::QuantifiedCompare { subquery: query, .. } => self.select(query),
            Expr::FunctionCall { name, args, within_group, over, .. } => {
                self.function(name);
                self.metadata(name, args);
                self.order(within_group.as_deref_mut().unwrap_or_default());
                if let Some(window) = over {
                    self.window(window);
                }
            }
            Expr::NextValueFor { name, over } => {
                self.sequence(name);
                if let Some(window) = over {
                    self.window(window);
                }
            }
            Expr::JsonObjectAgg { key, value, .. } => self.exprs([key.as_mut(), value.as_mut()]),
            Expr::JsonArrayAgg { value, order_by, .. } => {
                self.expr(value);
                self.order(order_by);
            }
            _ => {}
        }
        self.exprs(children(expr));
    }

    fn target(&self, target: &mut ObjectName, from: &[TableRef]) {
        let alias = target.parts.len() == 1 && from.iter().flat_map(TableRef::relations).any(|r| match r {
            TableFactor::Table { name, alias, .. } => alias.as_deref().unwrap_or(name.table_name()).same_name(target.table_name()),
            _ => false,
        });
        if !alias {
            self.table(target);
        }
    }

    fn output(&mut self, output: &mut Option<OutputClause>) {
        if let Some(output) = output {
            if let Some((name, _)) = &mut output.into_table {
                self.table(name);
            }
            for item in output.items.iter_mut().chain(&mut output.client) {
                if let SelectItem::Expr { expr, .. } = item {
                    self.expr(expr);
                }
            }
        }
    }

    fn with(&mut self, ctes: &mut [Cte]) {
        for cte in ctes {
            self.ctes.push(cte.name.clone());
            self.select(&mut cte.query);
        }
    }

    pub(super) fn statement(&mut self, stmt: &mut Stmt) {
        match stmt {
            Stmt::Select(query) => self.select(query),
            Stmt::Print(e) | Stmt::Return(Some(e)) | Stmt::SetVar { value: e, .. }
            | Stmt::If { condition: e, .. } | Stmt::While { condition: e, .. } => self.expr(e),
            Stmt::Declare(items) => self.exprs(items.iter_mut().filter_map(|item| item.init.as_mut())),
            Stmt::DeclareCursor { cursor, .. } | Stmt::SetCursorVar { cursor, .. } => self.select(&mut cursor.query),
            Stmt::SelectAssign(q) => {
                self.with(&mut q.ctes);
                self.exprs(q.top.iter_mut().map(|top| top.expr.as_mut()));
                self.exprs(q.assignments.iter_mut().map(|(_, value)| value));
                for table in &mut q.from {
                    self.source(table);
                }
                self.exprs(q.where_clause.iter_mut().chain(&mut q.group_by)
                    .chain(q.group_by_sets.iter_mut().flatten().flatten()).chain(&mut q.having)
                    .chain(&mut q.offset).chain(&mut q.fetch));
                self.order(&mut q.order_by);
            }
            Stmt::Insert(i) => {
                if let Some(written) = &mut i.written {
                    self.statement(&mut written.stmt);
                }
                self.with(&mut i.ctes);
                self.table(&mut i.table);
                self.output(&mut i.output);
                self.exprs(i.top.iter_mut().map(|top| top.expr.as_mut()));
                match &mut i.source {
                    InsertSource::Values(rows) => self.exprs(rows.iter_mut().flatten()),
                    InsertSource::Select(query) => self.select(query),
                    InsertSource::Exec(_) | InsertSource::DefaultValues => {}
                }
            }
            Stmt::Update(u) => {
                self.with(&mut u.ctes);
                self.target(&mut u.target, &u.from);
                self.output(&mut u.output);
                self.exprs(u.top.iter_mut().map(|top| top.expr.as_mut()));
                self.exprs(u.assignments.iter_mut().map(|(_, value)| value));
                self.exprs(u.var_assignments.iter_mut().map(|v| &mut v.value));
                for table in &mut u.from {
                    self.source(table);
                }
                self.exprs(&mut u.where_clause);
            }
            Stmt::Delete(d) => {
                self.with(&mut d.ctes);
                self.target(&mut d.target, &d.from);
                self.output(&mut d.output);
                self.exprs(d.top.iter_mut().map(|top| top.expr.as_mut()));
                for table in &mut d.from {
                    self.source(table);
                }
                self.exprs(&mut d.where_clause);
            }
            Stmt::Merge(m) => {
                self.with(&mut m.ctes);
                self.table(&mut m.target);
                self.output(&mut m.output);
                self.exprs(m.top.iter_mut().map(|top| top.expr.as_mut()));
                self.factor(&mut m.source);
                self.expr(&mut m.on);
                for clause in &mut m.when_clauses {
                    match clause {
                        MergeWhen::Matched { condition, action } | MergeWhen::NotMatchedBySource { condition, action } => {
                            self.exprs(condition);
                            if let MergeMatchedAction::Update(items) = action {
                                self.exprs(items.iter_mut().map(|(_, value)| value));
                            }
                        }
                        MergeWhen::NotMatchedByTarget { condition, values, .. } => {
                            self.exprs(condition);
                            self.exprs(values);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The statements of a function that can become an expression.
    fn body(&mut self, body: &mut StmtList) {
        *body = body.iter().cloned().map(|mut stmt| {
            match &mut stmt {
                Stmt::BeginEnd(inner) => self.body(inner),
                Stmt::If { condition, then_branch, else_branch } => {
                    self.expr(condition);
                    self.body(then_branch);
                    if let Some(list) = else_branch {
                        self.body(list);
                    }
                }
                other => self.statement(other),
            }
            stmt
        }).collect();
    }
}
