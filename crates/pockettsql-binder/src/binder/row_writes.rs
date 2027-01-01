//! UPDATE and DELETE statements that read more than one plain table: a FROM
//! clause, or a target that is a view, a CTE or a derived table.
//!
//! The FROM clause has the rules of a SELECT. The rows are read first, each
//! with the key of the target row, and the target is then written by key.
use pockettsql_types::collation::Name;
use super::dml::{SetList, SetTarget, UpdateRows, find_view_def, limit_targets, validate_write_columns};
use super::from::lower_table_ref;
use super::group_windows::children;
use super::select::{collect_rls_predicates, lower_ctes_into_prefix};
use super::*;
use super::startup::takes_one_row;
use pockettsql_catalog::schema::HistoryWrite;

/// The rows of an UPDATE or DELETE. SQL Server evaluates each row in turn:
/// first the variables in the order of the SET list, then the columns.
/// A target row that matches several source rows takes the first of them.
pub struct RowPlan {
    /// Reads the row key, the new column values and the source columns.
    /// `/*order*/` marks the place of an index hint when only the target is read.
    pub sql: String,
    /// The ORDER BY clause of a clustered key that descends.
    pub order: String,
    pub params: Vec<SqlValue>,
    /// See [`BoundQuery::startup`].
    pub startup: Option<Box<str>>,
    /// Whether the constants of OUTPUT are evaluated first too.
    pub evaluates_output: bool,
    pub target: TableMeta,
    pub key: &'static str,
    pub(super) target_sql: String,
    pub(super) columns: Vec<String>,
    pub(super) steps: usize,
    pub variables: Vec<(String, SqlType)>,
    /// Variables, followed by the columns that share a value with one.
    pub slots: usize,
    /// The columns that OUTPUT can read besides the row of the target.
    pub source: Vec<ScopeColumn>,
    /// The columns of a view, CTE or derived table, and their base columns.
    pub visible: Option<Vec<(String, Option<String>)>>,
}

impl RowPlan {
    /// The position of the first column value in a row.
    pub fn sql_values_start(&self) -> usize {
        1 + self.steps
    }

    /// The columns that the target takes from each row.
    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    /// The names of these columns in SQL.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Update the target from the values in `temp.<capture>(rid, c0, ...)`.
    pub fn update(&self, capture: &str) -> BoundWrite {
        let Self { target_sql, key, .. } = self;
        // The lock probe takes the text after the first " WHERE ".
        let mut sets = self.columns.iter().enumerate().map(|(i, column)| {
            format!("{column} = (SELECT c{i} FROM temp.{capture}\nWHERE rid = {target_sql}.{key})")
        }).collect::<Vec<_>>().join(", ");
        if sets.is_empty() {
            // The server updates each row, although no column changes.
            sets = format!("{key} = {key}");
        }
        BoundWrite {
            sql: format!("UPDATE {target_sql} SET {sets} WHERE {key} IN (SELECT rid FROM temp.{capture})"),
            ..Default::default()
        }
    }

    pub fn delete(&self, capture: &str) -> BoundWrite {
        let Self { target_sql, key, .. } = self;
        BoundWrite {
            sql: format!("DELETE FROM {target_sql} WHERE {key} IN (SELECT rid FROM temp.{capture})"),
            ..Default::default()
        }
    }
}

/// The table that a statement writes through its target.
pub struct WrittenTable {
    pub table: TableMeta,
    pub name: ObjectName,
    /// The name of the table in the statement or in the view.
    pub written: String,
    /// A view leads to the table, so its permissions do not matter.
    pub through_view: bool,
    /// The table belongs to another database.
    pub foreign: bool,
    /// The views between the target and the table, and whether each is joined.
    pub views: Vec<(ObjectName, bool)>,
    pub checks: Vec<ViewCheck>,
}

/// A view with CHECK OPTION. It must show every row that the statement writes.
pub struct ViewCheck {
    /// Reads the visible rows with the key of their base row.
    pub query: SelectStmt,
    pub key: String,
}

struct Access {
    base: WrittenTable,
    sql: String,
    /// The column with the key of the base row. None is the table itself.
    key: Option<String>,
    columns: Vec<(String, Option<String>)>,
}

impl Access {
    fn column(&self, name: &str) -> Option<&ColumnCatalogMeta> {
        let (_, base) = self.columns.iter().find(|(c, _)| c.same_name(name))?;
        let base = base.as_ref()?;
        self.base.table.columns.iter().find(|c| c.name.same_name(base))
    }
}

/// The position of a relation in the FROM clause, nested joins included.
type Place = usize;

fn places(from: &[TableRef]) -> std::ops::Range<Place> {
    0..from.iter().map(|entry| entry.relations().len()).sum()
}

fn relation(from: &[TableRef], place: Place) -> &TableFactor {
    from.iter().flat_map(TableRef::relations).nth(place).expect("the place comes from this FROM clause")
}

fn relation_mut(from: &mut [TableRef], place: Place) -> &mut TableFactor {
    fn find<'f>(entry: &'f mut TableRef, left: &mut usize) -> Option<&'f mut TableFactor> {
        std::iter::once(&mut entry.factor).chain(entry.joins.iter_mut().map(|j| &mut j.right)).find_map(|factor| match factor {
            TableFactor::Nested(inner) => find(inner, left),
            _ if *left == 0 => Some(factor),
            _ => {
                *left -= 1;
                None
            }
        })
    }
    let mut left = place;
    from.iter_mut().find_map(|entry| find(entry, &mut left)).expect("the place comes from this FROM clause")
}

fn explicit_alias(factor: &TableFactor) -> Option<&str> {
    match factor {
        TableFactor::Table { alias, .. } | TableFactor::TableFunction { alias, .. }
        | TableFactor::Pivot { alias, .. } | TableFactor::Unpivot { alias, .. } => alias.as_deref(),
        TableFactor::Derived { alias, .. } | TableFactor::Values { alias, .. } | TableFactor::XmlNodes { alias, .. } => Some(alias),
        TableFactor::Nested(_) => None,
    }
}

fn exposed_name(factor: &TableFactor) -> &str {
    explicit_alias(factor).unwrap_or(match factor {
        TableFactor::Table { name, .. } | TableFactor::TableFunction { name, .. } => name.table_name(),
        _ => "",
    })
}

