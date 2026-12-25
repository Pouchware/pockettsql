//! Which texts FOR JSON and the JSON functions write as JSON, and not as a string.
use pockettsql_parser::{Expr, ForJsonSpec, FunctionArg};
use pockettsql_types::SqlType;

use super::{BindContext, ScopeColumn};
use super::startup::truth;

/// The server marks the result of a JSON function.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JsonMark {
    #[default]
    None,
    /// An nvarchar(max). Few expressions keep the mark.
    Long,
    /// JSON_QUERY of a text without `max`. The mark belongs to the type nvarchar(4000), and
    /// any expression that can give this value has it for all its values.
    Short,
}

/// A column of a set operation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SetMark {
    /// The first query has an nvarchar without a mark.
    pub plain: bool,
    pub mark: JsonMark,
}

impl JsonMark {
    pub(crate) fn of_for_json(clause: &ForJsonSpec) -> Self {
        if clause.without_array_wrapper { Self::None } else { Self::Long }
    }

    /// Another type does not have the mark.
    pub fn applies_to(self, ty: &SqlType) -> bool {
        match self {
            Self::None => false,
            Self::Long => matches!(ty, SqlType::NVarChar(None) | SqlType::Json),
            Self::Short => matches!(ty, SqlType::NVarChar(Some(_))),
        }
    }
}

/// The mark of an expression with this type. `argument` tells that a JSON function reads
/// it, and not FOR JSON.
pub(crate) fn json_mark(e: &Expr, ty: &SqlType, argument: bool, ctx: &BindContext<'_>, scope: &[ScopeColumn]) -> JsonMark {
    match ty {
        SqlType::Json => JsonMark::Long,
        SqlType::NVarChar(None) if is_long(e, argument, ctx, scope) => JsonMark::Long,
        SqlType::NVarChar(Some(_)) if is_short(e, ctx, scope) => JsonMark::Short,
        _ => JsonMark::None,
    }
}

fn name_of(e: &Expr) -> Option<(String, Vec<&Expr>, bool)> {
    let Expr::FunctionCall { name, args, over, .. } = e else { return None };
    let args = args.iter().filter_map(|arg| match arg {
        FunctionArg::Expr(e) => Some(e),
        FunctionArg::Star => None,
    }).collect();
    (name.parts.len() == 1).then(|| (name.table_name().to_ascii_uppercase(), args, over.is_some()))
}

fn column_mark(e: &Expr, ctx: &BindContext<'_>) -> JsonMark {
    match e {
        Expr::Ident(name) | Expr::QuotedIdent(name) => ctx.column_semantics(None, name).json,
        Expr::CompoundIdent(parts) => match parts.as_slice() {
            [.., table, name] => ctx.column_semantics(Some(table), name).json,
            [name] => ctx.column_semantics(None, name).json,
            [] => JsonMark::None,
        },
        Expr::Subquery(query) => match &query.for_json {
            Some(clause) => JsonMark::of_for_json(clause),
            None => ctx.last_subquery.json,
        },
        _ => JsonMark::None,
    }
}

/// Whether the argument of JSON_QUERY is a text without `max`.
fn is_bounded(e: &Expr, scope: &[ScopeColumn]) -> bool {
    let bounded = |e: &Expr| is_bounded(e, scope);
    let has_limit = |ty: &SqlType| !matches!(ty, SqlType::NVarChar(None) | SqlType::VarChar(None) | SqlType::Json);
    let column = |table: Option<&str>, name: &str| scope.iter()
        .find(|c| c.answers_to(name) && table.is_none_or(|table| c.qualifier.as_deref().is_some_and(|q| q.eq_ignore_ascii_case(table))))
        .is_some_and(|c| has_limit(&c.sql_type));
    match e {
        Expr::String { .. } | Expr::Null => true,
        Expr::Cast { sql_type, .. } | Expr::Convert { sql_type, .. } => has_limit(sql_type),
        Expr::Collate { expr, .. } => bounded(expr),
        Expr::BinaryOp { left, right, .. } => bounded(left) && bounded(right),
        Expr::Ident(name) | Expr::QuotedIdent(name) => column(None, name),
        Expr::CompoundIdent(parts) => match parts.as_slice() {
            [.., table, name] => column(Some(table), name),
            _ => false,
        },
        Expr::Case { when_clauses, else_clause, .. } =>
            when_clauses.iter().all(|(_, value)| bounded(value)) && else_clause.as_deref().is_none_or(bounded),
        _ => name_of(e).is_some_and(|(name, args, _)| match (name.as_str(), args.as_slice()) {
            ("JSON_VALUE", _) => true,
            ("JSON_QUERY" | "NULLIF" | "UPPER" | "LOWER" | "LTRIM" | "RTRIM" | "TRIM" | "LEFT" | "RIGHT" | "SUBSTRING" | "REPLICATE", [first, ..]) => bounded(first),
            ("ISNULL", [Expr::Null, other]) => bounded(other),
            ("ISNULL", [first, ..]) => bounded(first),
            ("IIF" | "CHOOSE", [_, values @ ..]) | ("COALESCE" | "CONCAT", values) => values.iter().all(|value| bounded(value)),
            _ => false,
        }),
    }
}

