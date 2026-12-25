//! Constants that a statement evaluates before it reads a row.
//!
//! The server computes an expression without columns once, when the statement
//! starts. `SELECT 1 / 0 FROM t WHERE id > 7` fails even if no row matches.
//! SQLite computes it with the first row. The binder therefore collects these
//! expressions from the SQL text of each query, and the session evaluates them
//! first. In this text every operation that can fail is a function call.
//!
//! The server does not evaluate the constants of a query that finds one row by
//! a unique key, that has a condition that is never true, or that has no FROM,
//! and not those inside CASE, COALESCE or NULLIF.
use pockettsql_parser::JoinType;
use pockettsql_types::collation::Name;
use super::grouping::{has_aggregate, parts};
use super::*;

#[derive(Clone, Default)]
pub(crate) struct Startup {
    /// Above zero inside CASE and the like.
    pub(crate) lazy: u32,
    /// Another query decides whether it reads the next select list.
    pub(crate) unread: bool,
    /// OUTPUT can add constants to those of the source.
    pub(super) returns: bool,
    found: Vec<String>,
    /// Constants of a derived table: how a query reads the column, and the SQL.
    columns: Vec<(String, String)>,
    /// The select list of the last query. None is not constant.
    projected: Vec<Option<String>>,
    /// The derived columns that the last query could read, if its constants count.
    last: Option<Vec<(String, String)>>,
    /// The columns that are not NULL in the rows of the last query.
    known: Vec<String>,
    /// Views and derived tables that the current query reads.
    relations: Vec<Derived>,
    /// The unique keys of the last query, as places in its select list.
    keys: Vec<Vec<usize>>,
}

/// A view or a derived table. If a query fixes every column of one of the
/// keys, it finds one row.
#[derive(Clone)]
struct Derived {
    name: String,
    columns: Vec<String>,
    keys: Vec<Vec<String>>,
}

/// The positions of the constants when the binding of a query started.
#[derive(Clone)]
pub(super) struct Mark {
    unread: bool,
    found: usize,
    columns: usize,
    relations: usize,
}

pub(super) struct Level<'a> {
    pub query: &'a QuerySpec,
    pub tables: &'a [(String, TableMeta)],
    pub scope: &'a [ScopeColumn],
    pub from: &'a [String],
    pub filter: &'a str,
    pub projection: &'a [String],
    /// GROUP BY and HAVING.
    pub groups: &'a str,
    /// Whether the caller can add constants of ORDER BY or SET.
    pub more: bool,
}

/// Whether a function takes arguments that the server evaluates only when it
/// needs them.
pub(crate) fn is_lazy(expr: &Expr) -> bool {
    match expr {
        Expr::Case { .. } => true,
        Expr::FunctionCall { name, .. } => name.parts.len() == 1
            && ["COALESCE", "NULLIF", "IIF", "CHOOSE"].iter().any(|f| name.table_name().same_name(f)),
        _ => false,
    }
}

impl Startup {
    /// Whether the last query evaluates its constants first.
    pub(super) fn counts(&self) -> bool {
        self.last.is_some()
    }

    pub(super) fn enter(&mut self) -> Mark {
        Mark {
            unread: std::mem::take(&mut self.unread), found: self.found.len(), columns: self.columns.len(), relations: self.relations.len(),
        }
    }

    /// The constants of subqueries in the select list, which follow the others.
    pub(super) fn split(&mut self, from: usize) -> Vec<String> {
        self.found.split_off(from.min(self.found.len()))
    }

    pub(super) fn len(&self) -> usize {
        self.found.len()
    }

    /// The columns of a derived table have got their names.
    pub(super) fn name_columns(&mut self, columns: &[ScopeColumn]) {
        if let Some(name) = columns.first().and_then(|c| c.qualifier.clone()) {
            let names: Vec<String> = columns.iter().map(|c| c.display_name.clone()).collect();
            let keys = std::mem::take(&mut self.keys).into_iter()
                .filter_map(|key| key.into_iter().map(|at| names.get(at).cloned()).collect()).collect();
            self.relations.push(Derived { name, columns: names, keys });
        }
        let projected = std::mem::take(&mut self.projected);
        for (column, sql) in columns.iter().zip(projected) {
            if let Some(sql) = sql && sql.contains('(') {
                self.columns.push((column.sql_ref(), sql));
            }
        }
    }

    pub(super) fn add_order(&mut self, order: &str) {
        if let Some(columns) = &self.last {
            self.found.extend(constants(&without_replacements(order, &self.known)));
            self.found.extend(used(columns, &[order]));
        }
    }

    /// Values that INSERT converts after it has read them from its query.
    pub(super) fn add_converted(&mut self, aliases: &[String], values: &[String]) {
        if self.last.is_none() { return }
        for (alias, value) in aliases.iter().zip(values) {
            let Some(Some(source)) = self.projected.iter().zip(aliases).find(|(_, a)| *a == alias).map(|(sql, _)| sql) else { continue };
            // An operator binds less than the call around it.
            self.found.extend(constants(&value.replace(alias, &format!("({source})"))));
        }
    }

    /// Add the OUTPUT list of an INSERT that reads a query.
    pub(super) fn add_returned(&mut self, list: &str) {
        if self.counts() { self.found.extend(constants(list)) }
    }

    /// One query that evaluates everything in order.
    pub(super) fn finish(&mut self, params: &[SqlValue]) -> Option<Box<str>> {
        let list: Vec<String> = std::mem::take(&mut self.found).into_iter()
            .filter(|sql| !always_fits(sql, params) && last_slot(sql) <= params.len()).take(500).collect();
        (!list.is_empty()).then(|| format!("SELECT {}", list.join(", ")).into())
    }
}