fn same_object(a: &ObjectName, b: &ObjectName) -> bool {
    let same = |x: Option<&str>, y: Option<&str>| x.unwrap_or("dbo").same_name(y.unwrap_or("dbo"));
    a.table_name().same_name(b.table_name())
        && same(a.schema_name(), b.schema_name())
        && a.db_name().zip(b.db_name()).is_none_or(|(x, y)| x.same_name(y))
}

/// The relation of the FROM clause that the target names. An alias comes
/// before a table name, and a table without an alias before one with it.
fn find_target(target: &ObjectName, from: &[TableRef]) -> Result<Option<Place>, SqlError> {
    if target.parts.len() == 1
        && let Some(place) = places(from).find(|p| {
            explicit_alias(relation(from, *p)).is_some_and(|a| a.same_name(target.table_name()))
        })
    {
        return Ok(Some(place));
    }
    let same: Vec<Place> = places(from).filter(|p| {
        matches!(relation(from, *p), TableFactor::Table { name, .. } if same_object(name, target))
    }).collect();
    let plain: Vec<Place> = same.iter().copied().filter(|p| explicit_alias(relation(from, *p)).is_none()).collect();
    match (plain.as_slice(), same.as_slice()) {
        ([place], _) | ([], [place]) => Ok(Some(*place)),
        // The name alone is enough for a table of another schema.
        ([], []) if target.parts.len() == 1 => Ok(places(from).find(|p| {
            let factor = relation(from, *p);
            matches!(factor, TableFactor::Table { .. }) && explicit_alias(factor).is_none() && exposed_name(factor).same_name(target.table_name())
        })),
        ([], []) => Ok(None),
        _ => Err(SqlError::new(8154, 16, 1, format!("The table '{}' is ambiguous.", target.display()))),
    }
}

/// A target outside the FROM clause cannot share its name with a relation there.
fn check_exposed_names(target: &ObjectName, alias: Option<&str>, from: &[TableRef]) -> Result<(), SqlError> {
    if find_target(target, from)?.is_some() {
        return Ok(());
    }
    for other in from.iter().flat_map(TableRef::relations).filter(|_| alias.is_none()) {
        let (shown, name) = (target.display(), target.table_name());
        if explicit_alias(other).is_some_and(|other| other.same_name(name)) {
            return Err(SqlError::new(1012, 16, 1, format!(
                "The correlation name '{name}' has the same exposed name as table '{shown}'.")));
        }
        if let TableFactor::Table { name: other, alias: None, .. } = other && other.table_name().same_name(name) {
            return Err(SqlError::new(1013, 16, 1, format!(
                "The objects \"{shown}\" and \"{}\" in the FROM clause have the same exposed names. Use correlation names to distinguish them.",
                other.display())));
        }
    }
    Ok(())
}

/// The FROM clause with the target in it, and the position of the target.
fn with_target(target: &ObjectName, alias: Option<&str>, from: &[TableRef], hints: &[String]) -> Result<(Vec<TableRef>, Place), SqlError> {
    let mut from = from.to_vec();
    if let Some(place) = find_target(target, &from)? {
        return Ok((from, place));
    }
    from.insert(0, TableRef {
        factor: TableFactor::Table {
            name: target.clone(), system_time: None, tablesample: None, hints: hints.to_vec(), alias: alias.map(str::to_owned),
        },
        joins: Vec::new(),
    });
    Ok((from, 0))
}

/// The FROM clause with the target in it, and the name that exposes the target.
pub fn from_with_target(
    target: &ObjectName, alias: Option<&str>, from: &[TableRef],
) -> Result<(Vec<TableRef>, String), SqlError> {
    let (from, place) = with_target(target, alias, from, &[])?;
    let name = exposed_name(relation(&from, place)).to_owned();
    Ok((from, name))
}

/// The table or view that the target names. None is a CTE or another
/// relation of the FROM clause.
pub fn named_target<'a>(
    target: &'a ObjectName, from: &'a [TableRef], ctes: &[Cte],
) -> Result<Option<&'a ObjectName>, SqlError> {
    let name = match find_target(target, from)?.map(|p| relation(from, p)) {
        Some(TableFactor::Table { name, .. }) => name,
        Some(_) => return Ok(None),
        None => target,
    };
    let cte = name.parts.len() == 1 && ctes.iter().any(|c| c.name.same_name(name.table_name()));
    Ok((!cte).then_some(name))
}

/// The alias of a target that is the only relation of the statement. Such a
/// statement needs no FROM clause.
pub fn sole_target<'a>(target: &ObjectName, from: &'a [TableRef]) -> Option<(&'a ObjectName, Option<&'a String>)> {
    let [TableRef { factor: TableFactor::Table { name, system_time: None, tablesample: None, alias, .. }, joins }] = from else {
        return None;
    };
    (joins.is_empty() && find_target(target, from).ok()?.is_some()).then_some((name, alias.as_ref()))
}

/// The queries that a set operation combines, and its operators.
fn set_operands<'a>(body: &'a SetExpr, queries: &mut Vec<&'a QuerySpec>, operators: &mut Vec<(SetOp, bool)>) {
    match body {
        SetExpr::Query(q) => queries.push(q),
        SetExpr::Parenthesized(inner) => set_operands(&inner.body, queries, operators),
        SetExpr::SetOp { op, all, left, right } => {
            operators.push((*op, *all));
            set_operands(left, queries, operators);
            set_operands(right, queries, operators);
        }
    }
}

/// Find the base table behind a target, and add its row key to every query
/// between them.
struct Opener<'c, 'a> {
    ctx: &'c BindContext<'a>,
    /// Only `*` of a query matters, not a write.
    reads: bool,
    /// The target as the statement names it.
    shown: String,
    derived: bool,
    /// A view, instead of a CTE or a derived table, leads to the table.
    through_view: bool,
    /// A query around the current relation joins it with another one.
    joined: bool,
    insert: bool,
    views: Vec<(ObjectName, bool)>,
    checks: Vec<ViewCheck>,
    depth: usize,
}

impl Opener<'_, '_> {
    fn not_updatable(&self, view: i32, derived: i32, reason: &str) -> SqlError {
        let shown = &self.shown;
        if self.derived {
            SqlError::new(derived, 16, 1, format!("Derived table '{shown}' is not updatable because {reason}."))
        } else {
            SqlError::new(view, 16, 1, format!("View or function '{shown}' is not updatable because {reason}."))
        }
    }

