//! The columns of the first result set of a batch, found without running it.
//! `sp_describe_first_result_set` and the functions
//! `sys.dm_exec_describe_first_result_set[_for_object]` show them.

use super::group_windows::children;
use super::grouping::has_aggregate;
use super::*;
use pockettsql_parser::ResultSetsSpec;

const FAILS_EVERYWHERE: &str = "The metadata could not be determined because every code path results in an error; see previous errors for some of these.";
const DOES_NOT_COMPILE: &str = "The batch could not be analyzed because of compile errors.";
/// Procedures and dynamic text can name each other without an end.
const MAX_DEPTH: usize = 32;

#[derive(Debug, Clone, Default)]
struct Origin {
    /// Schema, table and column of the stored value.
    source: Option<(String, String, String)>,
    row_version: bool,
    in_key: bool,
    updateable: bool,
    computed: bool,
}

impl Origin {
    fn expression(computed: bool) -> Self {
        Self { computed, ..Self::default() }
    }
}

#[derive(Debug, Clone)]
pub struct DescribedColumn {
    meta: ColumnMeta,
    /// Text of FOR JSON and FOR XML has no origin.
    origin: Option<Origin>,
    hidden: bool,
    order: Option<(i16, bool)>,
    order_length: Option<i16>,
    browse: bool,
}

/// The errors in the order in which the server reports them.
pub struct DescribeFailure(pub Vec<SqlError>);

impl DescribeFailure {
    pub fn into_error(self) -> SqlError {
        self.0.into_iter().reduce(SqlError::followed_by)
            .unwrap_or_else(|| SqlError::new(11529, 16, 1, FAILS_EVERYWHERE))
    }
}

impl From<SqlError> for DescribeFailure {
    fn from(error: SqlError) -> Self {
        let summary = match error.number {
            11509 | 11513 | 11521 | 11525 | 50000 => return Self(vec![error]),
            208 | 2812 => SqlError::new(11529, 16, 1, FAILS_EVERYWHERE),
            _ => SqlError::new(11501, 16, 1, DOES_NOT_COMPILE),
        };
        Self(vec![error, summary])
    }
}

enum Flow {
    Shape(Vec<DescribedColumn>),
    Next,
    Stop,
}

struct DescribeVars<'a> {
    known: HashMap<String, SqlType>,
    /// The table variables that the batch declares.
    tables: HashMap<String, TableMeta>,
    session: &'a dyn SessionVarsView,
}

impl SessionVarsView for DescribeVars<'_> {
    fn get_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
        self.known.get(&name.name_key()).map(|ty| (ty.clone(), SqlValue::Null))
    }
    fn get_sys_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
        self.session.get_sys_var(name)
    }
    fn last_identity(&self) -> Option<i64> {
        None
    }
    fn last_catch_error(&self) -> Option<&SqlError> {
        None
    }
    fn find_temp_table(&self, name: &str) -> Option<TableMeta> {
        self.tables.get(&name.name_key()).cloned().or_else(|| self.session.find_temp_table(name))
    }
    fn temp_tables(&self) -> Vec<TableMeta> {
        self.session.temp_tables()
    }
    fn attach_external_db(&self, db: &str) -> Result<Option<String>, SqlError> {
        self.session.attach_external_db(db)
    }
    fn compat_level(&self) -> i32 {
        self.session.compat_level()
    }
    fn server_level(&self) -> i32 {
        self.session.server_level()
    }
    fn current_database(&self) -> String {
        self.session.current_database()
    }
}

struct Describer<'a> {
    conn: &'a Connection,
    vars: DescribeVars<'a>,
    /// Variables without a declaration.
    undeclared: Vec<String>,
    text: &'a str,
    browse: bool,
    single: bool,
    depth: usize,
    /// The schema of the procedure.
    schema: Option<&'a str>,
}

pub fn describe_batch(
    conn: &Connection,
    session: &dyn SessionVarsView,
    text: &str,
    params: Option<&str>,
    browse: bool,
) -> Result<Vec<DescribedColumn>, DescribeFailure> {
    describe_text(conn, session, text, params, browse, 0)
}

/// The first result set of a procedure.
pub fn describe_module(
    conn: &Connection,
    session: &dyn SessionVarsView,
    object_id: i64,
    browse: bool,
) -> Result<Vec<DescribedColumn>, DescribeFailure> {
    let definition: Option<String> = conn
        .query_row("SELECT definition FROM __sys_modules WHERE object_id = ?1 AND object_type = 'P'", [object_id], |r| r.get(0))
        .ok();
    let Some(definition) = definition else { return Ok(Vec::new()) };
    describe_procedure(conn, session, &definition, browse, 0)
}