impl BindContext<'_> {
    /// Collect the constants of a query that has been lowered.
    pub(super) fn end_level(&mut self, mark: Mark, level: &Level<'_>, projection_subqueries: Vec<String>) -> Result<(), SqlError> {
        let columns = self.startup.columns.split_off(mark.columns.min(self.startup.columns.len()));
        let relations = self.startup.relations.split_off(mark.relations.min(self.startup.relations.len()));
        self.startup.last = None;
        self.startup.keys.clear();
        let lists: Vec<&str> = level.projection.iter().map(|item| item.rfind(" AS ").map_or(item.as_str(), |at| &item[..at])).collect();
        self.startup.projected = lists.iter().map(|sql| is_constant(sql).then(|| (*sql).to_owned())).collect();
        if self.startup.lazy > 0 || takes_no_row(level.query.top.as_ref()) {
            self.startup.found.truncate(mark.found);
            return Ok(());
        }
        let conditions = conditions(level.query);
        self.startup.keys = keys_of_rows(level, &relations, &conditions, self.conn)?;
        let computed = computed_rows(level.query, level.scope);
        self.startup.known = not_null(&conditions, level.scope);
        self.startup.known.extend_from_slice(&computed);
        // The server computes such rows, and knows whether one meets the condition.
        let decided = computed.iter().any(|column| level.filter.contains(column.as_str()));
        let mut before = Vec::new();
        for from in level.from {
            before.extend(join_constants(from));
        }
        let texts: Vec<&str> = level.from.iter().map(String::as_str).chain([level.filter]).collect();
        before.extend(used(&columns, &texts));
        before.extend(constants(level.filter));
        let mut after = Vec::new();
        let grouped = !level.query.group_by.is_empty();
        let total = !grouped && level.query.projection.iter()
            .any(|item| matches!(item, SelectItem::Expr { expr, .. } if has_aggregate(&mut expr.clone())));
        if !mark.unread && !total {
            for list in &lists {
                after.extend(constants(&without_replacements(list, &self.startup.known)));
            }
        }
        if !mark.unread {
            after.extend(used(&columns, &lists));
        }
        if grouped {
            after.extend(constants(level.groups));
        }
        if decided || never_true(&conditions, level.scope) {
            self.startup.found.truncate(mark.found);
            return Ok(());
        }
        let reads = !level.query.from.is_empty();
        let mut counts = reads;
        let converted = self.startup.projected.iter().any(Option::is_some);
        if reads && (!before.is_empty() || !after.is_empty() || level.more || self.startup.returns || converted || !columns.is_empty()) {
            counts = !finds_one_row(level.query, level.tables, &relations, &conditions, self.conn)?;
        }
        if counts {
            let end = self.startup.found.len();
            self.startup.found.splice(end..end, before);
            self.startup.last = Some(columns);
        }
        self.startup.found.extend(projection_subqueries);
        if counts {
            self.startup.found.extend(after);
        }
        Ok(())
    }

    /// The constants of an UPDATE, or of a DELETE without `update`. If the write
    /// concerns a key in some ways, the server does not convert plain values first.
    pub(super) fn finish_write(&mut self, table: &TableMeta, update: Option<&UpdateStmt>) -> Result<Option<Box<str>>, SqlError> {
        let columns = update.map(updated_columns);
        if self.startup.found.iter().any(|sql| converts_only(sql))
            && (writes_foreign_key(self.conn, table, columns.as_deref())?
                || update.map_or(Ok(false), |update| moves_unique_key(self.conn, table, update))?)
        {
            self.startup.found.retain(|sql| !converts_only(sql));
        }
        Ok(self.startup.finish(&self.params))
    }

    /// Collect the constants of an UPDATE or DELETE of one table.
    pub(super) fn end_write(
        &mut self, table: &TableMeta, qualifier: &str, scope: &[ScopeColumn], filter: Option<&Expr>, texts: &[&str], subqueries: Vec<String>,
    ) -> Result<(), SqlError> {
        let mut list = Vec::new();
        split(filter, &mut list);
        let known = not_null(&list, scope);
        let own: Vec<String> = texts.iter().flat_map(|sql| constants(&without_replacements(sql, &known))).collect();
        if never_true(&list, scope) {
            self.startup.found.clear();
            return Ok(());
        }
        if !own.is_empty() && !one_row_each(&[(qualifier.to_owned(), table.clone())], &[], &list, self.conn)? {
            self.startup.found.extend(own);
        }
        self.startup.found.extend(subqueries);
        Ok(())
    }
}

pub(super) fn takes_no_row(top: Option<&TopClause>) -> bool {
    top.is_some_and(|top| matches!(&*top.expr, Expr::Int(n) if n == "0"))
}

/// The server computes the values of a write with TOP (1) when it has the row.
pub(super) fn takes_one_row(top: Option<&TopClause>) -> bool {
    top.is_some_and(|top| !top.percent && matches!(&*top.expr, Expr::Int(n) if n == "1"))
}

/// Whether the text converts a value and computes nothing.
fn converts_only(sql: &str) -> bool {
    let bare: String = sql.split('\'').step_by(2).collect();
    bare.split('(').rev().skip(1).all(|before| {
        let word = before.rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_').next().unwrap_or_default();
        word.is_empty() || ["tsql_convert", "tsql_check_", "tsql_checked_small", "tsql_dec_neg", "tsql_fit", "tsql_try"].iter().any(|name| word.starts_with(name))
    })
}

/// Whether an UPDATE can give several rows a new place in a unique index.
fn moves_unique_key(conn: &Connection, table: &TableMeta, update: &UpdateStmt) -> Result<bool, SqlError> {
    if !update.from.is_empty() || update.top.is_some() { return Ok(false) }
    let mut computed = Vec::new();
    let mut fixed = Vec::new();
    for (column, value) in &update.assignments {
        match value {
            Expr::Null | Expr::Int(_) | Expr::Float(_) | Expr::String { .. } | Expr::Unary { .. } => fixed.push(column),
            Expr::Ident(name) | Expr::QuotedIdent(name) if name.same_name(column) => fixed.push(column),
            _ if !reads_nothing(&mut value.clone()) && !matches!(value, Expr::Subquery(_)) => computed.push(column),
            _ => {}
        }
    }
    if computed.is_empty() && fixed.is_empty() { return Ok(false) }
    let has = |columns: &[&String], key: &[String]| key.iter().any(|name| columns.iter().any(|c| c.same_name(name)));
    let indexes = pockettsql_catalog::load_table_indexes(conn, table.object_id)?;
    // The rows come from an index that the write changes. If the server has to
    // compute what it looks for, it converts the values at the same time.
    let mut conditions = Vec::new();
    split(update.where_clause.as_ref(), &mut conditions);
    let read: Vec<&String> = conditions.iter().filter_map(|condition| read_column(condition)).collect();
    let written: Vec<&String> = computed.iter().chain(&fixed).copied().collect();
    if let Some(index) = indexes.iter().find(|index| index.index_id != 1 && has(&read, &index.columns) && has(&written, &index.columns)) {
        let mut covered = index.columns.clone();
        covered.extend(indexes.iter().filter(|index| index.index_id == 1).flat_map(|index| index.columns.clone()));
        if conditions.iter().any(|condition| !is_plain(condition)) { return Ok(false) }
        // One value that the server has to compute makes it compute all of them first.
        if !update.var_assignments.is_empty() || !update.xml_modifies.is_empty()
            || update.assignments.iter().any(|(_, value)| !is_known(value)) { return Ok(false) }
        // Without a search by its first column, the index is read only if it has every column.
        let finds = index.columns.first().is_some_and(|first| read.iter().any(|c| c.same_name(first)));
        let mut needed = Vec::new();
        for (_, value) in &update.assignments { columns_of(&mut value.clone(), &mut needed) }
        if !finds && needed.iter().any(|name| !covered.iter().any(|c| c.same_name(name))) { return Ok(false) }
        if conditions.iter().all(|condition| read_column(condition).is_some_and(|c| covered.iter().any(|k| k.same_name(c)))) {
            return Ok(true);
        }
    }
    Ok(indexes.iter().any(|index| (index.is_unique || index.is_primary_key) && has(&computed, &index.columns)
            || index.is_unique && index.index_id == 1 && has(&fixed, &index.columns))
        || indexes.is_empty() && temporary_keys(table, conn).iter().any(|key| has(&computed, key)))
}