    fn computed(&self) -> SqlError {
        if self.derived {
            return self.not_updatable(4406, 4421, "a column of the derived table is derived or constant");
        }
        SqlError::new(4406, 16, 1, format!(
            "Update or insert of view or function '{}' failed because it contains a derived or constant field.", self.shown))
    }

    fn grouped(&self) -> SqlError {
        let reason = "it contains aggregates, or a DISTINCT or GROUP BY clause, or PIVOT or UNPIVOT operator";
        if self.derived {
            return self.not_updatable(4403, 4418, reason);
        }
        SqlError::new(4403, 16, 1, format!("Cannot update the view or function '{}' because {reason}.", self.shown))
    }

    fn open(mut self, factor: &mut TableFactor, ctes: &mut [Cte], wanted: Option<&[String]>) -> Result<Access, SqlError> {
        let mut access = self.relation(factor, ctes, wanted)?;
        access.base.checks = self.checks;
        Ok(access)
    }

    /// `wanted` has the columns that an UPDATE sets. None is a DELETE.
    fn relation(&mut self, factor: &mut TableFactor, ctes: &mut [Cte], wanted: Option<&[String]>) -> Result<Access, SqlError> {
        let qualifier = exposed_name(factor).to_owned();
        match factor {
            TableFactor::Table { name, .. } => {
                if let Some(at) = cte_position(name, ctes) {
                    let (before, rest) = ctes.split_at_mut(at);
                    return self.query(&mut rest[0].query, &mut rest[0].columns, before, wanted);
                }
                match self.ctx.resolve_table_or_view(name) {
                    Ok((sql, _, Some(table))) => Ok(Access {
                        sql, key: None,
                        columns: table.columns.iter().map(|c| (c.name.clone(), Some(c.name.clone()))).collect(),
                        base: WrittenTable {
                            table, name: name.clone(), written: name.display(), through_view: self.through_view,
                            views: std::mem::take(&mut self.views),
                            checks: Vec::new(),
                            foreign: name.db_name().is_some_and(|db| !db.same_name(&self.ctx.vars.current_database())),
                        },
                    }),
                    Ok(_) => Err(SqlError::new(259, 16, 1, "Ad hoc updates to system catalogs are not allowed.")),
                    Err(missing) => {
                        let Some(view) = self.view(name)? else { return Err(missing) };
                        self.through_view = true;
                        self.views.push((name.clone(), self.joined));
                        let (mut query, mut columns) = (view.query, view.columns);
                        let access = self.query(&mut query, &mut columns, &mut [], wanted)?;
                        if view.check_option && let Some(key) = &access.key {
                            self.checks.push(ViewCheck { query: (*query).clone(), key: key.clone() });
                        }
                        *factor = TableFactor::Derived { query, alias: qualifier, columns };
                        Ok(access)
                    }
                }
            }
            TableFactor::Derived { query, columns, .. } => self.query(query, columns, ctes, wanted),
            TableFactor::Values { .. } => Err(self.computed()),
            TableFactor::Pivot { .. } | TableFactor::Unpivot { .. } => Err(self.grouped()),
            _ => Err(SqlError::invalid_object(&self.shown)),
        }
    }

    /// The error of a write to a relation that combines several queries.
    fn set_operation(&self, body: &SetExpr, columns: &[String], ctes: &[Cte], wanted: Option<&[String]>) -> SqlError {
        let mut queries = Vec::new();
        let mut operators = Vec::new();
        set_operands(body, &mut queries, &mut operators);
        let unknown = queries.first().and_then(|q| {
            let outputs = output_columns(q, columns, &self.relations(&q.from, ctes));
            wanted?.iter().find(|name| !outputs.iter().any(|(column, _)| column.same_name(name)))
        });
        if let Some(name) = unknown {
            return SqlError::invalid_column(name);
        }
        let reason = "the definition contains a UNION operator";
        if self.derived {
            return if self.insert || wanted.is_some() { self.computed() } else { self.not_updatable(4426, 4417, reason) };
        }
        if operators.iter().any(|(op, _)| *op != SetOp::Union) {
            return self.grouped();
        }
        let mut tables: Vec<&ObjectName> = queries.iter().flat_map(|q| &q.from).flat_map(TableRef::relations)
            .filter_map(|factor| if let TableFactor::Table { name, .. } = factor { Some(name) } else { None }).collect();
        if operators.iter().any(|(_, all)| !all) || tables.is_empty() {
            return if self.insert || wanted.is_some() || tables.is_empty() {
                self.computed()
            } else {
                SqlError::new(4426, 16, 1, format!("View '{}' is not updatable because {reason}.", self.shown))
            };
        }
        let database = self.ctx.vars.current_database();
        let view = self.views.last().map_or(self.shown.as_str(), |(name, _)| name.table_name());
        let schema = self.views.last().and_then(|(name, _)| name.schema_name()).unwrap_or("dbo");
        while let Some(table) = tables.pop() {
            if tables.iter().any(|other| same_object(other, table)) {
                return SqlError::new(4442, 16, 7, format!(
                    "UNION ALL view '{database}.{schema}.{view}' is not updatable because base table '[{database}].[{}].[{}]' is used multiple times.",
                    table.schema_name().unwrap_or("dbo"), table.table_name()));
            }
        }
        SqlError::new(4436, 16, 12, format!(
            "UNION ALL view '{database}.{schema}.{view}' is not updatable because a partitioning column was not found."))
    }

