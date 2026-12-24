//! The order of rows without ORDER BY. The server scans the clustered index,
//! or the narrowest index that holds every column that the query reads. SQLite
//! scans the table in the order of insertion.
use std::collections::BTreeMap;

use pockettsql_catalog::schema::TableMeta;
use pockettsql_parser::{Expr, FunctionArg, ObjectName, OrderByExpr, QuerySpec, SelectItem, SelectStmt, SetExpr, TableFactor, TopClause, WindowSpec};
use pockettsql_types::SqlError;
use pockettsql_types::collation::Name;
use rusqlite::Connection;

use super::grouping::{gives_no_order, has_aggregate, has_window, parts};
use super::startup::takes_one_row;
use super::{BindContext, Relation, ScopeColumn, SessionVarsView};
use crate::expr::lower_expr;

/// An index that holds every row.
#[derive(Debug, Clone, Default)]
pub struct ScanIndex {
    /// The columns of the key, and whether each ascends.
    pub key: Vec<(String, bool)>,
    pub included: Vec<String>,
    pub unique: bool,
}

impl ScanIndex {
    fn holds(&self, name: &str) -> bool {
        self.key.iter().map(|(column, _)| column).chain(&self.included).any(|column| column.same_name(name))
    }
}

/// The only source of a query without ORDER BY.
fn sole_source(stmt: &SelectStmt) -> Option<(&QuerySpec, &TableFactor)> {
    let SetExpr::Query(q) = &stmt.body else { return None };
    let [source] = q.from.as_slice() else { return None };
    (stmt.order_by.is_empty() && stmt.offset.is_none() && source.joins.is_empty() && !q.distinct
        && q.group_by_sets.is_none() && !q.top.as_ref().is_some_and(|top| top.with_ties))
        .then_some((q, &source.factor))
}

/// Whether the order of the rows of this relation is the order of the result.
pub(super) fn passes_order(stmt: &SelectStmt, relation: Option<&str>) -> bool {
    sole_source(stmt).is_some_and(|(q, source)| q.group_by.is_empty() && match (relation, source) {
        (Some(cte), TableFactor::Table { name, .. }) => name.parts.len() == 1 && name.table_name().same_name(cte),
        (None, TableFactor::Table { .. } | TableFactor::Derived { .. } | TableFactor::TableFunction { .. }) => true,
        _ => false,
    })
}

/// Add the order in which the server finds the rows, as far as it does not
/// depend on the size of the tables.
pub(super) fn with_scan_order(
    stmt: &SelectStmt, matters: bool, ctx: &BindContext<'_>,
) -> Result<Option<SelectStmt>, SqlError> {
    let SetExpr::Query(q) = &stmt.body else { return Ok(None) };
    if !stmt.order_by.is_empty() || stmt.offset.is_some() || q.from.is_empty()
        || q.top.as_ref().is_some_and(|top| top.with_ties) || !matters && q.top.is_none()
    {
        return Ok(None);
    }
    let mut query = q.clone();
    let mut items: Vec<&mut Expr> = query.projection.iter_mut().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        _ => None,
    }).collect();
    let ordered = |order_by: Vec<OrderByExpr>| {
        if order_by.is_empty() {
            return None;
        }
        let mut found = SelectStmt { order_by, ..stmt.clone() };
        // The rows differ without DISTINCT, and the order can use any column.
        if let SetExpr::Query(q) = &mut found.body {
            q.distinct = false;
        }
        Some(found)
    };
    let aggregates = items.iter_mut().any(|e| has_aggregate(e)) || q.having.is_some();
    let windows = items.iter_mut().any(|e| has_window(e));
    if q.distinct && !reads_unique_rows(q, ctx) {
        return Ok(distinct_order(q).map(|order_by| SelectStmt { order_by, ..stmt.clone() }));
    }
    if !q.group_by.is_empty() && !windows && let Some(order) = group_order(q, aggregates, ctx) {
        return Ok(ordered(order));
    }
    let grouped = !q.group_by.is_empty() || q.group_by_sets.is_some() || aggregates;
    let source = table_source(q, ctx);
    let scan = match &source {
        Some((table, qualifier, catalog)) => scan_order(ctx, catalog.as_deref(), table, q)?.unwrap_or_default().into_iter()
            .map(|(column, asc)| OrderByExpr { expr: Expr::CompoundIdent(vec![qualifier.clone(), column]), asc }).collect(),
        None => Vec::new(),
    };
    if grouped {
        if scan.is_empty() || !items.iter_mut().any(|e| concatenates(e)) {
            return Ok(None);
        }
        items.into_iter().for_each(|e| order_concatenation(e, &scan));
        return Ok(Some(SelectStmt { body: SetExpr::Query(query), ..stmt.clone() }));
    }
    let Some(mut order) = window_order(q, items, source.as_ref().map(|(_, qualifier, _)| qualifier.as_str())) else { return Ok(None) };
    order.extend(scan);
    Ok(ordered(without_repeated(order)))
}