/// The column that a condition compares.
fn read_column(condition: &Expr) -> Option<&String> {
    let column = |e: &'_ Expr| -> bool { matches!(e, Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_)) };
    let side = match condition {
        Expr::BinaryOp { left, right, .. } => if column(left) { left } else { right },
        Expr::IsNull { expr, .. } | Expr::Between { expr, .. } | Expr::InList { expr, .. } | Expr::Like { expr, .. } => expr,
        _ => return None,
    };
    match &**side {
        Expr::Ident(name) | Expr::QuotedIdent(name) => Some(name),
        Expr::CompoundIdent(names) => names.last(),
        _ => None,
    }
}

/// Whether an expression has only columns and constants that the server knows when it compiles.
fn is_known(e: &Expr) -> bool {
    match e {
        Expr::Null | Expr::Int(_) | Expr::Float(_) | Expr::Money(_) | Expr::String { .. } | Expr::Binary(_)
            | Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_) => true,
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::Convert { expr, .. } => is_known(expr),
        Expr::BinaryOp { left, right, .. } => is_known(left) && is_known(right),
        _ => false,
    }
}

fn columns_of(e: &mut Expr, found: &mut Vec<String>) {
    match e {
        Expr::Ident(name) | Expr::QuotedIdent(name) => found.push(name.clone()),
        Expr::CompoundIdent(names) => found.extend(names.last().cloned()),
        _ => parts(e).into_iter().for_each(|part| columns_of(part, found)),
    }
}

/// Whether a condition compares a column with one constant that the server knows when it compiles.
fn is_plain(condition: &Expr) -> bool {
    let known = is_known;
    match condition {
        Expr::BinaryOp { op: BinaryOp::Eq | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge, left, right } => known(left) && known(right),
        Expr::IsNull { negated: false, .. } => true,
        Expr::Between { low, high, negated: false, .. } => known(low) && known(high),
        Expr::InList { list, negated: false, .. } => {
            matches!(list.as_slice(), [one] if known(one)) || list.iter().all(|e| matches!(e, Expr::Null))
        }
        _ => false,
    }
}

/// Whether an UPDATE computes new values and does not find its row by a
/// unique key. Then the server prepares for several rows.
pub fn may_move_rows(conn: &Connection, table: &TableMeta, update: &UpdateStmt) -> bool {
    let mut conditions = Vec::new();
    split(update.where_clause.as_ref(), &mut conditions);
    update.from.is_empty() && update.top.is_none()
        && update.assignments.iter().any(|(_, value)| !reads_nothing(&mut value.clone()))
        && !conditions.iter().any(|e| matches!(e, Expr::Exists { .. } | Expr::InSubquery { .. }))
        && one_row_each(&[(table.table_name.clone(), table.clone())], &[], &conditions, conn).is_ok_and(|one| !one)
}

/// Whether a table refers with one of the columns to another table, or another
/// table refers to it. None is a DELETE, which concerns the second only.
fn writes_foreign_key(conn: &Connection, table: &TableMeta, columns: Option<&[String]>) -> Result<bool, SqlError> {
    let fail = |e: rusqlite::Error| SqlError::internal(e.to_string());
    let mut stmt = conn.prepare_cached(
        "SELECT f.parent_object_id = ?1, c.name FROM __sys_fks f JOIN __sys_fk_columns k ON k.constraint_object_id = f.object_id
         JOIN __sys_columns c ON c.object_id = ?1 AND (c.object_id = k.parent_object_id AND c.column_id = k.parent_column_id
            OR c.object_id = k.referenced_object_id AND c.column_id = k.referenced_column_id)
         WHERE ?1 IN (f.parent_object_id, f.referenced_object_id)").map_err(fail)?;
    let keys = stmt.query_map([table.object_id], |row| Ok((row.get::<_, bool>(0)?, row.get::<_, String>(1)?))).map_err(fail)?;
    for key in keys {
        let (refers, name) = key.map_err(fail)?;
        if columns.map_or(!refers, |columns| columns.iter().any(|column| column.same_name(&name))) { return Ok(true) }
    }
    Ok(false)
}

fn used(columns: &[(String, String)], texts: &[&str]) -> Vec<String> {
    columns.iter().filter(|(read, _)| texts.iter().any(|text| text.contains(read.as_str())))
        .flat_map(|(_, sql)| constants(sql)).collect()
}

/// Every condition that a row has to meet.
fn conditions(query: &QuerySpec) -> Vec<&Expr> {
    let mut list = Vec::new();
    split(query.where_clause.as_ref(), &mut list);
    for join in query.from.iter().flat_map(|entry| &entry.joins).filter(|join| join.join_type == JoinType::Inner) {
        split(join.on.as_ref(), &mut list);
    }
    list
}

fn split<'e>(condition: Option<&'e Expr>, list: &mut Vec<&'e Expr>) {
    match condition {
        Some(Expr::BinaryOp { op: BinaryOp::And, left, right }) => {
            split(Some(left), list);
            split(Some(right), list);
        }
        Some(other) => list.push(other),
        None => {}
    }
}

fn finds_one_row(
    query: &QuerySpec, tables: &[(String, TableMeta)], derived: &[Derived], conditions: &[&Expr], conn: &Connection,
) -> Result<bool, SqlError> {
    let relations: usize = query.from.iter().map(|entry| entry.relations().len()).sum();
    if relations != tables.len() + derived.len() { return Ok(false) }
    let mut list = conditions.to_vec();
    for join in query.from.iter().flat_map(|entry| &entry.joins).filter(|join| join.join_type == JoinType::Left) {
        split(join.on.as_ref(), &mut list);
    }
    one_row_each(tables, derived, &list, conn)
}

/// The columns of the select list that name one row of a simple query.
fn keys_of_rows(
    level: &Level<'_>, derived: &[Derived], conditions: &[&Expr], conn: &Connection,
) -> Result<Vec<Vec<usize>>, SqlError> {
    let query = level.query;
    if query.from.is_empty() && query.where_clause.is_none() { return Ok(vec![Vec::new()]) }
    if query.distinct || query.top.is_some() || !query.group_by.is_empty() || query.having.is_some() { return Ok(Vec::new()) }
    let names: Vec<Option<&str>> = match query.projection.as_slice() {
        [SelectItem::Wildcard] => level.scope.iter().filter(|c| !c.hidden).map(|c| Some(c.display_name.as_str())).collect(),
        items => items.iter().map(|item| match item {
            SelectItem::Expr { expr: Expr::Ident(name) | Expr::QuotedIdent(name), .. } => Some(name.as_str()),
            SelectItem::Expr { expr: Expr::CompoundIdent(parts), .. } => parts.last().map(String::as_str),
            _ => None,
        }).collect(),
    };
    if query.projection.len() > 1 && query.projection.iter().any(|item| !matches!(item, SelectItem::Expr { .. })) { return Ok(Vec::new()) }
    let keys: Vec<Vec<String>> = match (level.tables, derived) {
        _ if finds_one_row(query, level.tables, derived, conditions, conn)? => return Ok(vec![Vec::new()]),
        ([(_, table)], []) if query.from.iter().all(|entry| entry.relations().len() == 1) => unique_keys(table, conn)?,
        ([], [relation]) if query.from.iter().all(|entry| entry.relations().len() == 1) => relation.keys.clone(),
        _ => return Ok(Vec::new()),
    };
    Ok(keys.iter().filter_map(|key| key.iter()
        .map(|column| names.iter().position(|name| name.is_some_and(|name| name.same_name(column)))).collect()).collect())
}