    fn query(
        &mut self, query: &mut SelectStmt, columns: &mut Vec<String>, ctes: &mut [Cte], wanted: Option<&[String]>,
    ) -> Result<Access, SqlError> {
        let ctes = if query.ctes.is_empty() { ctes } else { query.ctes.as_mut_slice() };
        let SetExpr::Query(q) = &mut query.body else { return Err(self.set_operation(&query.body, columns, ctes, wanted)) };
        let names = self.relations(&q.from, ctes);
        let outputs = output_columns(q, columns, &names);
        let grouped = q.distinct || !q.group_by.is_empty() || q.group_by_sets.is_some() || q.having.is_some()
            || q.projection.iter().any(|item| matches!(item, SelectItem::Expr { expr, .. } if has_aggregate(&mut expr.clone())));
        let several = || self.not_updatable(4405, 4420, "the modification affects multiple base tables");
        let mut place = None;
        let mut inner = Vec::new();
        for name in wanted.unwrap_or_default() {
            let (_, source) = outputs.iter().find(|(c, _)| c.same_name(name))
                .ok_or_else(|| SqlError::invalid_column(name))?;
            let (at, column) = source.as_ref().ok_or_else(|| self.computed())?;
            if place.is_some_and(|p| p != *at) {
                return Err(several());
            }
            place = Some(*at);
            inner.push(column.clone());
        }
        if grouped {
            return Err(self.grouped());
        }
        if wanted.is_none() && names.len() > 1 {
            // The server names a derived table like a view here.
            return Err(SqlError::new(4405, 16, 1, format!(
                "View or function '{}' is not updatable because the modification affects multiple base tables.", self.shown)));
        }
        let Some(place) = place.or_else(|| names.first().map(|(p, ..)| *p)) else { return Err(self.computed()) };
        self.joined |= names.len() > 1;
        let access = self.relation(relation_mut(&mut q.from, place), ctes, wanted.is_some().then_some(&inner))?;

        let qualifier = exposed_name(relation(&q.from, place)).to_owned();
        if access.key.is_some() {
            // The key of the inner query must not become a column of this one.
            q.projection = std::mem::take(&mut q.projection).into_iter().flat_map(|item| expand(item, &names)).collect();
        }
        self.depth += 1;
        let key = format!("__tgt_rowid_{}", self.depth);
        q.projection.push(SelectItem::Expr {
            expr: Expr::CompoundIdent(vec![qualifier, access.key.clone().unwrap_or_else(|| "__pockettsql_tgt_rowid".into())]),
            alias: Some(key.clone()),
        });
        if !columns.is_empty() {
            columns.push(key.clone());
        }
        let columns = outputs.into_iter().map(|(name, source)| {
            let base = source.filter(|(at, _)| *at == place).and_then(|(_, c)| access.column(&c).map(|c| c.name.clone()));
            (name, base)
        }).collect();
        Ok(Access { key: Some(key), columns, ..access })
    }

    fn view(&self, name: &ObjectName) -> Result<Option<CreateViewStmt>, SqlError> {
        let name = self.ctx.resolve_synonym_target(name)?.unwrap_or_else(|| name.clone());
        find_view_def(self.ctx, &name)
    }

    /// Every relation with its name and its columns.
    fn relations(&self, from: &[TableRef], ctes: &[Cte]) -> Vec<(Place, String, Vec<String>)> {
        from.iter().flat_map(TableRef::relations).enumerate()
            .map(|(place, r)| (place, exposed_name(r).to_owned(), self.columns_of(r, ctes)))
            .collect()
    }

    fn columns_of(&self, factor: &TableFactor, ctes: &[Cte]) -> Vec<String> {
        match factor {
            TableFactor::TableFunction { name, .. } if self.reads => ["IF", "TF"].iter()
                .find_map(|kind| self.ctx.find_named_module(name, Some(kind)).ok().flatten())
                .and_then(|meta| self.ctx.kept_columns(name, &meta).ok()).unwrap_or_default(),
            TableFactor::Table { name, .. } => {
                if let Some(at) = cte_position(name, ctes) {
                    return self.query_columns(&ctes[at].query, &ctes[at].columns, &ctes[..at]);
                }
                if let Ok((_, columns, _)) = self.ctx.resolve_table_or_view(name) {
                    return columns.into_iter().filter(|c| !(self.reads && c.hidden)).map(|c| c.name).collect();
                }
                self.view(name).ok().flatten().map(|v| self.query_columns(&v.query, &v.columns, &[])).unwrap_or_default()
            }
            TableFactor::Derived { query, columns, .. } => self.query_columns(query, columns, ctes),
            TableFactor::Values { columns, .. } => columns.clone(),
            _ => Vec::new(),
        }
    }

    /// Replace every `*` by its columns. Returns the names of the first query, or None when
    /// the columns of a relation are not known here.
    fn write_out(&self, body: &mut SetExpr, ctes: &[Cte]) -> Option<Vec<String>> {
        match body {
            SetExpr::Query(q) => {
                let names = self.relations(&q.from, ctes);
                if names.iter().any(|(_, _, columns)| columns.is_empty()) {
                    return None;
                }
                let columns = output_columns(q, &[], &names).into_iter().map(|(name, _)| name).collect();
                q.projection = std::mem::take(&mut q.projection).into_iter().flat_map(|item| expand(item, &names)).collect();
                Some(columns)
            }
            SetExpr::SetOp { left, right, .. } => {
                let columns = self.write_out(left, ctes)?;
                self.write_out(right, ctes)?;
                Some(columns)
            }
            SetExpr::Parenthesized(query) => {
                let ctes = if query.ctes.is_empty() { ctes } else { &query.ctes.clone() };
                self.write_out(&mut query.body, ctes)
            }
        }
    }

    fn query_columns(&self, query: &SelectStmt, columns: &[String], ctes: &[Cte]) -> Vec<String> {
        if !columns.is_empty() {
            return columns.to_vec();
        }
        let ctes = if query.ctes.is_empty() { ctes } else { &query.ctes };
        let mut body = &query.body;
        loop {
            body = match body {
                SetExpr::Query(q) => {
                    let names = self.relations(&q.from, ctes);
                    return output_columns(q, &[], &names).into_iter().map(|(name, _)| name).collect();
                }
                SetExpr::SetOp { left, .. } => left,
                SetExpr::Parenthesized(s) => &s.body,
            };
        }
    }
}

impl BindContext<'_> {
    /// The names of the columns that a view or function had when it was created or refreshed.
    fn kept_columns(&self, name: &ObjectName, meta: &pockettsql_catalog::ModuleMeta) -> Result<Vec<String>, SqlError> {
        let catalog = self.other_catalog(name).unwrap_or_else(|| "main".into());
        let failed = |e: rusqlite::Error| SqlError::internal(e.to_string());
        let mut names = self.conn.prepare_cached(&format!(
            "SELECT name FROM {}.__sys_columns WHERE object_id = ?1 ORDER BY column_id", sqlite_ident(&catalog))).map_err(failed)?;
        let names = names.query_map([meta.object_id], |row| row.get(0)).map_err(failed)?.collect::<Result<_, _>>();
        names.map_err(failed)
    }

    /// `*` in a view or an inline function gives the columns by place, but only as many as at
    /// the time of its creation and with the names of that time.
    pub(super) fn keep_columns(
        &self, name: &ObjectName, meta: &pockettsql_catalog::ModuleMeta, query: &mut SelectStmt,
    ) -> Result<(), SqlError> {
        if !has_wildcard(&query.body) {
            return Ok(());
        }
        let kept = self.kept_columns(name, meta)?;
        let reader = Opener {
            ctx: self, reads: true, shown: String::new(), derived: false, through_view: false, joined: false, insert: false,
            views: Vec::new(), checks: Vec::new(), depth: 0,
        };
        let mut body = query.body.clone();
        let Some(now) = reader.write_out(&mut body, &query.ctes) else { return Ok(()) };
        if kept.is_empty() || now == kept {
            return Ok(());
        }
        if now.len() < kept.len() {
            return Err(SqlError::new(4502, 16, 1, format!(
                "View or function '{}' has more column names specified than columns defined.", name.display())));
        }
        limit_columns(&mut body, &kept);
        query.body = body;
        Ok(())
    }
}