/// The value that a CASE has for constant conditions, or None if it depends on a row.
fn chosen<'a>(when_clauses: &'a [(Expr, Expr)], operand: Option<&Expr>, last: Option<&'a Expr>) -> Option<&'a Expr> {
    for (condition, value) in when_clauses {
        let holds = match operand {
            None => truth(condition),
            Some(operand) => truth(&Expr::BinaryOp {
                op: pockettsql_parser::BinaryOp::Eq, left: Box::new(operand.clone()), right: Box::new(condition.clone()),
            }),
        };
        if holds? {
            return Some(value);
        }
    }
    Some(last.unwrap_or(&Expr::Null))
}

fn is_long(e: &Expr, argument: bool, ctx: &BindContext<'_>, scope: &[ScopeColumn]) -> bool {
    let long = |e: &Expr| is_long(e, argument, ctx, scope);
    match e {
        Expr::JsonObject { .. } | Expr::JsonArray { .. } => true,
        Expr::Collate { expr, .. } => long(expr),
        // A conversion to the same type does nothing.
        Expr::Cast { expr, sql_type: SqlType::NVarChar(None), .. } => long(expr),
        Expr::Convert { expr, sql_type: SqlType::NVarChar(None), style: None, .. } => long(expr),
        Expr::Case { operand, when_clauses, else_clause } => {
            let last = else_clause.as_deref();
            match chosen(when_clauses, operand.as_deref(), last) {
                Some(value) => long(value),
                None => argument && last.is_some_and(long),
            }
        }
        _ => match name_of(e) {
            Some((name, args, windowed)) => match (name.as_str(), args.as_slice()) {
                ("JSON_MODIFY", _) => true,
                ("JSON_QUERY", [json, ..]) => !is_bounded(json, scope),
                ("ISNULL", [Expr::Null, other]) => long(other),
                ("ISNULL", [first, ..]) => long(first),
                ("LAG" | "LEAD" | "FIRST_VALUE" | "LAST_VALUE", [first, ..]) => windowed && long(first),
                ("NULLIF", [first, ..]) => argument && long(first),
                ("IIF", [condition, yes, no]) => match truth(condition) {
                    Some(true) => long(yes),
                    Some(false) => long(no),
                    None => argument && long(no),
                },
                ("COALESCE", values) => {
                    let values: Vec<_> = values.iter().filter(|value| !matches!(value, Expr::Null)).collect();
                    match values.as_slice() {
                        [] | [Expr::String { .. }, ..] => false,
                        [only] => long(only),
                        [.., last] => argument && long(last),
                    }
                }
                _ => false,
            },
            None => column_mark(e, ctx) == JsonMark::Long,
        },
    }
}

fn is_short(e: &Expr, ctx: &BindContext<'_>, scope: &[ScopeColumn]) -> bool {
    let short = |e: &Expr| is_short(e, ctx, scope);
    match e {
        Expr::Collate { expr, .. } => short(expr),
        Expr::Cast { expr, sql_type: SqlType::NVarChar(Some(4000)), .. } => short(expr),
        Expr::Convert { expr, sql_type: SqlType::NVarChar(Some(4000)), style: None, .. } => short(expr),
        Expr::Case { when_clauses, else_clause, .. } =>
            when_clauses.iter().any(|(_, value)| short(value)) || else_clause.as_deref().is_some_and(short),
        _ => match name_of(e) {
            Some((name, args, windowed)) => match (name.as_str(), args.as_slice()) {
                ("JSON_QUERY", [json, ..]) => is_bounded(json, scope),
                ("ISNULL", [Expr::Null, other]) => short(other),
                ("ISNULL" | "NULLIF", [first, ..]) => short(first),
                ("LAG" | "LEAD" | "FIRST_VALUE" | "LAST_VALUE", [first, ..]) => windowed && short(first),
                ("IIF" | "CHOOSE", [_, values @ ..]) => values.iter().any(|value| short(value)),
                ("COALESCE", values) => values.iter().any(|value| short(value)),
                _ => false,
            },
            None => column_mark(e, ctx) == JsonMark::Short,
        },
    }
}