fn unique_keys(table: &TableMeta, conn: &Connection) -> Result<Vec<Vec<String>>, SqlError> {
    let indexes = pockettsql_catalog::load_table_indexes(conn, table.object_id)?;
    if indexes.is_empty() {
        return Ok(temporary_keys(table, conn).into_iter().filter(|key| !key.is_empty()).collect());
    }
    Ok(indexes.iter().filter(|index| (index.is_unique || index.is_primary_key) && !index.columns.is_empty())
        .map(|index| index.columns.clone()).collect())
}

/// Whether the conditions fix a unique key of every table.
fn one_row_each(
    tables: &[(String, TableMeta)], derived: &[Derived], conditions: &[&Expr], conn: &Connection,
) -> Result<bool, SqlError> {
    let column = |e: &Expr| -> Option<(usize, String)> {
        let (qualifier, name) = match e {
            Expr::Ident(name) | Expr::QuotedIdent(name) => (None, name),
            Expr::CompoundIdent(names) if names.len() > 1 => (Some(&names[names.len() - 2]), &names[names.len() - 1]),
            _ => return None,
        };
        let table = tables.iter().position(|(alias, table)| qualifier.is_none_or(|q| q.same_name(alias))
            && table.columns.iter().any(|c| c.name.same_name(name)))
            .or_else(|| derived.iter().position(|relation| qualifier.is_none_or(|q| q.same_name(&relation.name))
                && relation.columns.iter().any(|c| c.same_name(name))).map(|at| tables.len() + at))?;
        Some((table, name.name_key()))
    };
    let mut pairs: Vec<(&Expr, &Expr)> = conditions.iter().filter_map(|e| match e {
        Expr::BinaryOp { op: BinaryOp::Eq, left, right } => Some((&**left, &**right)),
        Expr::InList { expr, list, negated: false } if list.len() == 1 => Some((&**expr, &list[0])),
        _ => None,
    }).collect();
    let mut fixed: Vec<(usize, String)> = Vec::new();
    loop {
        let before = fixed.len();
        pairs.retain(|(left, right)| {
            for (side, other) in [(left, right), (right, left)] {
                if let Some(found) = column(side)
                    && (column(other).is_some_and(|c| fixed.contains(&c)) || reads_nothing(&mut (*other).clone()))
                {
                    fixed.push(found);
                    return false;
                }
            }
            true
        });
        if fixed.len() == before { break }
    }
    if fixed.is_empty() { return Ok(false) }
    for (at, (_, table)) in tables.iter().enumerate() {
        let is_fixed = |key: &String| fixed.iter().any(|(table, name)| *table == at && key.same_name(name));
        let unique = unique_keys(table, conn)?.iter().any(|key| key.iter().all(is_fixed));
        if !unique { return Ok(false) }
    }
    for (at, relation) in derived.iter().enumerate() {
        let is_fixed = |key: &String| fixed.iter().any(|(table, name)| *table == tables.len() + at && key.same_name(name));
        if !relation.keys.iter().any(|key| key.iter().all(is_fixed)) { return Ok(false) }
    }
    Ok(true)
}

/// The unique keys of a temporary table, which the catalog does not have.
fn temporary_keys(table: &TableMeta, conn: &Connection) -> Vec<Vec<String>> {
    let name = table.physical_name.rsplit_once('.').map_or(table.physical_name.as_str(), |(_, name)| name);
    let read = |sql: &str, name: &str| -> rusqlite::Result<Vec<String>> {
        conn.prepare_cached(sql)?.query_map([name], |row| row.get(0))?.collect()
    };
    let mut keys: Vec<Vec<String>> = read("SELECT name FROM pragma_index_list(?1, 'temp') WHERE \"unique\" AND NOT partial", name)
        .unwrap_or_default().iter()
        .filter_map(|index| read("SELECT name FROM pragma_index_info(?1, 'temp') WHERE name IS NOT NULL", index).ok()).collect();
    keys.extend(read("SELECT name FROM pragma_table_info(?1, 'temp') WHERE pk > 0", name));
    keys
}

fn reads_nothing(e: &mut Expr) -> bool {
    !matches!(e, Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_) | Expr::Subquery(_) | Expr::Exists { .. }
        | Expr::InSubquery { .. } | Expr::QuantifiedCompare { .. })
        && parts(e).into_iter().all(reads_nothing)
}

/// Whether the server knows, without computing it, that a constant is not NULL.
pub(crate) fn never_null(e: &Expr, casts: bool) -> bool {
    match e {
        Expr::Int(_) | Expr::Float(_) | Expr::Money(_) | Expr::String { .. } => true,
        Expr::Unary { op, expr } => !matches!(op, pockettsql_parser::UnaryOp::Not) && never_null(expr, casts),
        Expr::BinaryOp { op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod, left, right } =>
            never_null(left, casts) && never_null(right, casts),
        Expr::Cast { expr, is_try: false, .. } | Expr::Convert { expr, is_try: false, style: None, .. } => casts && never_null(expr, casts),
        Expr::Case { operand: None, when_clauses, else_clause } => {
            for (condition, value) in when_clauses {
                match truth(condition) {
                    Some(true) => return never_null(value, casts),
                    Some(false) => {}
                    None => return false,
                }
            }
            else_clause.as_deref().is_some_and(|e| never_null(e, casts))
        }
        Expr::FunctionCall { name, args, over: None, .. } if name.parts.len() == 1 => {
            let is = |names: &[&str]| names.iter().any(|f| name.table_name().same_name(f));
            let mut values = args.iter().map(|arg| matches!(arg, FunctionArg::Expr(e) if never_null(e, casts)));
            is(&["LEN", "CHARINDEX"]) && values.all(|known| known) || is(&["ISNULL", "COALESCE"]) && values.any(|known| known)
        }
        _ => false,
    }
}