fn has_wildcard(body: &SetExpr) -> bool {
    match body {
        SetExpr::Query(q) => q.projection.iter().any(|item| matches!(item, SelectItem::Wildcard | SelectItem::QualifiedWildcard(_))),
        SetExpr::SetOp { left, right, .. } => has_wildcard(left) || has_wildcard(right),
        SetExpr::Parenthesized(query) => has_wildcard(&query.body),
    }
}

fn limit_columns(body: &mut SetExpr, names: &[String]) {
    match body {
        SetExpr::Query(q) => {
            q.projection.truncate(names.len());
            for (item, name) in q.projection.iter_mut().zip(names) {
                if let SelectItem::Expr { alias, .. } = item {
                    *alias = Some(name.clone());
                }
            }
        }
        SetExpr::SetOp { left, right, .. } => {
            limit_columns(left, names);
            limit_columns(right, names);
        }
        SetExpr::Parenthesized(query) => limit_columns(&mut query.body, names),
    }
}

fn cte_position(name: &ObjectName, ctes: &[Cte]) -> Option<usize> {
    (name.parts.len() == 1).then(|| ctes.iter().position(|c| c.name.same_name(name.table_name())))?
}

fn has_aggregate(e: &mut Expr) -> bool {
    if let Expr::FunctionCall { name, over: None, .. } = e
        && name.parts.len() == 1
        && matches!(name.table_name().to_ascii_uppercase().as_str(), "COUNT" | "COUNT_BIG" | "SUM" | "AVG" | "MIN" | "MAX"
            | "STDEV" | "STDEVP" | "VAR" | "VARP" | "STRING_AGG" | "CHECKSUM_AGG" | "GROUPING" | "GROUPING_ID" | "APPROX_COUNT_DISTINCT")
    {
        return true;
    }
    children(e).into_iter().any(has_aggregate)
}

type Relations = [(Place, String, Vec<String>)];

/// The columns of a query, and the relation and column behind each of them.
/// None is a computed column.
fn output_columns(q: &QuerySpec, names: &[String], relations: &Relations) -> Vec<(String, Option<(Place, String)>)> {
    let mut out = Vec::new();
    for item in &q.projection {
        match item {
            SelectItem::Expr { expr, alias } => {
                let (qualifier, column) = match expr {
                    Expr::Ident(name) | Expr::QuotedIdent(name) => (None, Some(name)),
                    Expr::CompoundIdent(parts) => (parts.len().checked_sub(2).map(|i| &parts[i]), parts.last()),
                    _ => (None, None),
                };
                let source = column.and_then(|column| relations.iter()
                    .filter(|(_, name, _)| qualifier.is_none_or(|q| q.same_name(name)))
                    .find_map(|(p, _, columns)| columns.iter().find(|c| c.same_name(column)).map(|c| (*p, c.clone()))));
                out.push((alias.clone().or_else(|| column.cloned()).unwrap_or_default(), source));
            }
            wildcard => out.extend(covered(wildcard, relations)
                .flat_map(|(p, _, columns)| columns.iter().map(|c| (c.clone(), Some((*p, c.clone())))))),
        }
    }
    for ((name, _), given) in out.iter_mut().zip(names) {
        name.clone_from(given);
    }
    out
}

fn covered<'r>(item: &'r SelectItem, relations: &'r Relations) -> impl Iterator<Item = &'r (Place, String, Vec<String>)> {
    relations.iter().filter(move |(_, name, _)| match item {
        SelectItem::QualifiedWildcard(q) => q.table_name().same_name(name),
        _ => true,
    })
}

fn expand(item: SelectItem, relations: &Relations) -> Vec<SelectItem> {
    if matches!(item, SelectItem::Expr { .. }) {
        return vec![item];
    }
    covered(&item, relations).flat_map(|(_, name, columns)| columns.iter().map(|c| SelectItem::Expr {
        expr: Expr::CompoundIdent(vec![name.clone(), c.clone()]), alias: None,
    })).collect()
}

/// Find the table that a statement writes, without binding the statement.
pub fn written_table(
    target: &ObjectName, alias: Option<&str>, from: &[TableRef], ctes: &[Cte], wanted: Option<&[String]>,
    conn: &Connection, vars: &dyn SessionVarsView,
) -> Result<WrittenTable, SqlError> {
    let ctx = BindContext::new(conn, vars);
    let (mut from, place) = with_target(target, alias, from, &[])?;
    Ok(open(target, &mut from, place, &mut ctes.to_vec(), wanted, &ctx)?.base)
}

fn open(
    target: &ObjectName, from: &mut [TableRef], place: Place, ctes: &mut [Cte], wanted: Option<&[String]>, ctx: &BindContext<'_>,
) -> Result<Access, SqlError> {
    let joined = places(from).len() > 1;
    let factor = relation_mut(from, place);
    let derived = !matches!(factor, TableFactor::Table { .. });
    Opener { ctx, reads: false, shown: target.display(), derived, through_view: false, joined, insert: false, views: Vec::new(), checks: Vec::new(), depth: 0 }
        .open(factor, ctes, wanted)
}

/// An INSERT into a view or CTE, as an INSERT into the table behind it.
pub struct InsertThrough {
    pub stmt: InsertStmt,
    pub written: WrittenTable,
}