/// A window without a real order takes the rows as the server finds them.
pub(super) fn with_window_order(stmt: &SelectStmt, ctx: &BindContext<'_>) -> Result<Option<SelectStmt>, SqlError> {
    let SetExpr::Query(q) = &stmt.body else { return Ok(None) };
    // The keys without an order hide which columns the query reads.
    let mut read = q.clone();
    let found = !windows_of(&mut read).is_empty();
    for item in &mut read.projection {
        if let SelectItem::Expr { expr, .. } = item {
            clear_empty_orders(expr);
        }
    }
    if !found || !q.group_by.is_empty() || q.group_by_sets.is_some() {
        return Ok(None);
    }
    let Some((table, qualifier, catalog)) = table_source(q, ctx) else { return Ok(None) };
    let Some(scan) = scan_order(ctx, catalog.as_deref(), &table, &read)? else { return Ok(None) };
    let mut query = q.clone();
    for window in windows_of(&mut query) {
        window.order_by = scan.iter().map(|(column, asc)| OrderByExpr {
            expr: Expr::CompoundIdent(vec![qualifier.clone(), column.clone()]), asc: *asc,
        }).collect();
    }
    Ok(Some(SelectStmt { body: SetExpr::Query(query), ..stmt.clone() }))
}

fn clear_empty_orders(e: &mut Expr) {
    if let Expr::FunctionCall { over: Some(spec), .. } = e && has_no_order(spec) {
        spec.order_by.clear();
    }
    parts(e).into_iter().for_each(clear_empty_orders);
}

fn windows_of(q: &mut QuerySpec) -> Vec<&mut WindowSpec> {
    let mut windows = Vec::new();
    for item in &mut q.projection {
        if let SelectItem::Expr { expr, .. } = item {
            unordered_windows(expr, &mut windows);
        }
    }
    windows
}

fn has_no_order(spec: &WindowSpec) -> bool {
    spec.window_ref.is_none() && !spec.order_by.is_empty() && spec.order_by.iter().all(|key| gives_no_order(&key.expr))
}

/// The windows whose result depends on the order of rows with equal keys.
fn unordered_windows<'a>(e: &'a mut Expr, found: &mut Vec<&'a mut WindowSpec>) {
    let depends = matches!(&*e, Expr::FunctionCall { name, over: Some(spec), .. } if has_no_order(spec)
        && (spec.frame.is_some() || ["ROW_NUMBER", "NTILE", "LAG", "LEAD", "FIRST_VALUE", "LAST_VALUE"].iter().any(|f| name.table_name().same_name(f))));
    if !depends {
        parts(e).into_iter().for_each(|part| unordered_windows(part, found));
        return;
    }
    if let Expr::FunctionCall { name, over: Some(spec), .. } = e {
        // All rows are equal for RANGE, which is also the default frame.
        let range = match &spec.frame {
            Some(frame) => frame.trim_start().get(..5).is_some_and(|start| start.eq_ignore_ascii_case("RANGE")),
            None => name.table_name().same_name("FIRST_VALUE") || name.table_name().same_name("LAST_VALUE"),
        };
        if range {
            spec.frame = Some("ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING".into());
        }
        found.push(spec);
    }
}