fn describe_text(
    conn: &Connection,
    session: &dyn SessionVarsView,
    text: &str,
    params: Option<&str>,
    browse: bool,
    depth: usize,
) -> Result<Vec<DescribedColumn>, DescribeFailure> {
    let batch = pockettsql_parser::parse_batch(text)?;
    let mut known = HashMap::new();
    if let Some(params) = params.filter(|p| !p.trim().is_empty()) {
        // OUTPUT is no part of a declaration.
        let header = format!("CREATE PROCEDURE p {params} AS RETURN");
        if let Some(Stmt::CreateProcedure(p)) = pockettsql_parser::parse_batch(&header)?.statements.first() {
            known.extend(p.params.iter().map(|p| (p.name.trim_start_matches('@').name_key(), p.sql_type.clone())));
        }
    }
    let mut undeclared = Vec::new();
    for (name, ty) in describe_undeclared_parameters_with_conn(conn, text, params).unwrap_or_default() {
        let key = name.trim_start_matches('@').name_key();
        if let std::collections::hash_map::Entry::Vacant(entry) = known.entry(key) {
            undeclared.push(entry.key().clone());
            entry.insert(ty);
        }
    }
    let mut describer = Describer {
        conn, vars: DescribeVars { known, tables: HashMap::new(), session }, undeclared, text, browse, single: batch.statements.len() == 1, depth,
        schema: None,
    };
    describer.run(&batch.statements)
}

fn describe_procedure(
    conn: &Connection,
    session: &dyn SessionVarsView,
    definition: &str,
    browse: bool,
    depth: usize,
) -> Result<Vec<DescribedColumn>, DescribeFailure> {
    let batch = pockettsql_parser::parse_batch(definition)?;
    let Some(Stmt::CreateProcedure(procedure)) = batch.statements.first() else { return Ok(Vec::new()) };
    let known = procedure.params.iter()
        .map(|p| (p.name.trim_start_matches('@').name_key(), p.sql_type.clone()))
        .collect();
    let mut describer = Describer {
        conn, vars: DescribeVars { known, tables: HashMap::new(), session }, undeclared: Vec::new(), text: definition, browse,
        single: procedure.body.len() == 1, depth, schema: procedure.name.schema_name(),
    };
    describer.run(&procedure.body)
}