/// Whether a query can have constants that fail. It may say so for nothing.
pub fn may_have_constants(select: &SelectStmt) -> bool {
    fn computes(e: &mut Expr) -> bool {
        match e {
            Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } | Expr::QuantifiedCompare { .. } => true,
            Expr::BinaryOp { op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod, .. }
            | Expr::FunctionCall { .. } | Expr::Cast { .. } | Expr::Convert { .. } if literal(e).is_none() && reads_nothing(&mut e.clone()) => true,
            _ => parts(e).into_iter().any(computes),
        }
    }
    let SetExpr::Query(query) = &select.body else { return true };
    if !select.ctes.is_empty() || query.from.iter().flat_map(TableRef::relations).any(|r| !matches!(r, TableFactor::Table { .. })) {
        return true;
    }
    let list = query.projection.iter().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        _ => None,
    });
    let joins = query.from.iter().flat_map(|entry| &entry.joins).filter_map(|join| join.on.as_ref());
    list.chain(joins).chain(&query.where_clause).chain(&query.group_by).chain(&query.having)
        .chain(select.order_by.iter().map(|o| &o.expr)).any(|e| computes(&mut e.clone()))
}

enum Literal {
    Null,
    Int(i128),
    Decimal(i128, u8),
    Text { value: String, national: bool },
}

fn parse_exact_decimal(text: &str) -> Option<(i128, u8)> {
    let trimmed = text.trim_matches(' ');
    if trimmed.is_empty() || trimmed.contains(['e', 'E']) {
        return None;
    }
    let (neg, rest) = match trimmed.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((a, b)) => (a, b),
        None => (rest, ""),
    };
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let scale = u8::try_from(frac_part.len()).ok()?;
    let combined = format!("{int_part}{frac_part}");
    let magnitude = combined.parse::<i128>().ok()?;
    Some((if neg { magnitude.checked_neg()? } else { magnitude }, scale))
}

fn compare_decimals(a: i128, sa: u8, b: i128, sb: u8) -> Option<std::cmp::Ordering> {
    if sa == sb {
        return Some(a.cmp(&b));
    }
    if sa < sb {
        let factor = 10i128.checked_pow(u32::from(sb - sa))?;
        Some(a.checked_mul(factor)?.cmp(&b))
    } else {
        let factor = 10i128.checked_pow(u32::from(sa - sb))?;
        Some(a.cmp(&b.checked_mul(factor)?))
    }
}

/// How two constants compare. None if one is NULL, or if that is only known at run time.
fn compare(a: &Literal, b: &Literal) -> Option<std::cmp::Ordering> {
    use Literal::{Decimal, Int, Text};
    match (a, b) {
        (Int(a), Int(b)) => Some(a.cmp(b)),
        (Int(a), Decimal(b, sb)) => compare_decimals(*a, 0, *b, *sb),
        (Decimal(a, sa), Int(b)) => compare_decimals(*a, *sa, *b, 0),
        (Decimal(a, sa), Decimal(b, sb)) => compare_decimals(*a, *sa, *b, *sb),
        // The type of the number decides.
        (Int(a), Text { value, .. }) => Some(a.cmp(&whole(value)?)),
        (Text { value, .. }, Int(b)) => Some(whole(value)?.cmp(b)),
        (Decimal(a, sa), Text { value, .. }) => {
            let (b, sb) = parse_exact_decimal(value)?;
            compare_decimals(*a, *sa, b, sb)
        }
        (Text { value, .. }, Decimal(b, sb)) => {
            let (a, sa) = parse_exact_decimal(value)?;
            compare_decimals(a, sa, *b, *sb)
        }
        (Text { value: a, national: x }, Text { value: b, national: y }) =>
            Some(pockettsql_types::collation::Collation::of_database().with_national(*x || *y).compare(a, b)),
        _ => None,
    }
}

fn whole(text: &str) -> Option<i128> {
    text.trim_matches(' ').parse::<i32>().ok().map(i128::from)
}

fn literal(e: &Expr) -> Option<Literal> {
    let int = |e: &Expr| match literal(e) {
        Some(Literal::Int(n)) => Some(n),
        _ => None,
    };
    match e {
        Expr::Null => Some(Literal::Null),
        Expr::Int(n) => n.parse().ok().map(Literal::Int),
        Expr::Float(n) => parse_exact_decimal(n).map(|(v, sc)| Literal::Decimal(v, sc)),
        Expr::String { value, is_unicode } => Some(Literal::Text { value: value.clone(), national: *is_unicode }),
        Expr::Unary { op: pockettsql_parser::UnaryOp::Minus, expr } => match literal(expr)? {
            Literal::Int(n) => n.checked_neg().map(Literal::Int),
            Literal::Decimal(v, sc) => v.checked_neg().map(|v| Literal::Decimal(v, sc)),
            _ => None,
        },
        Expr::Unary { op: pockettsql_parser::UnaryOp::Plus, expr } => match literal(expr)? {
            v @ (Literal::Int(_) | Literal::Decimal(_, _)) => Some(v),
            _ => None,
        },
        Expr::Cast { expr, sql_type, is_try: false }
        | Expr::Convert { expr, sql_type, style: None, is_try: false } => match (literal(expr)?, sql_type) {
            (Literal::Null, _) => Some(Literal::Null),
            (Literal::Int(n), SqlType::TinyInt) if (0..=255).contains(&n) => Some(Literal::Int(n)),
            (Literal::Int(n), SqlType::SmallInt) if (i128::from(i16::MIN)..=i128::from(i16::MAX)).contains(&n) => Some(Literal::Int(n)),
            (Literal::Int(n), SqlType::Int) if (i128::from(i32::MIN)..=i128::from(i32::MAX)).contains(&n) => Some(Literal::Int(n)),
            (Literal::Int(n), SqlType::BigInt) if (i128::from(i64::MIN)..=i128::from(i64::MAX)).contains(&n) => Some(Literal::Int(n)),
            (Literal::Text { value, .. }, SqlType::TinyInt) => {
                let n = value.trim_matches(' ').parse::<u8>().ok()?;
                Some(Literal::Int(i128::from(n)))
            }
            (Literal::Text { value, .. }, SqlType::SmallInt) => {
                let n = value.trim_matches(' ').parse::<i16>().ok()?;
                Some(Literal::Int(i128::from(n)))
            }
            (Literal::Text { value, .. }, SqlType::Int) => {
                let n = value.trim_matches(' ').parse::<i32>().ok()?;
                Some(Literal::Int(i128::from(n)))
            }
            (Literal::Text { value, .. }, SqlType::BigInt) => {
                let n = value.trim_matches(' ').parse::<i64>().ok()?;
                Some(Literal::Int(i128::from(n)))
            }
            _ => None,
        },
        Expr::BinaryOp { op: op @ (BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul), left, right } => {
            let (a, b) = (int(left)?, int(right)?);
            match op {
                BinaryOp::Add => a.checked_add(b),
                BinaryOp::Sub => a.checked_sub(b),
                _ => a.checked_mul(b),
            }.map(Literal::Int)
        }
        Expr::FunctionCall { name, args, over: None, .. } if name.parts.len() == 1 && name.table_name().same_name("ABS") =>
            match args.as_slice() {
                [FunctionArg::Expr(e)] => int(e).map(|n| Literal::Int(n.abs())),
                _ => None,
            },
        _ => None,
    }
}