/// `ORDER BY n` does nothing if the only source numbers its rows as n. A
/// source of many rows then does not have to be read to its end.
pub(super) fn without_number_order(stmt: &SelectStmt) -> Option<SelectStmt> {
    let key = stmt.order_by.first().filter(|key| key.asc)?;
    let wanted = column_name(&key.expr)?;
    let plain = SelectStmt { order_by: Vec::new(), ..stmt.clone() };
    let (q, source) = sole_source(&plain)?;
    let renames = q.projection.iter().any(|item| matches!(item, SelectItem::Expr { expr, alias: Some(alias) }
        if alias.same_name(wanted) && !column_name(expr).is_some_and(|name| name.same_name(wanted))));
    if renames || !q.group_by.is_empty() || q.projection.iter().any(|item| matches!(item, SelectItem::Expr { expr, .. }
        if has_window(&mut expr.clone()) || has_aggregate(&mut expr.clone())))
    {
        return None;
    }
    let inner = match source {
        TableFactor::Table { name, .. } if name.parts.len() == 1 => {
            let cte = stmt.ctes.iter().find(|cte| cte.name.same_name(name.table_name()) && cte.columns.is_empty())?;
            &cte.query
        }
        TableFactor::Derived { query, .. } => query,
        _ => return None,
    };
    let SetExpr::Query(body) = &inner.body else { return None };
    let mut windows = Vec::new();
    let mut numbered = false;
    for item in &body.projection {
        let SelectItem::Expr { expr, alias } = item else { continue };
        collect_windows(&mut expr.clone(), &mut windows);
        numbered |= alias.as_ref().is_some_and(|alias| alias.same_name(wanted)) && matches!(expr,
            Expr::FunctionCall { name, over: Some(spec), .. } if name.table_name().same_name("ROW_NUMBER")
                && spec.partition_by.is_empty() && has_no_order(spec));
    }
    (numbered && windows.len() == 1 && inner.order_by.is_empty() && !body.distinct).then_some(plain)
}

/// The only table of a query, with its name in the query and its database.
fn table_source(q: &QuerySpec, ctx: &BindContext<'_>) -> Option<(TableMeta, String, Option<String>)> {
    let [source] = q.from.as_slice() else { return None };
    let TableFactor::Table { name, alias, system_time: None, tablesample: None, .. } = &source.factor else { return None };
    if !source.joins.is_empty() || name.parts.len() == 1 && ctx.ctes.contains_key(&name.table_name().name_key()) {
        return None;
    }
    // The query itself reports a missing name.
    let Ok(Relation::Table(target)) = ctx.resolve_relation(name) else { return None };
    Some((target.table, alias.clone().unwrap_or_else(|| name.table_name().to_owned()), target.attached_catalog))
}

/// DISTINCT does nothing if the query returns the primary key.
fn reads_unique_rows(q: &QuerySpec, ctx: &BindContext<'_>) -> bool {
    q.group_by_sets.is_none() && table_source(q, ctx).is_some_and(|(table, ..)| {
        let mut keys = table.columns.iter().filter(|c| c.is_primary_key).peekable();
        keys.peek().is_some() && keys.all(|key| q.projection.iter().any(|item| match item {
            SelectItem::Expr { expr: Expr::Ident(name) | Expr::QuotedIdent(name), .. } => name.same_name(&key.name),
            SelectItem::Expr { expr: Expr::CompoundIdent(path), .. } => path.last().is_some_and(|name| name.same_name(&key.name)),
            SelectItem::Wildcard => true,
            _ => false,
        }))
    })
}

/// A few rows are sorted by all columns to find the distinct ones.
fn distinct_order(q: &QuerySpec) -> Option<Vec<OrderByExpr>> {
    let mut names: Vec<&str> = Vec::new();
    for item in &q.projection {
        let SelectItem::Expr { expr, alias } = item else { return None };
        let name = match (alias, expr) {
            (Some(name), _) | (None, Expr::Ident(name) | Expr::QuotedIdent(name)) => name,
            (None, Expr::CompoundIdent(path)) => path.last()?,
            _ => continue,
        };
        if names.iter().any(|used| used.same_name(name)) {
            return None;
        }
        names.push(name);
    }
    Some((1..=q.projection.len()).map(|n| OrderByExpr { expr: Expr::Int(n.to_string()), asc: true }).collect())
}