impl Describer<'_> {
    fn run(&mut self, stmts: &[Stmt]) -> Result<Vec<DescribedColumn>, DescribeFailure> {
        match self.list(stmts)? {
            Flow::Shape(columns) => Ok(columns),
            Flow::Next | Flow::Stop => Ok(Vec::new()),
        }
    }

    fn list(&mut self, stmts: &[Stmt]) -> Result<Flow, DescribeFailure> {
        for (index, stmt) in stmts.iter().enumerate() {
            match self.statement(stmt)? {
                Flow::Next => {}
                Flow::Stop => return Ok(Flow::Stop),
                Flow::Shape(columns) => {
                    // The rest of the batch has to compile as well.
                    for rest in &stmts[index + 1..] {
                        if let Stmt::Select(select) = rest
                            && let Err(error) = bind_select(select, self.conn, &self.vars)
                            && matches!(error.number, 207 | 209 | 4104)
                        {
                            return Err(error.into());
                        }
                    }
                    return Ok(Flow::Shape(columns));
                }
            }
        }
        Ok(Flow::Next)
    }

    fn statement(&mut self, stmt: &Stmt) -> Result<Flow, DescribeFailure> {
        let own = super::module_statement(stmt, self.schema, self.conn, &self.vars);
        match own.as_ref().unwrap_or(stmt) {
            Stmt::Declare(decls) => {
                for decl in decls {
                    self.vars.known.insert(decl.name.trim_start_matches('@').name_key(), decl.sql_type.clone());
                }
                Ok(Flow::Next)
            }
            Stmt::DeclareTable { name, columns, .. } => {
                let name = format!("@{}", name.trim_start_matches('@'));
                self.vars.tables.insert(name.name_key(), declared_table(&name, columns));
                Ok(Flow::Next)
            }
            Stmt::Select(select) if select.body.into_target().is_some() => Ok(Flow::Next),
            Stmt::Select(select) => self.select(select).map(Flow::Shape),
            Stmt::Insert(insert) => self.output(insert.output.as_ref(), &insert.table),
            Stmt::Update(update) => self.output(update.output.as_ref(), &update.target),
            Stmt::Delete(delete) => self.output(delete.output.as_ref(), &delete.target),
            Stmt::Merge(merge) => self.output(merge.output.as_ref(), &merge.target),
            Stmt::BeginEnd(body) | Stmt::While { body, .. } => self.list(body),
            Stmt::If { then_branch, else_branch, .. } => {
                self.either(then_branch, else_branch.as_ref().map_or(&[][..], |list| list))
            }
            Stmt::TryCatch { try_body, catch_body } => self.either(try_body, catch_body),
            Stmt::Exec(exec) => self.exec(exec),
            Stmt::Return(_) | Stmt::Throw(_) => Ok(Flow::Stop),
            _ => Ok(Flow::Next),
        }
    }

    /// Both branches have to give the same types. Different names give none.
    fn either(&mut self, one: &[Stmt], other: &[Stmt]) -> Result<Flow, DescribeFailure> {
        let (mut first, second) = match (self.list(one)?, self.list(other)?) {
            (Flow::Shape(a), Flow::Shape(b)) => (a, b),
            (Flow::Shape(a), _) | (_, Flow::Shape(a)) => return Ok(Flow::Shape(a)),
            (Flow::Stop, Flow::Stop) => return Ok(Flow::Stop),
            _ => return Ok(Flow::Next),
        };
        if first.len() != second.len() || first.iter().zip(&second).any(|(a, b)| a.meta.sql_type != b.meta.sql_type) {
            let text = self.text.trim();
            return Err(SqlError::new(11509, 16, 1, format!(
                "The metadata could not be determined because the statement '{text}' is not compatible with the statement '{text}'.")).into());
        }
        for (a, b) in first.iter_mut().zip(second) {
            if a.meta.name != b.meta.name {
                a.meta.name.clear();
            }
            a.meta.nullable |= b.meta.nullable;
        }
        Ok(Flow::Shape(first))
    }

    fn exec(&mut self, exec: &pockettsql_parser::ExecStmt) -> Result<Flow, DescribeFailure> {
        match &exec.result_sets {
            Some(ResultSetsSpec::None) => return Ok(Flow::Next),
            Some(ResultSetsSpec::Definitions(sets)) => {
                let Some(set) = sets.first() else { return Ok(Flow::Next) };
                return Ok(Flow::Shape(set.iter()
                    .map(|(name, ty, nullable)| described(ColumnMeta::new(name.clone(), ty.clone(), *nullable, false), Some(Origin::default())))
                    .collect()));
            }
            _ => {}
        }
        let dynamic = || SqlError::new(11513, 16, 1, format!(
            "The metadata could not be determined because statement '{}' contains dynamic SQL.  Consider using the WITH RESULT SETS clause to explicitly describe the result set.",
            self.text.trim()));
        if exec.name_variable.is_some() || exec.at_server.is_some() || self.depth >= MAX_DEPTH {
            return Err(dynamic().into());
        }
        let name = exec.proc_name.table_name();
        let columns = if name.same_name("sp_executesql") {
            let argument = |index: usize, name: &str| {
                exec.args.iter().find(|a| a.name.as_deref().is_some_and(|n| n.trim_start_matches('@').same_name(name)))
                    .or_else(|| exec.args.get(index).filter(|a| a.name.is_none()))
                    .map(|a| &a.value)
            };
            let Some(Expr::String { value: text, .. }) = argument(0, "stmt") else { return Err(dynamic().into()) };
            let params = match argument(1, "params") {
                Some(Expr::String { value, .. }) => Some(value.as_str()),
                _ => None,
            };
            describe_text(self.conn, self.vars.session, text, params, self.browse, self.depth + 1)?
        } else if let Some(module) = find_module(self.conn, exec.proc_name.schema_name().unwrap_or("dbo"), name, Some("P"))? {
            describe_procedure(self.conn, self.vars.session, &module.definition, self.browse, self.depth + 1)?
        } else if name.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("sp_") || p.eq_ignore_ascii_case("xp_")) {
            return Err(SqlError::new(50000, 16, 1, format!(
                "PocketTSQL cannot describe the result set of the system procedure '{name}'.")).into());
        } else {
            return Err(SqlError::new(2812, 16, 62, format!(
                "Could not find stored procedure '{}'.", exec.proc_name.parts.join("."))).into());
        };
        Ok(if columns.is_empty() { Flow::Next } else { Flow::Shape(columns) })
    }

    /// The columns of OUTPUT are those of a query over both row images.
    fn output(&mut self, output: Option<&OutputClause>, target: &ObjectName) -> Result<Flow, DescribeFailure> {
        let Some(output) = output.filter(|o| o.into_table.is_none() || !o.client.is_empty()) else { return Ok(Flow::Next) };
        let image = |alias: &str| format!("{} AS {alias}", target.parts.iter()
            .map(|p| format!("[{}]", p.replace(']', "]]"))).collect::<Vec<_>>().join("."));
        let text = format!("SELECT 1 FROM {}, {}", image("inserted"), image("deleted"));
        let mut batch = pockettsql_parser::parse_batch(&text)?.statements.to_vec();
        let Some(Stmt::Select(mut select)) = batch.pop() else { return Ok(Flow::Next) };
        if let SetExpr::Query(query) = &mut select.body {
            query.projection = if output.client.is_empty() { output.items.clone() } else { output.client.clone() };
        }
        self.select(&select).map(Flow::Shape)
    }

    fn select(&mut self, select: &SelectStmt) -> Result<Vec<DescribedColumn>, DescribeFailure> {
        if let SetExpr::Query(query) = &select.body
            && query.projection.iter().any(|item| matches!(item, SelectItem::Expr { expr, .. } if self.depends(&mut expr.clone())))
        {
            return Err(SqlError::new(11521, 16, 1, format!(
                "The metadata could not be determined because statement '{}' uses an undeclared parameter in a context that affects its metadata.",
                self.text.trim())).into());
        }
        let mut bound = bind_select(select, self.conn, &self.vars);
        // TOP and OFFSET take a variable whose type nothing else needs.
        while let Err(error) = &bound
            && error.number == 137
            && let Some(name) = error.message.split('"').nth(1).map(|name| name.trim_start_matches('@').name_key())
            && !self.vars.known.contains_key(&name)
        {
            self.vars.known.insert(name.clone(), SqlType::BigInt);
            self.undeclared.push(name);
            bound = bind_select(select, self.conn, &self.vars);
        }
        let bound = bound.map_err(|error| {
            let temporary = error.number == 208 && error.message.contains("'#");
            if temporary && !self.single {
                SqlError::new(11525, 16, 1, format!(
                    "The metadata could not be determined because statement '{}' uses a temp table.  Metadata discovery only supports temp tables when analyzing a single-statement batch.",
                    self.text.trim()))
            } else {
                error
            }
        })?;
        let nullable = true;
        if select.for_json.is_some() {
            return Ok(vec![described(ColumnMeta::new("JSON_F52E2B61-18A1-11d1-B105-00805F49916B", SqlType::NVarChar(None), nullable, false), None)]);
        }
        if let Some(spec) = &select.for_xml {
            let ty = if spec.type_directive { SqlType::Xml } else { SqlType::NText };
            return Ok(vec![described(ColumnMeta::new("XML_F52E2B61-18A1-11d1-B105-00805F49916B", ty, nullable, false), None)]);
        }
        let origins = self.origins(select, &[], 0).filter(|found| found.len() == bound.columns.len());
        let mut columns = bound.columns.into_iter().enumerate().map(|(index, mut meta)| {
            let origin = origins.as_ref().map_or_else(Origin::default, |found| found[index].1.clone());
            if origin.row_version {
                meta.sql_type = SqlType::RowVersion;
            }
            described(meta, Some(origin))
        }).collect::<Vec<_>>();
        if self.browse {
            self.add_hidden(select, &mut columns)?;
        }
        if !select.order_by.is_empty() {
            for column in &mut columns {
                column.order_length = i16::try_from(select.order_by.len()).ok();
            }
            for (position, item) in select.order_by.iter().enumerate() {
                if let Some(index) = ordered_column(&item.expr, &columns)
                    && columns[index].order.is_none()
                {
                    columns[index].order = i16::try_from(position + 1).ok().map(|n| (n, !item.asc));
                }
            }
        }
        for column in &mut columns {
            column.browse = self.browse;
        }
        Ok(columns)
    }

    /// Whether the type of a value needs a variable without a declaration.
    fn depends(&self, expr: &mut Expr) -> bool {
        match expr {
            Expr::Var(name) => self.undeclared.contains(&name.trim_start_matches('@').name_key()),
            Expr::Cast { .. } | Expr::Convert { .. } | Expr::Subquery(_) => false,
            Expr::Case { when_clauses, else_clause, .. } => {
                when_clauses.iter_mut().any(|(_, value)| self.depends(value))
                    || else_clause.as_mut().is_some_and(|value| self.depends(value))
            }
            other => children(other).into_iter().any(|child| self.depends(child)),
        }
    }

    /// Each column of a query with its name, or nothing when a relation is
    /// not one that this can follow.
    fn origins(&self, select: &SelectStmt, outer: &[Cte], depth: usize) -> Option<Vec<(String, Origin)>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut ctes = outer.to_vec();
        ctes.extend(select.ctes.iter().cloned());
        let query = match &select.body {
            SetExpr::Query(query) => query,
            SetExpr::Parenthesized(inner) => return self.origins(inner, &ctes, depth + 1),
            SetExpr::SetOp { left, .. } => {
                let mut first = left.as_ref();
                while let SetExpr::SetOp { left, .. } = first {
                    first = left;
                }
                let first = SelectStmt { body: first.clone(), ctes: Vec::new(), order_by: Vec::new(), ..select.clone() };
                let names = self.origins(&first, &ctes, depth + 1)?;
                return Some(names.into_iter().map(|(name, _)| (name, Origin::default())).collect());
            }
        };
        let mut relations = Vec::new();
        for factor in query.from.iter().flat_map(TableRef::relations) {
            relations.push(self.relation(factor, &ctes, depth)?);
        }
        let mut out = Vec::new();
        for item in &query.projection {
            match item {
                SelectItem::Wildcard => out.extend(relations.iter().flat_map(|(_, columns)| columns.iter().cloned())),
                SelectItem::QualifiedWildcard(name) => {
                    let (_, columns) = relations.iter().find(|(alias, _)| alias.same_name(name.table_name()))?;
                    out.extend(columns.iter().cloned());
                }
                SelectItem::Expr { expr, alias } => {
                    let (table, column) = match expr {
                        Expr::Ident(name) | Expr::QuotedIdent(name) => (None, name.as_str()),
                        Expr::CompoundIdent(parts) => (
                            parts.len().checked_sub(2).map(|i| parts[i].as_str()),
                            parts.last()?.as_str(),
                        ),
                        other => {
                            let origin = Origin::expression(!has_aggregate(&mut other.clone()));
                            out.push((alias.clone().unwrap_or_default(), origin));
                            continue;
                        }
                    };
                    let origin = relations.iter()
                        .filter(|(alias, _)| table.is_none_or(|t| alias.same_name(t)))
                        .flat_map(|(_, columns)| columns)
                        .find(|(name, _)| name.same_name(column))
                        .map(|(_, origin)| origin.clone())?;
                    out.push((alias.clone().unwrap_or_else(|| column.to_owned()), origin));
                }
            }
        }
        Some(out)
    }

    fn relation(&self, factor: &TableFactor, ctes: &[Cte], depth: usize) -> Option<(String, Vec<(String, Origin)>)> {
        let inner = |select: &SelectStmt, ctes: &[Cte], names: &[String], view: bool| {
            let mut columns = self.origins(select, ctes, depth + 1)?;
            for (index, (name, origin)) in columns.iter_mut().enumerate() {
                if let Some(given) = names.get(index) {
                    name.clone_from(given);
                }
                // Only a view keeps the mark of its expressions.
                if !view && origin.source.is_none() {
                    origin.computed = false;
                }
            }
            Some(columns)
        };
        match factor {
            TableFactor::Table { name, alias, .. } => {
                let shown = alias.clone().unwrap_or_else(|| name.table_name().to_owned());
                if name.parts.len() == 1
                    && let Some(at) = ctes.iter().rposition(|cte| cte.name.same_name(name.table_name()))
                {
                    let cte = &ctes[at];
                    return Some((shown, inner(&cte.query, &ctes[..at], &cte.columns, false)?));
                }
                let schema = name.schema_name().unwrap_or("dbo");
                if let Some(table) = self.vars.find_temp_table(name.table_name())
                    .or_else(|| find_table(self.conn, schema, name.table_name()).ok().flatten())
                {
                    return Some((shown, self.stored(&table)));
                }
                if schema.same_name("sys") || schema.same_name("INFORMATION_SCHEMA") {
                    return None;
                }
                let module = find_module(self.conn, schema, name.table_name(), Some("V")).ok().flatten()?;
                let batch = pockettsql_parser::parse_batch(&module.definition).ok()?;
                let Some(Stmt::CreateView(view)) = batch.statements.first() else { return None };
                let query = super::module_query(&view.query, &view.name, self.conn, &self.vars);
                Some((shown, inner(&query, &[], &view.columns, true)?))
            }
            TableFactor::Derived { query: subquery, alias, columns } => {
                Some((alias.clone(), inner(subquery, ctes, columns, false)?))
            }
            _ => None,
        }
    }

    fn stored(&self, table: &TableMeta) -> Vec<(String, Origin)> {
        let key = self.key(table);
        table.columns.iter().filter(|column| !column.hidden).map(|column| {
            let row_version = column.sql_type == SqlType::RowVersion;
            (column.name.clone(), Origin {
                source: Some((table.schema_name.clone(), table.table_name.clone(), column.name.clone())),
                row_version,
                in_key: key.iter().any(|name| name.same_name(&column.name)),
                updateable: !(row_version || column.is_identity || column.is_computed),
                computed: column.is_computed,
            })
        }).collect()
    }

    /// The columns of the primary key, or of the first other unique index.
    fn key(&self, table: &TableMeta) -> Vec<String> {
        let read = || -> rusqlite::Result<Vec<String>> {
            self.conn.prepare_cached(
                "SELECT c.name FROM __sys_index_columns ic \
                 JOIN __sys_columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
                 WHERE ic.object_id = ?1 AND ic.is_included_column = 0 AND ic.index_id = ( \
                    SELECT i.index_id FROM __sys_indexes i WHERE i.object_id = ?1 AND i.is_unique = 1 \
                    ORDER BY i.is_primary_key DESC, i.index_id LIMIT 1) \
                 ORDER BY ic.key_ordinal")?
                .query_map([table.object_id], |row| row.get(0))?.collect()
        };
        read().unwrap_or_default()
    }

    /// Browse information adds the key and the row version of each table.
    fn add_hidden(&self, select: &SelectStmt, columns: &mut Vec<DescribedColumn>) -> Result<(), SqlError> {
        let SetExpr::Query(query) = &select.body else { return Ok(()) };
        if query.distinct || !query.group_by.is_empty() || query.group_by_sets.is_some()
            || query.projection.iter().any(|item| matches!(item, SelectItem::Expr { expr, .. } if has_aggregate(&mut expr.clone())))
        {
            return Ok(());
        }
        let mut hidden = Vec::new();
        for factor in query.from.iter().flat_map(TableRef::relations) {
            let Some((_, all)) = self.relation(factor, &select.ctes, 0) else { continue };
            let Some((schema, name)) = all.iter().find_map(|(_, o)| o.source.as_ref().map(|(s, t, _)| (s, t))) else { continue };
            let Some(table) = find_table(self.conn, schema, name)? else { continue };
            let versions = table.columns.iter().filter(|c| c.sql_type == SqlType::RowVersion).map(|c| c.name.clone());
            for wanted in self.key(&table).into_iter().chain(versions) {
                let source = (table.schema_name.clone(), table.table_name.clone(), wanted.clone());
                if columns.iter().any(|c| c.origin.as_ref().is_some_and(|o| o.source.as_ref() == Some(&source))) {
                    continue;
                }
                let Some(column) = table.columns.iter().find(|c| c.name == wanted) else { continue };
                let Some((_, origin)) = self.stored(&table).into_iter().find(|(name, _)| *name == wanted) else { continue };
                let mut meta = ColumnMeta::new(wanted, column.sql_type.clone(), column.nullable, column.is_identity)
                    .with_collation(column.collation_name.as_deref());
                meta.user_type = column.user_type;
                hidden.push(DescribedColumn { hidden: true, ..described(meta, Some(origin)) });
            }
        }
        columns.append(&mut hidden);
        Ok(())
    }
}

