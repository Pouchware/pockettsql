//! Where a statement can use NEXT VALUE FOR. These errors stop the batch
//! before its first statement.
use pockettsql_types::error::SqlError;

use crate::ast::*;
use crate::relations::Relations;

const CLAUSES: &str = "NEXT VALUE FOR function is not allowed in the TOP, OVER, OUTPUT, ON, WHERE, GROUP BY, HAVING, or ORDER BY clauses.";

fn message(number: i32) -> &'static str {
    match number {
        11716 => "NEXT VALUE FOR function does not support the PARTITION BY clause.",
        11718 => "NEXT VALUE FOR function does not support an empty OVER clause.",
        11719 => "NEXT VALUE FOR function is not allowed in check constraints, default objects, computed columns, views, user-defined functions, user-defined aggregates, user-defined table types, sub-queries, common table expressions, derived tables or return statements.",
        11721 => "NEXT VALUE FOR function cannot be used directly in a statement that uses a DISTINCT, UNION, UNION ALL, EXCEPT or INTERSECT operator.",
        11723 => "NEXT VALUE FOR function cannot be used directly in a statement that contains an ORDER BY clause unless the OVER clause is specified.",
        11725 => "An expression that contains a NEXT VALUE FOR function cannot be passed as an argument to an aggregate.",
        11736 => "Only one instance of NEXT VALUE FOR function per sequence object is allowed in SET or SELECT with variable assignment.",
        11738 => "The use of NEXT VALUE FOR function is not allowed in this context.",
        11739 => "NEXT VALUE FOR function cannot be used if ROWCOUNT option has been set, or the query contains TOP or OFFSET.",
        11741 => "NEXT VALUE FOR function cannot be used within CASE, CHOOSE, COALESCE, IIF, ISNULL and NULLIF.",
        11742 => "NEXT VALUE FOR function can only be used with MERGE if it is defined within a default constraint on the target table for insert actions.",
        _ => CLAUSES,
    }
}

pub fn sequence_error(number: i32) -> SqlError {
    SqlError::new(number, if number == 11736 { 16 } else { 15 }, 1, message(number))
}

/// The error of a use inside a function call, if its place allows it.
pub(crate) fn call_error(name: &str, windowed: bool) -> Option<i32> {
    let name = name.to_ascii_uppercase();
    match name.as_str() {
        "CHOOSE" | "COALESCE" | "IIF" | "ISNULL" | "NULLIF" => Some(11741),
        "COUNT" | "COUNT_BIG" | "SUM" | "AVG" | "MIN" | "MAX" | "STDEV" | "STDEVP" | "VAR" | "VARP"
            | "STRING_AGG" | "CHECKSUM_AGG" | "APPROX_COUNT_DISTINCT" => Some(if windowed { 11720 } else { 11725 }),
        _ => None,
    }
}

fn query_error(q: &SelectStmt, uses: &Relations<'_>) -> Option<i32> {
    let mut body = &q.body;
    while let SetExpr::Parenthesized(inner) = body {
        body = &inner.body;
    }
    match body {
        SetExpr::SetOp { .. } => return Some(11721),
        SetExpr::Query(b) if b.distinct => return Some(11721),
        SetExpr::Query(b) if b.top.is_some() => return Some(11739),
        _ => {}
    }
    if q.offset.is_some() {
        return Some(11739);
    }
    (!q.order_by.is_empty() && uses.sequences.iter().any(|(_, over, _)| over.is_none())).then_some(11723)
}

fn repeated(uses: &Relations<'_>) -> Option<i32> {
    let key = |n: &ObjectName| (n.schema_name().unwrap_or("dbo").to_lowercase(), n.table_name().to_lowercase());
    let uses = &uses.sequences;
    uses.iter().enumerate().any(|(i, (name, ..))| uses[..i].iter().any(|(other, ..)| key(name) == key(other)))
        .then_some(11736)
}

impl Stmt {
    /// Check the uses of NEXT VALUE FOR in this statement, not in the
    /// statements that it contains.
    pub(crate) fn check_sequence_use(&self) -> Result<(), SqlError> {
        let mut r = Relations::default();
        let whole = match self {
            Stmt::Print(e) => { r.within(11738, |r| r.expr(e)); None }
            Stmt::Return(Some(e)) => { r.within(11719, |r| r.expr(e)); None }
            Stmt::If { condition, .. } | Stmt::While { condition, .. } => { r.expr(condition); None }
            Stmt::Declare(items) => { r.exprs(items.iter().filter_map(|d| d.init.as_ref())); repeated(&r) }
            Stmt::CreateTable(t) => {
                r.within(11719, |r| {
                    r.exprs(t.columns.iter().flat_map(|c| c.computed_expr.iter().chain(&c.check_expr)));
                    r.exprs(t.constraints.iter().filter_map(|c| match c {
                        TableConstraint::Check { expr, .. } => Some(expr),
                        _ => None,
                    }));
                });
                None
            }
            Stmt::SetVar { value, .. } => { r.expr(value); repeated(&r) }
            Stmt::SelectAssign(q) => {
                r.exprs(q.assignments.iter().map(|(_, e)| e));
                match repeated(&r) {
                    _ if r.sequences.is_empty() => None,
                    _ if q.distinct => Some(11721),
                    _ if q.top.is_some() => Some(11739),
                    other => other,
                }
            }
            Stmt::CreateView(v) => { r.within(11719, |r| r.select(&v.query)); None }
            Stmt::Merge(_) => { r.within(11742, |r| r.statement(self)); None }
            Stmt::Select(q) => {
                r.select(q);
                query_error(q, &r).filter(|_| !r.sequences.is_empty())
            }
            Stmt::Insert(i) => {
                r.statement(self);
                match &i.source {
                    _ if r.sequences.is_empty() => None,
                    _ if i.top.is_some() => Some(11739),
                    InsertSource::Select(q) => query_error(q, &r),
                    _ => None,
                }
            }
            Stmt::Update(u) => {
                r.statement(self);
                u.top.as_ref().filter(|_| !r.sequences.is_empty()).map(|_| 11739)
            }
            _ => { r.statement(self); None }
        };
        for (_, over, place) in &r.sequences {
            let over = over.and_then(|w| {
                if !w.partition_by.is_empty() { Some(11716) }
                else if w.order_by.is_empty() && w.window_ref.is_none() { Some(11718) }
                else { None }
            });
            if let Some(number) = place.or(over) {
                return Err(sequence_error(number));
            }
        }
        whole.map_or(Ok(()), |number| Err(sequence_error(number)))
    }
}