/// The sort before a grouping. With two keys and an aggregate the server puts
/// the last key first. Each group of ROLLUP follows the groups it sums up.
fn group_order(q: &QuerySpec, aggregates: bool, ctx: &BindContext<'_>) -> Option<Vec<OrderByExpr>> {
    if q.group_by.iter().any(|key| renamed(key, q)) {
        return None;
    }
    let item = |expr: &Expr| OrderByExpr { expr: expr.clone(), asc: true };
    if let Some(sets) = &q.group_by_sets {
        let keys = sets.iter().max_by_key(|set| set.len())?;
        let rolls_up = sets.len() == keys.len() + 1 && (0..=keys.len())
            .all(|n| sets.iter().any(|set| set.len() == n && keys.starts_with(set)));
        return rolls_up.then(|| keys.iter().flat_map(|key| {
            let grouping = Expr::FunctionCall {
                name: ObjectName { parts: vec!["GROUPING".into()] },
                distinct: false,
                args: vec![FunctionArg::Expr(key.clone())],
                within_group: None,
                over: None,
                ignore_nulls: false,
            };
            [item(&grouping), item(key)]
        }).collect());
    }
    let [first, second] = q.group_by.as_slice() else { return None };
    let leads = |key: &Expr| table_source(q, ctx).is_some_and(|(table, ..)| table.columns.iter().find(|c| c.is_primary_key)
        .is_some_and(|c| column_name(key).is_some_and(|name| name.same_name(&c.name))));
    (aggregates && !leads(first)).then(|| vec![item(second), item(first)])
}

fn column_name(e: &Expr) -> Option<&str> {
    match e {
        Expr::Ident(name) | Expr::QuotedIdent(name) => Some(name),
        Expr::CompoundIdent(path) => path.last().map(String::as_str),
        _ => None,
    }
}

/// Whether ORDER BY would read an output column instead of the expression.
fn renamed(e: &Expr, q: &QuerySpec) -> bool {
    let (Expr::Ident(name) | Expr::QuotedIdent(name)) = e else { return false };
    q.projection.iter().any(|item| matches!(item, SelectItem::Expr { expr, alias: Some(alias) }
        if alias.same_name(name) && !column_name(expr).is_some_and(|own| own.same_name(name))))
}

fn collect_windows(e: &mut Expr, found: &mut Vec<WindowSpec>) {
    if let Expr::FunctionCall { over: Some(spec), .. } = e {
        found.push(spec.clone());
    }
    parts(e).into_iter().for_each(|part| collect_windows(part, found));
}

/// The rows leave a query in the order of its last window.
fn window_order(q: &QuerySpec, items: Vec<&mut Expr>, table: Option<&str>) -> Option<Vec<OrderByExpr>> {
    let mut windows = Vec::new();
    items.into_iter().for_each(|e| collect_windows(e, &mut windows));
    let mut order = Vec::new();
    for spec in windows.into_iter().rev() {
        let spec = match &spec.window_ref {
            Some(name) => q.window_defs.iter().find(|w| w.name.same_name(name))?.spec.clone(),
            None => spec,
        };
        order.extend(spec.partition_by.into_iter().map(|expr| OrderByExpr { expr, asc: true }).chain(spec.order_by));
    }
    // A constant or a subquery without a table gives no order.
    order.retain(|item| {
        let mut read = Vec::new();
        collect_columns(&mut item.expr.clone(), &mut read) && !read.is_empty()
    });
    for item in &mut order {
        if let (Expr::Ident(name) | Expr::QuotedIdent(name), Some(table)) = (&item.expr, table) {
            item.expr = Expr::CompoundIdent(vec![table.to_owned(), name.clone()]);
        } else if renamed(&item.expr, q) {
            return None;
        }
    }
    Some(order)
}

fn without_repeated(order: Vec<OrderByExpr>) -> Vec<OrderByExpr> {
    let mut unique: Vec<OrderByExpr> = Vec::with_capacity(order.len());
    for item in order {
        let same = |other: &OrderByExpr| other.expr == item.expr
            || !matches!((&other.expr, &item.expr), (Expr::CompoundIdent(a), Expr::CompoundIdent(b)) if a.len() == b.len()
                && !a.iter().zip(b).all(|(a, b)| a.same_name(b)))
                && column_name(&other.expr).zip(column_name(&item.expr)).is_some_and(|(a, b)| a.same_name(b));
        if !unique.iter().any(same) {
            unique.push(item);
        }
    }
    unique
}

fn is_concatenation(e: &Expr) -> bool {
    matches!(e, Expr::FunctionCall { name, over: None, within_group: None, .. }
        if name.parts.len() == 1 && name.table_name().same_name("STRING_AGG"))
}

fn concatenates(e: &mut Expr) -> bool {
    is_concatenation(e) || parts(e).into_iter().any(concatenates)
}