fn declared_table(name: &str, columns: &[pockettsql_parser::ColumnDef]) -> TableMeta {
    let columns = columns.iter().zip(1..).map(|(column, column_id)| ColumnCatalogMeta {
        column_id,
        name: column.name.clone(),
        sql_type: column.sql_type.clone(),
        nullable: column.nullable.unwrap_or(!column.is_primary_key && column.identity.is_none()),
        is_identity: column.identity.is_some(),
        identity_seed: 1,
        identity_increment: 1,
        is_primary_key: column.is_primary_key,
        is_computed: column.computed_expr.is_some(),
        default_expr: None,
        collation_name: column.collation.clone(),
        masking_function: None,
        period: None,
        hidden: false,
        rowguid: column.is_rowguid,
        user_type: None,
    }).collect();
    TableMeta {
        object_id: 0,
        schema_id: 1,
        schema_name: "dbo".into(),
        table_name: name.into(),
        physical_name: name.into(),
        filegroup: String::new(),
        columns,
        counts_identity: false,
        versioning: pockettsql_catalog::schema::Versioning::Off,
    }
}

fn described(meta: ColumnMeta, origin: Option<Origin>) -> DescribedColumn {
    DescribedColumn { meta, origin, hidden: false, order: None, order_length: None, browse: false }
}