pub fn insert_through(stmt: &InsertStmt, conn: &Connection, vars: &dyn SessionVarsView) -> Result<InsertThrough, SqlError> {
    let ctx = BindContext::new(conn, vars);
    let target = || TableFactor::Table {
        name: stmt.table.clone(), system_time: None, tablesample: None, hints: Vec::new(), alias: None,
    };
    let opener = || Opener {
        ctx: &ctx, reads: false, shown: stmt.table.display(), derived: false, through_view: false, joined: false, insert: true, views: Vec::new(), checks: Vec::new(), depth: 0,
    };
    let reach = |columns: &[String]| opener().open(&mut target(), &mut stmt.ctes.clone(), Some(columns));
    let visible = opener().columns_of(&target(), &stmt.ctes);
    if visible.is_empty() {
        return Err(SqlError::invalid_object(&stmt.table.display()));
    }
    let given = match &stmt.source {
        _ if !stmt.columns.is_empty() => None,
        InsertSource::Values(rows) => rows.first().map(Vec::len),
        InsertSource::Select(query) => Some(bind_select(query, conn, vars)?.columns.len()),
        InsertSource::Exec(_) => Some(visible.len()),
        InsertSource::DefaultValues => None,
    };
    let columns = if given.is_some() {
        let generated = |c: &String| reach(std::slice::from_ref(c)).is_ok_and(|a| a.column(c).is_some_and(|c| c.is_identity));
        visible.iter().filter(|c| !generated(c)).cloned().collect()
    } else {
        stmt.columns.clone()
    };
    if let Some(given) = given.filter(|n| *n != columns.len() && !matches!(stmt.source, InsertSource::Exec(_))) {
        return Err(if given > columns.len() && given <= visible.len() {
            SqlError::new(8101, 16, 1, format!(
                "An explicit value for the identity column in table '{}' can only be specified when a column list is used and IDENTITY_INSERT is ON.",
                stmt.table.display()))
        } else {
            SqlError::new(213, 16, 1, "Column name or number of supplied values does not match table definition.")
        });
    }
    let access = reach(&columns)?;
    let columns = columns.iter().map(|c| access.column(c).map(|c| c.name.clone()).ok_or_else(|| SqlError::invalid_column(c)))
        .collect::<Result<_, _>>()?;
    let output = stmt.output.as_ref().map(|out| base_output(out, &access)).transpose()?;
    let base = &access.base;
    let table = if base.foreign || base.table.object_id <= 0 {
        base.name.clone()
    } else {
        ObjectName::from(vec![base.table.schema_name.clone(), base.table.table_name.clone()])
    };
    Ok(InsertThrough { stmt: InsertStmt { table, columns, output, ctes: Vec::new(), ..stmt.clone() }, written: access.base })
}

/// OUTPUT names the columns of the view or CTE. Read them from the table.
fn base_output(out: &OutputClause, access: &Access) -> Result<OutputClause, SqlError> {
    fn new_column(e: &Expr) -> Option<&String> {
        match e {
            Expr::CompoundIdent(parts) => match parts.as_slice() {
                [.., q, name] if q.eq_ignore_ascii_case("inserted") => Some(name),
                _ => None,
            },
            _ => None,
        }
    }
    fn rename(e: &mut Expr, access: &Access) -> Result<(), SqlError> {
        if let Some(name) = new_column(e) {
            let base = access.column(name).ok_or_else(|| SqlError::invalid_column(name))?.name.clone();
            *e = Expr::CompoundIdent(vec!["inserted".into(), base]);
            return Ok(());
        }
        children(e).into_iter().try_for_each(|e| rename(e, access))
    }
    check_new_columns(out, access)?;
    let mut items = Vec::new();
    for item in &out.items {
        match item {
            SelectItem::Expr { expr, alias } => {
                let alias = alias.clone().or_else(|| new_column(expr).cloned());
                let mut expr = expr.clone();
                rename(&mut expr, access)?;
                items.push(SelectItem::Expr { expr, alias });
            }
            SelectItem::QualifiedWildcard(q) if q.table_name().eq_ignore_ascii_case("inserted") => {
                items.extend(access.columns.iter().filter_map(|(name, base)| Some(SelectItem::Expr {
                    expr: Expr::CompoundIdent(vec!["inserted".into(), base.clone()?]), alias: Some(name.clone()),
                })));
            }
            other => items.push(other.clone()),
        }
    }
    Ok(OutputClause { items, into_table: out.into_table.clone(), client: out.client.clone() })
}

/// The rows that a statement reads.
struct Rows {
    access: Access,
    prefix: String,
    from: String,
    /// The key of the target in a row.
    key: String,
    /// Empty, or starts with WHERE.
    filter: String,
    scope: Vec<ScopeColumn>,
    source: Vec<ScopeColumn>,
    /// See [`RowPlan::order`].
    order: String,
}

struct Statement<'a> {
    target: &'a ObjectName,
    alias: Option<&'a str>,
    from: &'a [TableRef],
    ctes: &'a [Cte],
    filter: Option<&'a Expr>,
    top: Option<&'a TopClause>,
    /// The SET list of an UPDATE.
    sets: &'a [(String, Expr)],
    output: Option<&'a OutputClause>,
    hints: &'a [String],
}

/// An outer join can give a row without a target row.
fn target_can_be_missing(from: &[TableRef], place: Place) -> bool {
    /// None when the relation is not in this entry.
    fn optional(entry: &TableRef, left: &mut usize) -> Option<bool> {
        let factors: Vec<_> = std::iter::once(&entry.factor).chain(entry.joins.iter().map(|j| &j.right)).collect();
        let (at, inside) = factors.into_iter().enumerate().find_map(|(at, factor)| match factor {
            TableFactor::Nested(inner) => optional(inner, left).map(|inside| (at, inside)),
            _ if *left == 0 => Some((at, false)),
            _ => {
                *left -= 1;
                None
            }
        })?;
        Some(inside || entry.joins.iter().enumerate().any(|(n, join)| match join.join_type {
            JoinType::Full => at <= n + 1,
            JoinType::Right => at <= n,
            JoinType::Left | JoinType::OuterApply => at == n + 1,
            _ => false,
        }))
    }
    let mut left = place;
    from.iter().find_map(|entry| optional(entry, &mut left)).unwrap_or(false)
}