/// The value of `(SELECT 1)`.
fn selected(e: &Expr) -> &Expr {
    if let Expr::Subquery(query) = e && super::is_settled(e)
        && let SetExpr::Query(q) = &query.body && let [SelectItem::Expr { expr, .. }] = q.projection.as_slice()
    {
        return expr;
    }
    e
}

fn mentions_null(e: &Expr) -> bool {
    matches!(e, Expr::Null) || parts(&mut e.clone()).into_iter().any(|part| mentions_null(part))
}

/// The value of a condition without columns, where false also means unknown.
pub fn truth(e: &Expr) -> Option<bool> {
    match e {
        Expr::BinaryOp { op: BinaryOp::And, left, right } => match (truth(left), truth(right)) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (a, b) => Some(a? && b?),
        },
        Expr::BinaryOp { op: BinaryOp::Or, left, right } => match (truth(left), truth(right)) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (a, b) => Some(a? || b?),
        },
        Expr::BinaryOp { op, left, right } => {
            let is_comparison = matches!(op, BinaryOp::Eq | BinaryOp::Neq | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge);
            if !is_comparison { return None }
            // `= NULL` is never true, whatever the other side is.
            if matches!(**left, Expr::Null) || matches!(**right, Expr::Null) { return Some(false) }
            let order = compare(&literal(selected(left))?, &literal(selected(right))?)?;
            Some(match op {
                BinaryOp::Eq => order.is_eq(),
                BinaryOp::Neq => order.is_ne(),
                BinaryOp::Lt => order.is_lt(),
                BinaryOp::Le => order.is_le(),
                BinaryOp::Gt => order.is_gt(),
                _ => order.is_ge(),
            })
        }
        Expr::Unary { op: pockettsql_parser::UnaryOp::Not, expr } => match truth(expr)? {
            true => Some(false),
            false => (!mentions_null(expr)).then_some(true),
        },
        Expr::Exists { negated, .. } if super::is_settled(e) => Some(!negated),
        Expr::IsNull { expr, negated } => literal(expr).map(|value| matches!(value, Literal::Null) != *negated),
        Expr::IsDistinctFrom { left, right, negated } => {
            let distinct = match (literal(left)?, literal(right)?) {
                (Literal::Null, Literal::Null) => false,
                (Literal::Null, _) | (_, Literal::Null) => true,
                (a, b) => compare(&a, &b)?.is_ne(),
            };
            Some(distinct != *negated)
        }
        Expr::InList { expr, list, negated: false } => {
            let value = literal(expr)?;
            let mut found = false;
            for item in list {
                found |= match literal(item)? {
                    Literal::Null => false,
                    item => !matches!(value, Literal::Null) && compare(&value, &item)?.is_eq(),
                };
            }
            Some(found)
        }
        _ => None,
    }
}

/// The place of a column in the scope.
fn place(e: &Expr, scope: &[ScopeColumn]) -> Option<usize> {
    let (qualifier, name) = match e {
        Expr::Ident(name) | Expr::QuotedIdent(name) => (None, name),
        Expr::CompoundIdent(names) if names.len() > 1 => (Some(&names[names.len() - 2]), &names[names.len() - 1]),
        _ => return None,
    };
    scope.iter().position(|c| c.answers_to(name)
        && qualifier.is_none_or(|q| c.qualifier.as_deref().is_some_and(|own| own.same_name(q))))
}

/// The columns that are not NULL in a row that meets the conditions.
fn not_null(conditions: &[&Expr], scope: &[ScopeColumn]) -> Vec<String> {
    /// The columns that make the value NULL.
    fn operands(e: &Expr, scope: &[ScopeColumn], found: &mut Vec<usize>) {
        match e {
            Expr::BinaryOp { op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod, left, right } => {
                operands(left, scope, found);
                operands(right, scope, found);
            }
            _ => found.extend(place(e, scope)),
        }
    }
    fn needs(e: &Expr, scope: &[ScopeColumn], found: &mut Vec<usize>) {
        match e {
            Expr::BinaryOp { op: BinaryOp::And, left, right } => {
                needs(left, scope, found);
                needs(right, scope, found);
            }
            Expr::BinaryOp { op: BinaryOp::Or, left, right } => {
                let (mut a, mut b) = (Vec::new(), Vec::new());
                needs(left, scope, &mut a);
                needs(right, scope, &mut b);
                found.extend(a.into_iter().filter(|at| b.contains(at)));
            }
            Expr::BinaryOp { op: BinaryOp::Eq | BinaryOp::Neq | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge, left, right } => {
                operands(left, scope, found);
                operands(right, scope, found);
            }
            Expr::IsNull { expr, negated: true } | Expr::InList { expr, .. } | Expr::Between { expr, negated: false, .. }
            | Expr::Like { expr, .. } => operands(expr, scope, found),
            _ => {}
        }
    }
    let mut found = Vec::new();
    for condition in conditions {
        needs(condition, scope, &mut found);
    }
    found.into_iter().map(|at| scope[at].sql_ref()).collect()
}

/// The columns of derived tables that read no table.
fn computed_rows(query: &QuerySpec, scope: &[ScopeColumn]) -> Vec<String> {
    fn computed(body: &SetExpr) -> bool {
        match body {
            SetExpr::Query(query) => query.from.is_empty() && query.projection.iter()
                .all(|item| matches!(item, SelectItem::Expr { expr, .. } if reads_nothing(&mut expr.clone()))),
            SetExpr::SetOp { left, right, .. } => computed(left) && computed(right),
            SetExpr::Parenthesized(select) => select.ctes.is_empty() && computed(&select.body),
        }
    }
    let aliases: Vec<&String> = query.from.iter().flat_map(TableRef::relations).filter_map(|relation| match relation {
        TableFactor::Values { rows, alias, .. } if rows.iter().flatten().all(|e| reads_nothing(&mut e.clone())) => Some(alias),
        TableFactor::Derived { query, alias, .. } if query.ctes.is_empty() && computed(&query.body) => Some(alias),
        _ => None,
    }).collect();
    scope.iter().filter(|c| c.qualifier.as_deref().is_some_and(|q| aliases.iter().any(|alias| alias.same_name(q))))
        .map(ScopeColumn::sql_ref).collect()
}

/// The text where ISNULL of these columns is lazy. The server drops its replacement.
fn without_replacements<'t>(sql: &'t str, known: &[String]) -> std::borrow::Cow<'t, str> {
    let mut text = std::borrow::Cow::Borrowed(sql);
    if !sql.contains("ifnull(") { return text }
    for column in known {
        text = text.replace(&format!("ifnull({column},"), &format!("COALESCE({column},")).into();
    }
    text
}