fn ordered_column(expr: &Expr, columns: &[DescribedColumn]) -> Option<usize> {
    let name = match expr {
        Expr::Int(n) => return n.parse::<usize>().ok()?.checked_sub(1).filter(|i| *i < columns.len()),
        Expr::Ident(name) | Expr::QuotedIdent(name) => name.as_str(),
        Expr::CompoundIdent(parts) => parts.last()?.as_str(),
        _ => return None,
    };
    columns.iter().position(|c| c.meta.name.same_name(name)).or_else(|| columns.iter().position(|c| {
        c.origin.as_ref().and_then(|o| o.source.as_ref()).is_some_and(|(_, _, column)| column.same_name(name))
    }))
}

/// The columns that the procedure and the functions share.
const SHARED: [(&str, SqlType, bool); 35] = [
    ("is_hidden", SqlType::Bit, false),
    ("column_ordinal", SqlType::Int, false),
    ("name", SqlType::NVarChar(Some(128)), true),
    ("is_nullable", SqlType::Bit, false),
    ("system_type_id", SqlType::Int, false),
    ("system_type_name", SqlType::NVarChar(Some(128)), true),
    ("max_length", SqlType::SmallInt, false),
    ("precision", SqlType::TinyInt, false),
    ("scale", SqlType::TinyInt, false),
    ("collation_name", SqlType::NVarChar(Some(128)), true),
    ("user_type_id", SqlType::Int, true),
    ("user_type_database", SqlType::NVarChar(Some(128)), true),
    ("user_type_schema", SqlType::NVarChar(Some(128)), true),
    ("user_type_name", SqlType::NVarChar(Some(128)), true),
    ("assembly_qualified_type_name", SqlType::NVarChar(Some(4000)), true),
    ("xml_collection_id", SqlType::Int, true),
    ("xml_collection_database", SqlType::NVarChar(Some(128)), true),
    ("xml_collection_schema", SqlType::NVarChar(Some(128)), true),
    ("xml_collection_name", SqlType::NVarChar(Some(128)), true),
    ("is_xml_document", SqlType::Bit, false),
    ("is_case_sensitive", SqlType::Bit, false),
    ("is_fixed_length_clr_type", SqlType::Bit, false),
    ("source_server", SqlType::NVarChar(Some(128)), true),
    ("source_database", SqlType::NVarChar(Some(128)), true),
    ("source_schema", SqlType::NVarChar(Some(128)), true),
    ("source_table", SqlType::NVarChar(Some(128)), true),
    ("source_column", SqlType::NVarChar(Some(128)), true),
    ("is_identity_column", SqlType::Bit, true),
    ("is_part_of_unique_key", SqlType::Bit, true),
    ("is_updateable", SqlType::Bit, true),
    ("is_computed_column", SqlType::Bit, true),
    ("is_sparse_column_set", SqlType::Bit, true),
    ("ordinal_in_order_by_list", SqlType::SmallInt, true),
    ("order_by_is_descending", SqlType::Bit, true),
    ("order_by_list_length", SqlType::SmallInt, true),
];