fn order_concatenation(e: &mut Expr, order: &[OrderByExpr]) {
    if is_concatenation(e) {
        if let Expr::FunctionCall { within_group, .. } = e {
            *within_group = Some(order.to_vec());
        }
    } else {
        parts(e).into_iter().for_each(|part| order_concatenation(part, order));
    }
}

/// The columns that an expression reads, or false if a subquery hides them.
fn collect_columns(e: &mut Expr, found: &mut Vec<String>) -> bool {
    match e {
        Expr::Ident(name) | Expr::QuotedIdent(name) => found.push(name.clone()),
        Expr::CompoundIdent(path) => found.extend(path.last().cloned()),
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => return false,
        _ => return parts(e).into_iter().all(|part| collect_columns(part, found)),
    }
    true
}

/// The indexes of a table by their id. 1 is the clustered index.
pub(super) fn table_indexes(
    conn: &Connection, vars: &dyn SessionVarsView, catalog: Option<&str>, table: &TableMeta,
) -> Result<BTreeMap<i64, ScanIndex>, SqlError> {
    if table.object_id > 0 {
        return load_indexes(conn, catalog.unwrap_or("main"), table.object_id);
    }
    if let Some(indexes) = vars.temp_indexes(table)? {
        return Ok(indexes);
    }
    // The catalog of a table variable keeps only the primary key.
    let key: Vec<_> = table.columns.iter().filter(|c| c.is_primary_key).map(|c| (c.name.clone(), true)).collect();
    Ok(if key.is_empty() { BTreeMap::new() } else { BTreeMap::from([(1, ScanIndex { key, included: Vec::new(), unique: true })]) })
}

/// Whether the rows of the table itself have the order of this index.
fn is_storage_order(table: &TableMeta, index: &ScanIndex) -> bool {
    matches!(index.key.as_slice(), [(name, true)]
        if table.custom_identity().is_none() && table.columns.iter().any(|c| c.is_identity && c.name.same_name(name)))
}

/// The target of a write, and what the write reads and changes.
pub(super) struct Target<'a> {
    pub name: &'a ObjectName,
    pub table: &'a TableMeta,
    pub filter: Option<&'a Expr>,
    pub sets: &'a [(String, Expr)],
    pub top: Option<&'a TopClause>,
}

/// The ORDER BY clause that makes a write read its target like the server, and
/// whether the clause has a descending column. A heap gives an empty text.
pub(super) fn target_order(
    target: &Target<'_>, scope: &[ScopeColumn], ctx: &mut BindContext<'_>,
) -> Result<(String, bool), SqlError> {
    let Target { name, table, filter, sets, top } = target;
    let catalog = match ctx.resolve_relation(name) {
        Ok(Relation::Table(target)) => target.attached_catalog,
        _ => None,
    };
    let read = QuerySpec {
        projection: sets.iter().map(|(_, value)| SelectItem::Expr { expr: value.clone(), alias: None }).collect(),
        where_clause: filter.cloned(),
        ..Default::default()
    };
    let mut indexes = table_indexes(ctx.conn, ctx.vars, catalog.as_deref(), table)?;
    let changes = |index: &ScanIndex| index.key.iter().any(|(key, _)| sets.iter().any(|(name, _)| name.same_name(key)));
    // Except for a single row, a change of a unique clustered key reads the
    // whole row, and a write avoids an index whose key it changes.
    if !takes_one_row(*top) {
        let moved = indexes.get(&1).filter(|index| index.unique && changes(index)).cloned();
        let percent = top.is_some_and(|top| top.percent);
        let whole = |index: &ScanIndex| moved.as_ref().is_none_or(|key| {
            table.columns.iter().all(|c| index.holds(&c.name) || key.holds(&c.name))
        });
        indexes.retain(|id, index| *id == 1 || whole(index) && (percent || !changes(index)));
    }
    let Some(order) = index_order(table, indexes, &read) else { return Ok((String::new(), false)) };
    let mut terms = Vec::new();
    for (column, ascends) in &order {
        let Some(found) = scope.iter().find(|c| c.display_name.same_name(column)) else { return Ok((String::new(), false)) };
        let path = found.qualifier.iter().cloned().chain([column.clone()]).collect();
        let value = lower_expr(&Expr::CompoundIdent(path), ctx, scope)?.sort_key()?.sql;
        terms.push(if *ascends { value } else { format!("{value} DESC") });
    }
    Ok((format!(" ORDER BY {}", terms.join(", ")), order.iter().any(|(_, ascends)| !ascends)))
}