fn never_true(conditions: &[&Expr], scope: &[ScopeColumn]) -> bool {
    let column = |e: &Expr| place(e, scope);
    let is_null = |e: &Expr, wanted: bool| matches!(e, Expr::IsNull { expr, negated } if *negated != wanted
        && column(expr).is_some_and(|at| !scope[at].nullable));
    // The range that the conditions leave to a column.
    let mut ranges: Vec<(usize, i128, i128)> = Vec::new();
    let null: Vec<usize> = conditions.iter().filter_map(|condition| match condition {
        Expr::IsNull { expr, negated: false } => column(expr),
        _ => None,
    }).collect();
    let compares_null = |e: &Expr| column(e).is_some_and(|at| null.contains(&at));
    for condition in conditions {
        if truth(condition) == Some(false) || is_null(condition, true)
            || matches!(condition, Expr::Unary { op: pockettsql_parser::UnaryOp::Not, expr } if is_null(expr, false))
        {
            return true;
        }
        let Expr::BinaryOp { op, left, right } = condition else { continue };
        let is_comparison = matches!(op, BinaryOp::Eq | BinaryOp::Neq | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge);
        if is_comparison && (compares_null(left) || compares_null(right)) { return true }
        let (at, value, op) = match (column(left), literal(right), column(right), literal(left)) {
            (Some(at), Some(Literal::Int(n)), ..) => (at, n, *op),
            (_, _, Some(at), Some(Literal::Int(n))) => (at, n, match op {
                BinaryOp::Lt => BinaryOp::Gt,
                BinaryOp::Le => BinaryOp::Ge,
                BinaryOp::Gt => BinaryOp::Lt,
                BinaryOp::Ge => BinaryOp::Le,
                other => *other,
            }),
            _ => continue,
        };
        // Between two whole numbers there can be a decimal.
        let (low, high) = match op {
            BinaryOp::Eq => (value, value),
            BinaryOp::Gt | BinaryOp::Ge => (value, i128::MAX),
            BinaryOp::Lt | BinaryOp::Le => (i128::MIN, value),
            _ => continue,
        };
        match ranges.iter_mut().find(|(column, ..)| *column == at) {
            Some((_, from, to)) => (*from, *to) = ((*from).max(low), (*to).min(high)),
            None => ranges.push((at, low, high)),
        }
    }
    ranges.iter().any(|(_, low, high)| low > high)
}

/// Part of a SQL text between two parentheses.
#[derive(Default)]
struct Part {
    varies: bool,
    calls: Vec<(usize, usize)>,
}

struct Scanner<'s> {
    sql: &'s str,
    at: usize,
    /// Only the conditions of joins count, and not the relations.
    joins: bool,
}

/// These functions neither fail nor change.
const SAFE: [&str; 24] = [
    "coalesce", "ifnull", "nullif", "cast", "trim", "ltrim", "rtrim", "upper", "lower", "length", "tsql_upper", "tsql_lower",
    "tsql_len", "tsql_reverse", "tsql_getdate", "tsql_getutcdate", "tsql_sysdatetime", "tsql_sysdatetimeoffset", "tsql_db_name",
    "tsql_datalength", "tsql_charindex", "tsql_dec_cmp", "tsql_guid_key", "tsql_concat_typed",
];
const OTHER: [&str; 12] = ["abs", "replace", "substr", "round", "hex", "char", "unicode", "instr", "sign", "printf", "min", "max"];
/// These change with each call, or belong to a row or to a state of the session.
const VARIES: [&str; 26] = [
    "newid", "next_seq", "identity", "running", "missing", "udf", "mstvf", "row_free", "object", "err_512", "tablesample", "crypt",
    "null_seen", "cursor", "maxrec", "trigger", "eventdata", "definition", "catalog", "columns_updated", "sum_", "avg_", "agg",
    "period_start", "percentile", "applock",
];

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

impl Scanner<'_> {
    fn quoted(&mut self, quote: u8) {
        let bytes = self.sql.as_bytes();
        self.at += 1;
        while self.at < bytes.len() && bytes[self.at] != quote {
            self.at += 1;
        }
        self.at += 1;
    }

    /// Read up to the closing parenthesis, or to the END of a CASE.
    fn part(&mut self, in_case: bool, mut counts: bool) -> Part {
        let bytes = self.sql.as_bytes();
        let mut part = Part::default();
        let mut query = false;
        while self.at < bytes.len() {
            match bytes[self.at] {
                b')' => break,
                b'\'' => self.quoted(b'\''),
                b'"' => {
                    self.quoted(b'"');
                    part.varies = true;
                }
                b'(' => {
                    let inner = self.group(counts);
                    part.varies |= inner.varies;
                    part.calls.extend(inner.calls);
                }
                b',' => {
                    if self.joins { counts = false }
                    self.at += 1;
                }
                byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                    let start = self.at;
                    while self.at < bytes.len() && is_word(bytes[self.at]) {
                        self.at += 1;
                    }
                    let word = self.sql[start..self.at].to_ascii_lowercase();
                    match word.as_str() {
                        "end" if in_case => return part,
                        "case" => {
                            let case = self.part(true, counts);
                            if case.varies {
                                part.varies = true;
                            } else if counts && !case.calls.is_empty() {
                                part.calls.push((start, self.at));
                            }
                        }
                        "select" | "with" => query = true,
                        "collate" => {
                            self.at += 1;
                            while self.at < bytes.len() && is_word(bytes[self.at]) {
                                self.at += 1;
                            }
                        }
                        "on" => counts = true,
                        "join" => if self.joins { counts = false },
                        "null" | "and" | "or" | "not" | "is" | "in" | "between" | "like" | "escape" | "when" | "then" | "else"
                        | "as" | "integer" | "real" | "text" | "blob" | "numeric" | "asc" | "desc" | "nulls" | "first" | "last"
                        | "distinct" | "group" | "order" | "by" | "having" | "where" | "end" => {}
                        "exists" => part.varies = true,
                        _ if self.called() => {
                            let name = word;
                            while bytes[self.at] != b'(' { self.at += 1 }
                            let inner = self.group(counts);
                            let known = name.starts_with("tsql_") || SAFE.contains(&name.as_str()) || OTHER.contains(&name.as_str());
                            if !known || VARIES.iter().any(|v| name.contains(v)) {
                                part.varies = true;
                                part.calls.extend(inner.calls);
                            } else if inner.varies {
                                part.varies = true;
                                // COALESCE looks at an argument only if the ones before are NULL.
                                // The guard for NOT NULL columns is in small letters.
                                if !["COALESCE", "NULLIF"].iter().any(|lazy| self.sql[start..].starts_with(lazy)) {
                                    part.calls.extend(inner.calls);
                                }
                            } else if counts && (!SAFE.contains(&name.as_str()) || !inner.calls.is_empty()) {
                                part.calls.push((start, self.at));
                            }
                        }
                        _ => part.varies = true,
                    }
                }
                b'/' if self.sql[self.at..].starts_with("/*udf*/(") => {
                    self.at += "/*udf*/".len();
                    self.group(false);
                    part.varies = true;
                }
                _ => self.at += 1,
            }
        }
        if query {
            // The query has collected its own constants.
            return Part { varies: true, calls: Vec::new() };
        }
        part
    }

    fn called(&self) -> bool {
        self.sql[self.at..].trim_start().starts_with('(')
    }

    fn group(&mut self, counts: bool) -> Part {
        self.at += 1;
        let part = self.part(false, counts);
        self.at += 1;
        part
    }
}

