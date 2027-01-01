//! Keys of GROUP BY that the keys before them already determine. With the
//! primary key of a table in front, its other columns divide no group. Without
//! them SQLite compares less, and can often read the groups from an index.
//! A key that comes before the ones that determine it stays, because it orders
//! the groups.
use pockettsql_catalog::schema::TableMeta;
use pockettsql_parser::{BinaryOp, Expr, FunctionArg, JoinType, QuerySpec, TableRef};
use pockettsql_types::SqlType;
use pockettsql_types::collation::Name;
use rusqlite::Connection;

use super::{ScopeColumn, grouping};

type Column = (String, String);

struct Known<'a> {
    scope: &'a [ScopeColumn],
    /// The tables of the query with their primary keys.
    keys: Vec<(String, Vec<Column>)>,
    /// Columns that are equal in every row.
    equal: Vec<(Column, Column)>,
    columns: Vec<Column>,
    tables: Vec<String>,
}

impl Known<'_> {
    fn column(&self, e: &Expr) -> Option<(Column, &SqlType)> {
        let (source, name) = match e {
            Expr::Ident(name) => (None, name),
            Expr::CompoundIdent(parts) => match parts.as_slice() {
                [.., source, name] => (Some(source), name),
                _ => return None,
            },
            _ => return None,
        };
        let mut found = self.scope.iter().filter(|c| c.display_name.same_name(name)
            && source.is_none_or(|s| c.qualifier.as_ref().is_some_and(|q| q.same_name(s))));
        let (Some(column), None) = (found.next(), found.next()) else { return None };
        Some(((column.qualifier.as_ref()?.name_key(), column.display_name.name_key()), &column.sql_type))
    }

    fn add(&mut self, column: Column) {
        if self.columns.contains(&column) {
            return;
        }
        self.columns.push(column);
        loop {
            let next: Vec<Column> = self.equal.iter()
                .filter_map(|(a, b)| match (self.columns.contains(a), self.columns.contains(b)) {
                    (true, false) => Some(b.clone()),
                    (false, true) => Some(a.clone()),
                    _ => None,
                }).collect();
            if next.is_empty() {
                break;
            }
            self.columns.extend(next);
        }
        for (table, key) in &self.keys {
            if !self.tables.contains(table) && key.iter().all(|c| self.columns.contains(c)) {
                self.tables.push(table.clone());
            }
        }
    }

    fn determines(&self, e: &Expr) -> bool {
        if let Some((column, _)) = self.column(e) {
            return self.tables.contains(&column.0) || self.columns.contains(&column);
        }
        match e {
            Expr::Int(_) | Expr::String { .. } | Expr::Null => return true,
            Expr::FunctionCall { name, over: None, within_group: None, args, .. }
                if name.parts.len() == 1 && !args.iter().any(|a| matches!(a, FunctionArg::Star))
                    && ["YEAR", "MONTH", "DAY", "DATEADD", "DATEDIFF", "DATEPART", "DATENAME", "EOMONTH", "CONCAT", "ISNULL", "COALESCE"]
                        .iter().any(|f| name.table_name().same_name(f)) => {}
            Expr::Cast { .. } | Expr::Unary { .. } | Expr::BinaryOp { .. } => {}
            _ => return false,
        }
        let mut copy = e.clone();
        let parts = grouping::parts(&mut copy);
        !parts.is_empty() && parts.into_iter().all(|part| self.determines(part))
    }
}

/// The same value has one form in these types.
fn exact(ty: &SqlType) -> bool {
    ty.is_integer() || matches!(ty, SqlType::Date | SqlType::UniqueIdentifier)
}

fn equalities<'a>(e: &'a Expr, out: &mut Vec<(&'a Expr, &'a Expr)>) {
    match e {
        Expr::BinaryOp { op: BinaryOp::And, left, right } => {
            equalities(left, out);
            equalities(right, out);
        }
        Expr::BinaryOp { op: BinaryOp::Eq, left, right } => out.push((left, right)),
        _ => {}
    }
}

/// For every key of the query, whether those before it determine it and no
/// condition of the reader needs it.
pub(super) fn determined(q: &QuerySpec, tables: &[(String, TableMeta)], scope: &[ScopeColumn], needed: &[Column], conn: &Connection) -> Vec<bool> {
    let mut keys = Vec::new();
    if q.group_by.len() > 1 {
        for (alias, table) in tables.iter().filter(|(_, table)| table.object_id > 0) {
            let Ok(indexes) = pockettsql_catalog::load_table_indexes(conn, table.object_id) else { continue };
            if let Some(index) = indexes.iter().find(|index| index.is_primary_key && !index.columns.is_empty()) {
                let alias = alias.name_key();
                keys.push((alias.clone(), index.columns.iter().map(|c| (alias.clone(), c.name_key())).collect()));
            }
        }
    }
    let mut known = Known { scope, keys, equal: Vec::new(), columns: Vec::new(), tables: Vec::new() };
    // The condition of an outer join does not hold in every row.
    let joins = |entry: &TableRef| entry.joins.iter().map(|j| j.join_type).collect::<Vec<_>>();
    let mut pairs = Vec::new();
    q.where_clause.iter().for_each(|w| equalities(w, &mut pairs));
    for entry in q.from.iter().filter(|entry| !joins(entry).iter().any(|j| matches!(j, JoinType::Right | JoinType::Full))) {
        entry.joins.iter().filter(|j| j.join_type == JoinType::Inner).filter_map(|j| j.on.as_ref()).for_each(|on| equalities(on, &mut pairs));
    }
    known.equal = pairs.into_iter().filter_map(|(a, b)| {
        let ((a, a_type), (b, b_type)) = (known.column(a)?, known.column(b)?);
        (a_type == b_type && exact(a_type)).then_some((a, b))
    }).collect();
    q.group_by.iter().map(|key| {
        if known.determines(key) {
            // A condition on a computed column has no name here.
            let name = known.column(key).map_or_else(Default::default, |(column, _)| column);
            return !needed.contains(&name);
        }
        if let Some((column, _)) = known.column(key).filter(|(_, ty)| exact(ty)) {
            known.add(column);
        }
        false
    }).collect()
}