fn text(value: impl Into<String>) -> SqlValue {
    SqlValue::String(value.into())
}

fn shared_values(column: &DescribedColumn, ordinal: usize, database: &str, conn: &Connection) -> Vec<SqlValue> {
    let ty = &column.meta.sql_type;
    let (precision, scale) = ty.catalog_precision_scale();
    let collation = has_collation(ty)
        .then(|| column.meta.collation.unwrap_or_else(pockettsql_types::collation::database_collation));
    let case_sensitive = *ty == SqlType::Xml
        || collation.is_some_and(|info| info.is_binary() || info.name.contains("_CS"));
    // Metadata without an origin is unknown and not false.
    let known = |value: fn(&Origin) -> bool| column.origin.as_ref().map_or(SqlValue::Null, |o| SqlValue::Bit(value(o)));
    let source = column.origin.as_ref().filter(|_| column.browse).and_then(|o| o.source.as_ref());
    let mut row = vec![
        SqlValue::Bit(column.hidden),
        SqlValue::Int(i32::try_from(ordinal).unwrap_or(i32::MAX)),
        if column.meta.name.is_empty() { SqlValue::Null } else { text(column.meta.name.clone()) },
        SqlValue::Bit(column.meta.nullable),
        SqlValue::Int(i32::from(ty.system_type_id())),
        text(ty.declared_name()),
        SqlValue::SmallInt(match ty {
            SqlType::Text | SqlType::NText | SqlType::Image => -1,
            _ => ty.max_length_bytes(),
        }),
        SqlValue::TinyInt(precision),
        SqlValue::TinyInt(scale),
        collation.map_or(SqlValue::Null, |info| text(info.name)),
    ];
    match clr_type(ty) {
        Some((id, name, class)) => row.extend([
            SqlValue::Int(id), text("master"), text("sys"), text(name),
            text(format!("Microsoft.SqlServer.Types.{class}, Microsoft.SqlServer.Types, Version=11.0.0.0, Culture=neutral, PublicKeyToken=89845dcd8080cc91")),
        ]),
        None => match column.meta.user_type.and_then(|id| Some((id, pockettsql_catalog::schema::user_type_name(conn, id)?))) {
            Some((id, (schema, name))) => row.extend([
                SqlValue::Int(id), if schema == "sys" { SqlValue::Null } else { text(database) }, text(schema), text(name), SqlValue::Null,
            ]),
            None => row.extend(std::iter::repeat_n(SqlValue::Null, 5)),
        },
    }
    row.extend(std::iter::repeat_n(SqlValue::Null, 4));
    row.extend([SqlValue::Bit(false), SqlValue::Bit(case_sensitive), SqlValue::Bit(false), SqlValue::Null]);
    match source {
        Some((schema, table, name)) => row.extend([text(database), text(schema.clone()), text(table.clone()), text(name.clone())]),
        None => row.extend(std::iter::repeat_n(SqlValue::Null, 4)),
    }
    row.extend([
        if column.origin.is_some() { SqlValue::Bit(column.meta.is_identity) } else { SqlValue::Null },
        if column.browse { known(|o| o.in_key) } else { SqlValue::Null },
        known(|o| o.updateable),
        known(|o| o.computed),
        known(|_| false),
        column.order.map_or(SqlValue::Null, |(n, _)| SqlValue::SmallInt(n)),
        column.order.map_or(SqlValue::Null, |(_, descending)| SqlValue::Bit(descending)),
        column.order_length.map_or(SqlValue::Null, SqlValue::SmallInt),
    ]);
    row
}