impl Statement<'_> {
    fn read(&self, wanted: Option<&[String]>, ctx: &mut BindContext<'_>) -> Result<Rows, SqlError> {
        let (mut from, place) = with_target(self.target, self.alias, self.from, self.hints)?;
        let mut ctes = self.ctes.to_vec();
        let access = open(self.target, &mut from, place, &mut ctes, wanted, ctx)?;
        check_exposed_names(self.target, self.alias, self.from)?;
        let qualifier = exposed_name(relation(&from, place)).to_owned();
        let row = sqlite_ident(&qualifier);
        let key = match &access.key {
            Some(column) => format!("{row}.{}", sqlite_ident(column)),
            None => format!("{row}.{}", access.base.table.storage_rowid()?),
        };
        let (prefix, _) = lower_ctes_into_prefix(&ctes, None, ctx)?;
        let first = ctx.table_aliases.len();
        let mark = ctx.startup.enter();
        let (mut parts, mut scope) = (Vec::new(), Vec::new());
        let mut query = QuerySpec { from, where_clause: self.filter.cloned(), ..Default::default() };
        let facts = super::known::facts(&query, Vec::new(), None, ctx);
        let outer_facts = std::mem::replace(&mut ctx.facts, facts);
        for entry in &query.from {
            let (sql, columns) = lower_table_ref(entry, ctx, &[])?;
            parts.push(sql);
            scope.extend(columns);
        }
        ctx.facts = outer_facts;
        let from = std::mem::take(&mut query.from);
        let secured: Vec<_> = ctx.table_aliases[first..].iter().map(|(q, m)| (Some(q.clone()), m.clone())).collect();
        let mut sql = parts.join(", ");
        let mut conditions = Vec::new();
        if let Some(filter) = self.filter {
            conditions.push(format!("({})", lower_in(Clause::Where, filter, ctx, &scope)?.sql));
        }
        conditions.extend(collect_rls_predicates(&secured, &scope, ctx)?);
        if target_can_be_missing(&from, place) {
            conditions.push(format!("{key} IS NOT NULL"));
        }
        let alone = access.key.is_none() && scope.len() == access.columns.len() && from.len() == 1 && from[0].joins.is_empty();
        let (order, descends) = if alone {
            super::natural_order::target_order(&super::natural_order::Target {
                name: &access.base.name, table: &access.base.table, filter: self.filter, sets: self.sets, top: self.top,
            }, &scope, ctx)?
        } else {
            Default::default()
        };
        if self.top.is_some() || ctx.vars.rowcount_limit() > 0 {
            let filter = if conditions.is_empty() { String::new() } else { format!(" WHERE {}", conditions.join(" AND ")) };
            // A join can give a target more than once.
            let distinct = if alone { "" } else { "DISTINCT " };
            let targets = limit_targets(format!("SELECT {distinct}{key} FROM {sql}{filter}{order}"), self.top, ctx)?;
            if alone {
                conditions = vec![format!("{key} IN ({targets})")];
            } else {
                conditions.push(format!("{key} IN ({targets})"));
            }
        }
        if alone {
            sql.push_str(" /*order*/");
        }
        let filter = if conditions.is_empty() { String::new() } else { format!(" WHERE {}", conditions.join(" AND ")) };
        let tables = ctx.table_aliases[first..].to_vec();
        let query = QuerySpec { from, where_clause: self.filter.cloned(), top: self.top.cloned(), ..Default::default() };
        ctx.end_level(mark, &super::startup::Level {
            query: &query, tables: &tables, scope: &scope, from: &parts, filter: &filter, projection: &[], groups: "", more: true,
        }, Vec::new())?;
        let source = self.output.map(|out| source_columns(out, &qualifier, &access, &scope)).unwrap_or_default();
        Ok(Rows { access, prefix, from: sql, key, filter, scope, source, order: if descends { order } else { String::new() } })
    }
}

/// The new row has no value for a column that a view, CTE or derived table
/// computes.
fn check_new_columns(out: &OutputClause, access: &Access) -> Result<(), SqlError> {
    fn find<'n>(e: &mut Expr, computed: &[&'n str]) -> Option<&'n str> {
        if let Expr::CompoundIdent(parts) = e {
            return match parts.as_slice() {
                [.., q, name] if q.eq_ignore_ascii_case("inserted") => computed.iter().copied().find(|c| c.same_name(name)),
                _ => None,
            };
        }
        children(e).into_iter().find_map(|e| find(e, computed))
    }
    let computed: Vec<&str> = access.columns.iter().filter(|(_, base)| base.is_none()).map(|(name, _)| name.as_str()).collect();
    let used = out.items.iter().find_map(|item| match item {
        SelectItem::Expr { expr, .. } => find(&mut expr.clone(), &computed),
        SelectItem::QualifiedWildcard(q) if q.table_name().eq_ignore_ascii_case("inserted") => computed.first().copied(),
        _ => None,
    });
    used.map_or(Ok(()), |name| Err(SqlError::new(404, 16, 1, format!(
        "The column reference \"inserted.{name}\" is not allowed because it refers to a base table that is not being modified in this statement."))))
}

/// The columns besides the target row that an OUTPUT clause can read.
fn source_columns(out: &OutputClause, target: &str, access: &Access, scope: &[ScopeColumn]) -> Vec<ScopeColumn> {
    fn image(q: &str) -> bool {
        q.eq_ignore_ascii_case("inserted") || q.eq_ignore_ascii_case("deleted")
    }
    fn reads(e: &mut Expr) -> bool {
        match e {
            Expr::Ident(_) | Expr::QuotedIdent(_) => true,
            Expr::CompoundIdent(parts) => parts.len() < 2 || !image(&parts[parts.len() - 2]),
            other => children(other).into_iter().any(reads),
        }
    }
    let of_target = |c: &ScopeColumn| c.qualifier.as_deref().is_some_and(|q| q.same_name(target));
    let mut source: Vec<ScopeColumn> = Vec::new();
    if out.items.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => reads(&mut expr.clone()),
        SelectItem::QualifiedWildcard(q) => !image(q.table_name()),
        SelectItem::Wildcard => false,
    }) {
        source.extend(scope.iter().filter(|c| !of_target(c) && !c.display_name.starts_with("__tgt_rowid_")).cloned());
    }
    // The old value of a column that a view, CTE or derived table computes.
    source.extend(scope.iter().filter(|c| of_target(c)
        && access.columns.iter().any(|(name, base)| base.is_none() && name.same_name(&c.display_name)))
        .map(|c| ScopeColumn { qualifier: Some("deleted".into()), computed_sql: Some(c.sql_ref()), ..c.clone() }));
    source
}

fn visible(access: &Access) -> Option<Vec<(String, Option<String>)>> {
    access.key.is_some().then(|| access.columns.clone())
}