fn scan_order(
    ctx: &BindContext<'_>, catalog: Option<&str>, table: &TableMeta, q: &QuerySpec,
) -> Result<Option<Vec<(String, bool)>>, SqlError> {
    let indexes = table_indexes(ctx.conn, ctx.vars, catalog, table)?;
    if indexes.len() == 1 && indexes.get(&1).is_some_and(|scan| is_storage_order(table, scan)) {
        // The table itself has this order.
        return Ok(None);
    }
    Ok(index_order(table, indexes, q))
}

/// The order of the clustered index, or of the narrowest index that holds what
/// the query reads.
fn index_order(
    table: &TableMeta, mut indexes: BTreeMap<i64, ScanIndex>, q: &QuerySpec,
) -> Option<Vec<(String, bool)>> {
    let clustered = indexes.remove(&1);
    let leading = clustered.as_ref().and_then(|scan| scan.key.first()).map(|(name, _)| name);
    let mut read = Vec::new();
    let mut seeks = false;
    let mut known = !q.projection.iter().any(|item| !matches!(item, SelectItem::Expr { .. }));
    if let Some(condition) = &q.where_clause {
        known &= collect_columns(&mut condition.clone(), &mut read);
        seeks = leading.is_some_and(|key| read.iter().any(|name| name.same_name(key)));
    }
    for item in &q.projection {
        if let SelectItem::Expr { expr, .. } = item {
            known &= collect_columns(&mut expr.clone(), &mut read);
        }
    }
    let width = |index: &ScanIndex| -> i64 {
        table.columns.iter().filter(|c| index.holds(&c.name) || clustered.as_ref().is_some_and(|s| s.key.iter().any(|(k, _)| k.same_name(&c.name))))
            .map(|c| i64::from(c.sql_type.max_length_bytes())).map(|n| if n < 0 { 8000 } else { n }).sum()
    };
    // Of two indexes with the same width the server takes the newer one.
    let narrow = (known && !seeks).then(|| indexes.values().rev().filter(|index| read.iter().all(|name| {
        index.holds(name) || clustered.as_ref().is_some_and(|scan| scan.key.iter().any(|(key, _)| key.same_name(name)))
    })).min_by_key(|index| width(index))).flatten();
    let base = clustered.as_ref().map(|scan| scan.key.clone()).unwrap_or_default();
    match (narrow, base) {
        (Some(index), base) => {
            let mut order = index.key.clone();
            order.extend(base.into_iter().filter(|(name, _)| !index.key.iter().any(|(key, _)| key.same_name(name))));
            Some(order)
        }
        (None, base) if base.is_empty() => None,
        (None, base) => Some(base),
    }
}

/// The indexes that hold every row, by their id.
fn load_indexes(conn: &Connection, catalog: &str, object_id: i64) -> Result<BTreeMap<i64, ScanIndex>, SqlError> {
    let failed = |e: rusqlite::Error| SqlError::internal(e.to_string());
    let catalog = pockettsql_types::sqlite_ident(catalog);
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT i.index_id, c.name, k.is_descending_key, k.is_included_column OR k.key_ordinal = 0, i.is_unique
         FROM {catalog}.__sys_indexes i
         JOIN {catalog}.__sys_index_columns k ON k.object_id = i.object_id AND k.index_id = i.index_id
         JOIN {catalog}.__sys_columns c ON c.object_id = k.object_id AND c.column_id = k.column_id
         WHERE i.object_id = ?1 AND i.has_filter = 0 AND i.is_disabled = 0
         ORDER BY i.index_id, k.key_ordinal")).map_err(failed)?;
    let mut rows = stmt.query([object_id]).map_err(failed)?;
    let mut indexes: BTreeMap<i64, ScanIndex> = BTreeMap::new();
    while let Some(row) = rows.next().map_err(failed)? {
        let index = indexes.entry(row.get(0).map_err(failed)?).or_default();
        index.unique = row.get(4).map_err(failed)?;
        let name: String = row.get(1).map_err(failed)?;
        if row.get(3).map_err(failed)? {
            index.included.push(name);
        } else {
            index.key.push((name, !row.get::<_, bool>(2).map_err(failed)?));
        }
    }
    indexes.retain(|_, index| !index.key.is_empty());
    Ok(indexes)
}
