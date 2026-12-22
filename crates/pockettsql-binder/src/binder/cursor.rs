//! What the query of a cursor reads. SQL Server follows the rows of its
//! tables, unless the query makes rows of its own.

use super::*;
use super::grouping::{has_aggregate, has_subquery, has_window};

/// A base table in the FROM clause of a cursor.
#[derive(Debug, Clone, PartialEq)]
pub struct CursorSource {
    pub qualifier: String,
    pub physical_name: String,
    pub attached_catalog: Option<String>,
    /// The columns of a unique key, which finds the row again.
    pub key: Vec<String>,
    /// The columns of the index that gives the order of the rows.
    pub order: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CursorShape {
    pub sources: Vec<CursorSource>,
    /// The order or the limit needs all rows before the first one.
    pub needs_all_rows: bool,
}

/// `None` when a row of the cursor is not a row of its tables.
pub fn cursor_shape(
    stmt: &SelectStmt, conn: &Connection, vars: &dyn SessionVarsView,
) -> Result<Option<CursorShape>, SqlError> {
    let SetExpr::Query(query) = &stmt.body else { return Ok(None) };
    let computes = |e: &Expr| {
        let mut e = e.clone();
        has_aggregate(&mut e) || has_window(&mut e)
    };
    let projected = || query.projection.iter().filter_map(|item| match item {
        SelectItem::Expr { expr, .. } => Some(expr),
        _ => None,
    });
    if !stmt.ctes.is_empty() || stmt.for_json.is_some() || stmt.for_xml.is_some() || query.distinct
        || query.into.is_some() || !query.group_by.is_empty() || query.group_by_sets.is_some()
        || query.having.is_some() || query.from.is_empty() || projected().any(computes)
    {
        return Ok(None);
    }
    let ctx = BindContext::new(conn, vars);
    let mut sources: Vec<CursorSource> = Vec::new();
    let mut first_keys = Vec::new();
    for factor in query.from.iter().flat_map(TableRef::relations) {
        let TableFactor::Table { name, alias, system_time: None, tablesample: None, .. } = factor else { return Ok(None) };
        // A view is no table here. The query itself reports a missing name.
        let Ok(Relation::Table(target)) = ctx.resolve_relation(name) else { return Ok(None) };
        let qualifier = alias.clone().unwrap_or_else(|| name.table_name().to_owned());
        if target.table.storage_rowid().is_err() || sources.iter().any(|s| s.qualifier.same_name(&qualifier)) {
            return Ok(None);
        }
        let keys = table_keys(conn, &target)?;
        let key = keys.iter().find(|key| key.unique).map(|key| key.columns.clone()).unwrap_or_default();
        if sources.is_empty() {
            first_keys = keys;
        }
        sources.push(CursorSource {
            qualifier, key,
            order: Vec::new(),
            physical_name: target.table.physical_name.clone(),
            attached_catalog: target.attached_catalog,
        });
    }
    let scan = if stmt.order_by.is_empty() {
        first_keys.into_iter().find(|key| key.clustered)
    } else {
        first_keys.into_iter().find(|key| key.orders(&stmt.order_by, query, &sources[0]))
    };
    let ordered = stmt.order_by.is_empty() || scan.is_some();
    if let Some(scan) = scan {
        sources[0].order = scan.columns;
    }
    let reads_all = projected().any(|e| has_subquery(&mut e.clone()));
    Ok(Some(CursorShape {
        sources,
        needs_all_rows: !ordered || reads_all || query.top.is_some() || stmt.offset.is_some() || stmt.fetch.is_some(),
    }))
}

struct Key {
    columns: Vec<String>,
    unique: bool,
    clustered: bool,
}

impl Key {
    /// Whether a scan of the index has the order.
    fn orders(&self, order_by: &[OrderByExpr], query: &QuerySpec, source: &CursorSource) -> bool {
        let covered = order_by.iter().zip(&self.columns).all(|(item, column)| {
            let aliased = match &item.expr {
                Expr::Ident(name) => query.projection.iter().find_map(|p| match p {
                    SelectItem::Expr { expr, alias: Some(alias) } if alias.same_name(name) => Some(expr),
                    _ => None,
                }),
                _ => None,
            };
            match aliased.unwrap_or(&item.expr) {
                Expr::Ident(name) | Expr::QuotedIdent(name) => name.same_name(column),
                Expr::CompoundIdent(parts) => matches!(parts.as_slice(), [.., q, name]
                    if q.same_name(&source.qualifier) && name.same_name(column)),
                _ => false,
            }
        });
        covered && (order_by.len() <= self.columns.len() || self.unique)
            && order_by.windows(2).all(|pair| pair[0].asc == pair[1].asc)
    }
}

fn table_keys(conn: &Connection, target: &InsertTarget) -> Result<Vec<Key>, SqlError> {
    if target.attached_catalog.is_none() && target.table.object_id > 0 {
        let indexes = pockettsql_catalog::schema::load_table_indexes(conn, target.table.object_id)?;
        return Ok(indexes.into_iter().filter(|i| !i.columns.is_empty())
            .map(|i| Key { columns: i.columns, unique: i.is_unique, clustered: i.index_id == 1 }).collect());
    }
    // The catalog of the session keeps only the primary key of a temporary table.
    let columns: Vec<String> = target.table.columns.iter().filter(|c| c.is_primary_key).map(|c| c.name.clone()).collect();
    Ok(if columns.is_empty() { Vec::new() } else { vec![Key { columns, unique: true, clustered: true }] })
}