fn clr_type(ty: &SqlType) -> Option<(i32, &'static str, &'static str)> {
    Some(match ty {
        SqlType::HierarchyId => (128, "hierarchyid", "SqlHierarchyId"),
        SqlType::Geometry => (129, "geometry", "SqlGeometry"),
        SqlType::Geography => (130, "geography", "SqlGeography"),
        _ => return None,
    })
}

fn has_collation(ty: &SqlType) -> bool {
    ty.is_string() && !matches!(ty, SqlType::Xml | SqlType::Json) || matches!(ty, SqlType::Text | SqlType::NText)
}

/// The type token and the length that a column or a parameter has on the wire.
pub fn wire_type(ty: &SqlType, nullable: bool) -> (i32, i32) {
    let length = i32::from(ty.max_length_bytes());
    let id = i32::from(ty.system_type_id());
    match ty {
        SqlType::Bit => (if nullable { 104 } else { 50 }, 1),
        SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt => (if nullable { 38 } else { id }, length),
        SqlType::Real | SqlType::Float => (if nullable { 109 } else { id }, length),
        SqlType::Money | SqlType::SmallMoney => (if nullable { 110 } else { id }, length),
        SqlType::DateTime | SqlType::SmallDateTime => (if nullable { 111 } else { id }, length),
        SqlType::Decimal { .. } | SqlType::Numeric { .. } => (id, 17),
        SqlType::RowVersion => (173, 8),
        SqlType::Xml => (241, 8100),
        SqlType::SqlVariant => (98, 8009),
        SqlType::HierarchyId => (240, 892),
        SqlType::Geometry | SqlType::Geography => (240, i32::MAX),
        SqlType::Text | SqlType::Image => (id, i32::MAX),
        SqlType::NText => (id, i32::MAX - 1),
        _ if length < 0 => (id, 65535),
        _ => (id, length),
    }
}

