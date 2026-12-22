//! Views, functions and synonyms by name, also those of another database.
//!
//! The names in a module belong to the database of the module, and the common
//! table expressions of the query that uses it are not visible there.
use pockettsql_types::collation::Name;
use pockettsql_parser::{StmtList, SystemTimeClause, WindowSpec};
use super::group_windows::children;
use super::*;

pub(crate) struct Module {
    pub meta: ModuleMeta,
    pub definition: Stmt,
    /// It belongs to another database.
    pub foreign: bool,
}

impl Module {
    /// Functions with several statements run in the current database.
    pub(crate) fn require_local(&self, name: &ObjectName) -> Result<(), SqlError> {
        if self.foreign {
            return Err(SqlError::internal(format!(
                "Function '{}' of another database is unsupported because it is not a single query or expression.", name.display())));
        }
        Ok(())
    }
}

impl BindContext<'_> {
    /// The storage name of the database in `name` when it is another one that exists.
    fn other_catalog(&self, name: &ObjectName) -> Option<String> {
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
        if database.is_some() || !self.ctes.is_empty() {
            let mut names = ModuleNames { ctx: self, database, ctes: Vec::new() };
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
        Ok(Some(Module { meta, definition, foreign }))
    }
}

/// Give the names in a module the parts that they need outside of it.
struct ModuleNames<'a> {
    ctx: &'a BindContext<'a>,
    database: Option<&'a str>,
    ctes: Vec<String>,
}

impl ModuleNames<'_> {
    fn table(&self, name: &mut ObjectName) {
        let table = name.table_name();
        if name.parts.len() == 1 {
            if table.starts_with(['#', '@']) || self.ctes.iter().any(|cte| cte.same_name(table)) {
                return;
            }
            if self.database.is_some() || self.ctx.ctes.contains_key(&table.name_key()) {
                name.parts.insert(0, "dbo".into());
            }
        }
        if let (2, Some(database)) = (name.parts.len(), self.database) {
            name.parts.insert(0, database.to_owned());
        }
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
                self.table(&mut object);
                *value = object.quoted();
            },
            _ => {}
        }
    }

    fn select(&mut self, query: &mut SelectStmt) {
        let outer = self.ctes.len();
        for cte in &mut query.ctes {
            self.ctes.push(cte.name.clone());
            self.select(&mut cte.query);
        }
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
                self.function(name);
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
            Expr::JsonObjectAgg { key, value, .. } => self.exprs([key.as_mut(), value.as_mut()]),
            Expr::JsonArrayAgg { value, order_by, .. } => {
                self.expr(value);
                self.order(order_by);
            }
            _ => {}
        }
        self.exprs(children(expr));
    }

    /// The statements of a function that can become an expression.
    fn body(&mut self, body: &mut StmtList) {
        *body = body.iter().cloned().map(|mut stmt| {
            match &mut stmt {
                Stmt::BeginEnd(inner) => self.body(inner),
                Stmt::Declare(items) => self.exprs(items.iter_mut().filter_map(|item| item.init.as_mut())),
                Stmt::SetVar { value, .. } | Stmt::Return(Some(value)) => self.expr(value),
                _ => {}
            }
            stmt
        }).collect();
    }
}