fn scan(sql: &str, joins: bool) -> Part {
    Scanner { sql, at: 0, joins }.part(false, !joins)
}

/// The calls that read no column, each as large as possible.
fn constants(sql: &str) -> Vec<String> {
    if !sql.contains('(') { return Vec::new() }
    scan(sql, false).calls.into_iter().map(|(from, to)| sql[from..to.min(sql.len())].to_owned()).collect()
}

fn join_constants(sql: &str) -> Vec<String> {
    if !sql.contains(" ON ") { return Vec::new() }
    scan(sql, true).calls.into_iter().map(|(from, to)| sql[from..to.min(sql.len())].to_owned()).collect()
}

fn is_constant(sql: &str) -> bool {
    !scan(sql, false).varies
}

/// The constants of an OUTPUT list that reads the row from the first slots.
pub fn output_constants(list: &[String], row_slots: usize, params: &[SqlValue]) -> Option<Box<str>> {
    let mut startup = Startup::default();
    for sql in list {
        let mut text = String::with_capacity(sql.len());
        for (at, part) in sql.split('?').enumerate() {
            let end = part.bytes().take_while(u8::is_ascii_digit).count();
            match part[..end].parse::<usize>() {
                // A column, and not the value of a constant.
                Ok(slot) if at > 0 && slot <= row_slots => { text.push_str("\"c\""); text.push_str(&part[end..]) }
                _ => { if at > 0 { text.push('?') } text.push_str(part) }
            }
        }
        startup.found.extend(constants(&text));
    }
    startup.finish(params)
}

fn last_slot(sql: &str) -> usize {
    sql.split('?').skip(1).map(|rest| {
        let end = rest.bytes().take_while(u8::is_ascii_digit).count();
        rest[..end].parse().unwrap_or(0)
    }).max().unwrap_or(0)
}

/// Whether a value of a later execution can change the constants.
pub fn depends_on_variables(sql: &str, origins: &[BoundParamOrigin]) -> bool {
    sql.split('?').skip(1).any(|rest| {
        let end = rest.bytes().take_while(u8::is_ascii_digit).count();
        rest[..end].parse::<usize>().ok().and_then(|slot| origins.get(slot.checked_sub(1)?))
            .is_some_and(|origin| matches!(origin, BoundParamOrigin::Var(_)))
    })
}

/// A whole number that keeps its type or gets a wider one. This is by far the
/// most common conversion.
fn always_fits(sql: &str, params: &[SqlValue]) -> bool {
    let Some(rest) = sql.strip_prefix("tsql_convert(") else { return false };
    let mut args = rest.splitn(3, ", ");
    let (Some(target), Some(value)) = (args.next(), args.next()) else { return false };
    let slot = |arg: &str| arg.strip_prefix('?').and_then(|n| n.parse::<usize>().ok()).and_then(|n| params.get(n.checked_sub(1)?));
    let target = match (target.strip_prefix('\''), slot(target)) {
        (Some(name), _) => name.trim_end_matches('\''),
        (None, Some(SqlValue::String(name))) => name.as_str(),
        _ => return false,
    };
    let rank = match slot(value) {
        Some(SqlValue::Null) => 0,
        Some(SqlValue::Bit(_) | SqlValue::TinyInt(_)) => 1,
        Some(SqlValue::SmallInt(_)) => 2,
        Some(SqlValue::Int(_)) => 3,
        Some(SqlValue::BigInt(_)) => 4,
        _ => return false,
    };
    rank <= match target {
        "TINYINT" => 1,
        "SMALLINT" => 2,
        "INT" => 3,
        "BIGINT" => 4,
        _ => return false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_conversion_computes_nothing() {
        for (sql, expected) in [
            ("tsql_convert(?2, ?1, 0, 0, '~VARCHAR(1)')", true),
            ("tsql_convert('INT', (tsql_convert(?2, ?1, 0, 0)), 0, 0)", true),
            ("tsql_convert('INT', tsql_idiv(?1, ?2, 0), 0, 0)", false),
            ("tsql_len(tsql_convert(?2, ?1, 0, 0))", false),
        ] {
            assert_eq!(converts_only(sql), expected, "{sql}");
        }
    }

    #[test]
    fn the_largest_call_without_a_column_counts() {
        for (sql, expected) in [
            (r#"tsql_checked_int(tsql_idiv(?1, ?2, 0)) AS "k""#, vec!["tsql_checked_int(tsql_idiv(?1, ?2, 0))"]),
            (r#"tsql_checked_int((("w"."c") + (tsql_convert(?2, ?1, 0, 0, '~VARCHAR(1)'))))"#, vec!["tsql_convert(?2, ?1, 0, 0, '~VARCHAR(1)')"]),
            (r#"(("w"."c") = (tsql_idiv(?1, ?2, 0))) AND (("w"."d") = (?3))"#, vec!["tsql_idiv(?1, ?2, 0)"]),
            (r#"CASE WHEN "c" THEN tsql_idiv(?1, ?2, 0) END"#, vec![]),
            ("(CASE (?1) WHEN 1 THEN (tsql_idiv(?2, ?3, 0)) END)", vec!["CASE (?1) WHEN 1 THEN (tsql_idiv(?2, ?3, 0)) END"]),
            (r#"COALESCE("c", tsql_idiv(?2, ?3, 0))"#, vec![]),
            (r#"ifnull("c", tsql_idiv(?2, ?3, 0))"#, vec!["tsql_idiv(?2, ?3, 0)"]),
            (r#""a" = coalesce(tsql_idiv(?2, ?3, 0), tsql_missing('t.a'))"#, vec!["tsql_idiv(?2, ?3, 0)"]),
            ("(SELECT tsql_idiv(?2, ?3, 0))", vec![]),
            ("(tsql_convert(?2, ?1, 0, 0, '~INT') COLLATE SQL_Latin1_General_CP1_CI_AS)", vec!["tsql_convert(?2, ?1, 0, 0, '~INT')"]),
            ("SUM(tsql_idiv(?2, ?3, 0))", vec!["tsql_idiv(?2, ?3, 0)"]),
            ("tsql_newid()", vec![]),
            ("tsql_idiv(tsql_eval_scalar_udf(?1), ?2, 0)", vec![]),
        ] {
            assert_eq!(constants(sql), expected, "{sql}");
        }
        assert_eq!(join_constants(r#""a" JOIN json_each(tsql_x(?1)) AS "e" ON (("e"."r") = (tsql_y(?2)))"#), ["tsql_y(?2)"]);
    }
}