/// The result of `sp_describe_first_result_set`.
pub fn description_rows(columns: &[DescribedColumn], database: &str, conn: &Connection) -> (Vec<ColumnMeta>, Vec<Vec<SqlValue>>) {
    let mut names = SHARED.iter().map(|(name, ty, nullable)| ColumnMeta::new(*name, ty.clone(), *nullable, false)).collect::<Vec<_>>();
    names.extend([
        ColumnMeta::new("tds_type_id", SqlType::Int, false, false),
        ColumnMeta::new("tds_length", SqlType::Int, false, false),
        ColumnMeta::new("tds_collation_id", SqlType::Int, true, false),
        ColumnMeta::new("tds_collation_sort_id", SqlType::TinyInt, true, false),
    ]);
    let rows = columns.iter().enumerate().map(|(index, column)| {
        let mut row = shared_values(column, index + 1, database, conn);
        let (id, length) = wire_type(&column.meta.sql_type, column.meta.nullable);
        row.extend([SqlValue::Int(id), SqlValue::Int(length)]);
        if has_collation(&column.meta.sql_type) {
            let [a, b, c, d, sort] = column.meta.collation.unwrap_or_else(pockettsql_types::collation::database_collation).wire();
            row.extend([SqlValue::Int(i32::from_le_bytes([a, b, c, d])), SqlValue::TinyInt(sort)]);
        } else {
            row.extend([SqlValue::Null, SqlValue::Null]);
        }
        row
    }).collect();
    (names, rows)
}

fn error_kind(number: i32) -> (i32, &'static str) {
    match number {
        2812 | 11529 | 50000 => (1, "MISC"),
        11509 => (3, "CONFLICTING_RESULTS"),
        11513 => (4, "DYNAMIC_SQL"),
        11521 => (8, "UNDECLARED_PARAMETER"),
        11525 => (10, "TEMPORARY_TABLE"),
        _ => (2, "SYNTAX"),
    }
}

/// The rows as JSON, and the columns.
pub(super) type DescriptionJson = (String, Vec<(&'static str, SqlType)>);

/// The rows of `sys.dm_exec_describe_first_result_set` as a JSON array of
/// arrays, and the columns. Errors are rows as well.
pub(super) fn description_json(
    outcome: Result<Vec<DescribedColumn>, DescribeFailure>,
    database: &str,
    conn: &Connection,
) -> DescriptionJson {
    let mut columns = SHARED.iter().map(|(name, ty, _)| (*name, ty.clone())).collect::<Vec<_>>();
    columns.extend([
        ("error_number", SqlType::Int),
        ("error_severity", SqlType::Int),
        ("error_state", SqlType::Int),
        ("error_message", SqlType::NVarChar(Some(2048))),
        ("error_type", SqlType::Int),
        ("error_type_desc", SqlType::NVarChar(Some(30))),
    ]);
    let rows: Vec<Vec<SqlValue>> = match outcome {
        Ok(found) => found.iter().enumerate().map(|(index, column)| {
            let mut row = shared_values(column, index + 1, database, conn);
            row.extend(std::iter::repeat_n(SqlValue::Null, 6));
            row
        }).collect(),
        Err(DescribeFailure(errors)) => errors.into_iter().enumerate().map(|(index, error)| {
            let mut row = vec![SqlValue::Null; SHARED.len()];
            row[1] = SqlValue::Int(i32::try_from(index).unwrap_or(i32::MAX));
            let (kind, name) = error_kind(error.number);
            row.extend([
                SqlValue::Int(error.number), SqlValue::Int(i32::from(error.severity)), SqlValue::Int(i32::from(error.state)),
                text(error.message), SqlValue::Int(kind), text(name),
            ]);
            row
        }).collect(),
    };
    let rows = rows.into_iter().map(|row| serde_json::Value::Array(row.into_iter().map(|value| match value {
        SqlValue::Bit(b) => i32::from(b).into(),
        SqlValue::TinyInt(n) => n.into(),
        SqlValue::SmallInt(n) => n.into(),
        SqlValue::Int(n) => n.into(),
        SqlValue::String(s) => s.into(),
        _ => serde_json::Value::Null,
    }).collect())).collect::<Vec<_>>();
    (serde_json::Value::Array(rows).to_string(), columns)
}