/// SET can name a column with the target of the statement, and with nothing else.
pub(super) fn check_set_qualifier(stmt: &UpdateStmt) -> Result<(), SqlError> {
    stmt.unbound_column.as_ref().map_or(Ok(()), |name| Err(SqlError::new(4104, 16, 1, format!(
        "The multi-part identifier \"{name}\" could not be bound."))))
}

pub fn plan_update(stmt: &UpdateStmt, conn: &Connection, vars: &dyn SessionVarsView) -> Result<RowPlan, SqlError> {
    validate_write_columns(stmt.assignments.iter().map(|(name, _)| name))?;
    let mut ctx = BindContext::new(conn, vars);
    ctx.mark_storage_statement();
    ctx.limit_recursion(stmt.max_recursion);
    let read = Statement {
        target: &stmt.target, alias: stmt.alias.as_deref(), from: &stmt.from, ctes: &stmt.ctes,
        filter: stmt.where_clause.as_ref(), top: stmt.top.as_ref(), sets: &stmt.assignments, output: stmt.output.as_ref(),
        hints: &stmt.hints,
    };
    let rows = read.read(Some(&updated_columns(stmt)), &mut ctx)?;
    let evaluates_output = ctx.startup.counts() && !takes_one_row(stmt.top.as_ref());
    if let Some(out) = &stmt.output {
        check_new_columns(out, &rows.access)?;
    }
    check_set_qualifier(stmt)?;
    let table = &rows.access.base.table;
    table.accepts(HistoryWrite::Update, || vars.current_database())?;
    let set_target = SetTarget {
        meta: table, schema: &table.schema_name, name: &table.table_name,
        encrypted: ctx.table_crypto_map_cached(0, table.object_id).unwrap_or_default().keys().cloned().collect(),
    };
    ctx.store_rows();
    let sets = SetList::bind(stmt, !stmt.var_assignments.is_empty(), &set_target, &rows.scope, &mut ctx,
        |name| rows.access.column(name).cloned())?;
    let mut plan = sets.plan(&UpdateRows {
        prefix: &rows.prefix, key: &rows.key, from: &rows.from, filter: &rows.filter, source: &rows.source,
    }, rows.access.sql.clone(), table.clone(), ctx, stmt)?;
    plan.visible = visible(&rows.access);
    plan.order = rows.order;
    plan.evaluates_output = evaluates_output;
    Ok(plan)
}

/// The columns that an UPDATE changes in its target.
pub fn updated_columns(stmt: &UpdateStmt) -> Vec<String> {
    stmt.assignments.iter().map(|(name, _)| name)
        .chain(stmt.var_assignments.iter().filter_map(|v| v.column.as_ref()))
        .chain(stmt.xml_modifies.iter().map(|(name, _)| name))
        .cloned().collect()
}

pub fn plan_delete(stmt: &DeleteStmt, conn: &Connection, vars: &dyn SessionVarsView) -> Result<RowPlan, SqlError> {
    let mut ctx = BindContext::new(conn, vars);
    ctx.mark_storage_statement();
    ctx.limit_recursion(stmt.max_recursion);
    let read = Statement {
        target: &stmt.target, alias: stmt.alias.as_deref(), from: &stmt.from, ctes: &stmt.ctes,
        filter: stmt.where_clause.as_ref(), top: stmt.top.as_ref(), sets: &[], output: stmt.output.as_ref(),
        hints: &stmt.hints,
    };
    let rows = read.read(None, &mut ctx)?;
    let evaluates_output = ctx.startup.counts() && !takes_one_row(stmt.top.as_ref());
    rows.access.base.table.accepts(HistoryWrite::Delete, || vars.current_database())?;
    let list = std::iter::once(rows.key.clone()).chain(rows.source.iter().map(ScopeColumn::sql_ref)).collect::<Vec<_>>();
    let sql = format!("{}SELECT {} FROM {}{}", rows.prefix, list.join(", "), rows.from, rows.filter);
    Ok(RowPlan {
        sql: super::unread::leave_out_of_write(sql, &mut ctx),
        order: rows.order,
        evaluates_output,
        startup: ctx.finish_write(&rows.access.base.table, None)?,
        params: ctx.params,
        key: rows.access.base.table.storage_rowid()?,
        visible: visible(&rows.access),
        target: rows.access.base.table,
        target_sql: rows.access.sql,
        columns: Vec::new(), steps: 0, variables: Vec::new(), slots: 0,
        source: rows.source,
    })
}

/// A target of MERGE that is a view or a CTE.
pub struct MergeTarget {
    pub base: WrittenTable,
    /// The visible columns, each with its base column. None is a computed column.
    pub columns: Vec<(ScopeColumn, Option<String>)>,
    /// Reads the key of every visible row, and its computed columns.
    pub sql: String,
    pub params: Vec<SqlValue>,
}

/// `written` has the columns that the statement sets.
pub fn plan_merge(
    target: &ObjectName, alias: Option<&str>, ctes: &[Cte], written: &[String], conn: &Connection, vars: &dyn SessionVarsView,
) -> Result<MergeTarget, SqlError> {
    let mut ctx = BindContext::new(conn, vars);
    ctx.mark_storage_statement();
    let read = Statement { target, alias, from: &[], ctes, filter: None, top: None, sets: &[], output: None, hints: &[] };
    let rows = read.read((!written.is_empty()).then_some(written), &mut ctx)?;
    let columns: Vec<_> = rows.access.columns.iter().filter_map(|(name, base)| {
        let column = rows.scope.iter().find(|c| c.display_name.same_name(name))?;
        Some((column.clone(), base.clone()))
    }).collect();
    let list: Vec<String> = std::iter::once(rows.key)
        .chain(columns.iter().filter(|(_, base)| base.is_none()).map(|(c, _)| c.sql_ref())).collect();
    let sql = format!("{}SELECT {} FROM {}{}", rows.prefix, list.join(", "), rows.from, rows.filter);
    Ok(MergeTarget {
        sql: super::unread::leave_out_of_write(sql, &mut ctx),
        base: rows.access.base, columns, params: ctx.params,
    })
}

/// Give every subquery of an expression the common table expressions of its
/// statement.
pub fn give_ctes(e: &mut Expr, ctes: &[Cte]) {
    if let Expr::Subquery(query) | Expr::Exists { subquery: query, .. } | Expr::InSubquery { subquery: query, .. }
        | Expr::QuantifiedCompare { subquery: query, .. } = e
    {
        query.ctes.splice(0..0, ctes.iter().cloned());
    }
    for child in children(e) {
        give_ctes(child, ctes);
    }
}
