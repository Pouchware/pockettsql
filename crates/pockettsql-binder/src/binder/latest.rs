//! The last row of every group, as in
//!
//! ```sql
//! SELECT ... FROM t AS a WHERE a.time = (SELECT MAX(b.time) FROM t AS b WHERE b.customer = a.customer)
//! ```
//!
//! SQLite looks for the last time once for each row of `t`. With the condition
//! `(a.customer, a.time) IN (SELECT b.customer, MAX(b.time) FROM t AS b GROUP BY b.customer)`
//! it finds the times of all groups first, and then only those rows. The
//! original condition follows from it but stays, so the types only have to
//! compare the same way in both.
use pockettsql_parser::{BinaryOp, Expr, FunctionArg, QuerySpec, SelectItem, SelectStmt, SetExpr, TableFactor};
use pockettsql_types::SqlType;
use pockettsql_types::collation::Name;

use super::known::{conjuncts, select};
use super::{ScopeColumn, select::is_one_total, select::relation_name};

pub(super) struct Latest {
    pub key: Expr,
    pub value: Expr,
    pub groups: SelectStmt,
}

fn column(e: &Expr) -> Option<(&str, &str)> {
    match e {
        Expr::CompoundIdent(parts) => match parts.as_slice() {
            [source, name] => Some((source, name)),
            _ => None,
        },
        _ => None,
    }
}

/// The only relation of a query, if it is a plain table.
fn table(q: &QuerySpec) -> Option<(&TableFactor, &str, String)> {
    let [entry] = q.from.as_slice() else { return None };
    match &entry.factor {
        factor @ TableFactor::Table { name, system_time: None, tablesample: None, .. } if entry.joins.is_empty() => {
            Some((factor, name.table_name(), relation_name(factor, false)))
        }
        _ => None,
    }
}

/// What to add to the WHERE of a query that reads the last or first rows of all groups.
pub(super) fn of_groups(q: &QuerySpec, scope: &[ScopeColumn]) -> Option<Latest> {
    let (_, own_table, own) = table(q)?;
    let mut parts = Vec::new();
    conjuncts(q.where_clause.as_ref()?, &mut parts);
    let is_last = |e: &Expr| matches!(e, Expr::BinaryOp { op: BinaryOp::Eq, right, .. } if matches!(**right, Expr::Subquery(_)));
    let at = parts.iter().position(|e| is_last(e))?;
    let Expr::BinaryOp { left: value, right, .. } = parts.remove(at) else { return None };
    // With a condition that finds few rows the other groups would be in vain.
    if parts.iter().any(|e| !matches!(e, Expr::BinaryOp { op: BinaryOp::Neq, .. } | Expr::IsNull { .. })) {
        return None;
    }
    let Expr::Subquery(sub) = &**right else { return None };
    let SetExpr::Query(inner) = &sub.body else { return None };
    if !sub.ctes.is_empty() || sub.for_xml.is_some() || sub.for_json.is_some() || sub.offset.is_some() || !is_one_total(inner) {
        return None;
    }
    let (factor, inner_table, inner_name) = table(inner)?;
    if !inner_table.same_name(own_table) || inner_name.same_name(&own) {
        return None;
    }
    let [SelectItem::Expr { expr: total @ Expr::FunctionCall { name, args, .. }, .. }] = inner.projection.as_slice() else { return None };
    let [FunctionArg::Expr(of)] = args.as_slice() else { return None };
    if !["MAX", "MIN"].iter().any(|f| name.table_name().same_name(f)) {
        return None;
    }
    let (Some((value_source, value_name)), Some((of_source, of_name))) = (column(value), column(of)) else { return None };
    let Some(Expr::BinaryOp { op: BinaryOp::Eq, left: a, right: b }) = &inner.where_clause else { return None };
    let (inner_key, key) = if column(a)?.0.same_name(&inner_name) { (a, b) } else { (b, a) };
    let ((key_source, key_name), (inner_source, inner_key_name)) = (column(key)?, column(inner_key)?);
    let same = value_source.same_name(&own) && key_source.same_name(&own) && of_source.same_name(&inner_name)
        && inner_source.same_name(&inner_name) && value_name.same_name(of_name) && key_name.same_name(inner_key_name);
    let ty = |name: &str| scope.iter().find(|c| c.display_name.same_name(name)).map(|c| &c.sql_type);
    if !same || !ty(key_name)?.is_integer() || !(ty(value_name)?.is_integer() || matches!(ty(value_name)?, SqlType::Date | SqlType::DateTime | SqlType::DateTime2(_))) {
        return None;
    }
    let item = |expr: &Expr| SelectItem::Expr { expr: expr.clone(), alias: None };
    let groups = select(QuerySpec {
        projection: vec![item(inner_key), item(total)],
        from: vec![pockettsql_parser::TableRef { factor: factor.clone(), joins: Vec::new() }],
        group_by: vec![(**inner_key).clone()],
        ..Default::default()
    });
    Some(Latest { key: (**key).clone(), value: (**value).clone(), groups })
}
