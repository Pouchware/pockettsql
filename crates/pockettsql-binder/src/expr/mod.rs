use pockettsql_types::type_pair::{self, Operation};
use pockettsql_types::collation::Name;
use std::collections::HashMap;

use pockettsql_catalog::find_fulltext_index;
use pockettsql_parser::{
    ODBC_CONCAT,
    BinaryOp, Expr, FunctionArg, FunctionKind, ObjectName, Quantifier, Stmt, UnaryOp,
};
use pockettsql_types::collation::database_collation;
use pockettsql_types::{SqlError, SqlType, SqlValue, parse_guid_str};

use crate::binder::{BindContext, ScopeColumn};
use crate::lower::{sql_value_to_sqlite_param, sqlite_ident};
use crate::subst::{Arguments, subst_expr};

mod argument_types;
mod arity;
mod change_capture;
mod functions;
mod helpers;
mod object_names;

use functions::*;
pub(crate) use functions::{known_int, group_by_expression_error, nested_aggregate_error};
pub use helpers::text_source;
pub(crate) use helpers::{collation_conflict, computes_text, unresolved_collation, text_semantics, projected_collation, user_type};
pub use helpers::{
    lower_comparison_operand, lower_correlated_subquery, normalize_literal_for_column,
};
pub(crate) use helpers::{lower_method_target, lower_xquery, table_of_column, is_repeatable};
pub(crate) use helpers::{fit_integer_literals, widen_branch_type, widen_set_type};
use helpers::*;

#[derive(Debug, Clone)]
pub struct BoundExpr {
    pub sql: String,
    pub sql_type: SqlType,
    pub nullable: bool,
}

impl BoundExpr {
    /// Ordering keys are not projected values. Keep the two paths separate
    /// because a GUID key has a different byte layout from the stored UUID.
    pub(crate) fn into_order_sql(self) -> String {
        if self.sql_type == SqlType::UniqueIdentifier {
            format!("tsql_guid_key({})", self.sql)
        } else if matches!(self.sql_type, SqlType::VarBinary(_)) {
            // Values that differ only in the zeros at the end are equal.
            format!("tsql_bin_key({})", self.sql)
        } else {
            self.with_key_collation().sql
        }
    }

    pub(crate) fn ordered(self, name: Option<&str>) -> String {
        let suffix = unicode_order_suffix(&self.sql_type, name);
        let mut sql = self.into_order_sql();
        sql.push_str(&suffix);
        sql
    }

    /// The key of GROUP BY, ORDER BY or PARTITION BY.
    pub(crate) fn sort_key(self) -> Result<Self, SqlError> {
        check_sortable(&self.sql_type)?;
        Ok(self.with_key_collation())
    }

    /// The key of GROUP BY or PARTITION BY: also binary values that differ only
    /// in the zeros at the end are equal.
    pub(crate) fn group_key(self, clause: &str) -> Result<Self, SqlError> {
        check_key(&self.sql_type, clause)?;
        let mut key = self.sort_key()?;
        if matches!(key.sql_type, SqlType::VarBinary(_)) {
            key.sql = format!("tsql_bin_key({})", key.sql);
        }
        Ok(key)
    }

    /// Computed keys cannot inherit comparison semantics from a declaration.
    /// Collation preserves the original value, including its time zone offset.
    pub(crate) fn with_key_collation(mut self) -> Self {
        if let Some(collation) = self.sql_type.storage_key_collation() {
            self.sql = format!("({}) COLLATE {collation}", self.sql);
        }
        self
    }
}

pub(crate) fn unicode_order_suffix(ty: &SqlType, name: Option<&str>) -> String {
    let name = name.unwrap_or_else(|| database_collation().name);
    let compared = pockettsql_types::collation::comparison_name(name, ty);
    if compared == name { String::new() } else { format!(" COLLATE {compared}") }
}

fn comparison_name<'a>(name: &'a str, left: &SqlType, right: &SqlType) -> &'a str {
    use pockettsql_types::collation::comparison_name;
    comparison_name(comparison_name(name, left), right)
}

fn checked_integer(sql: String, ty: &SqlType) -> String {
    match ty {
        SqlType::TinyInt | SqlType::SmallInt => format!("tsql_checked_small({sql}, {})", u8::from(*ty == SqlType::TinyInt)),
        SqlType::Int => format!("tsql_checked_int({sql})"),
        SqlType::BigInt => format!("tsql_checked_bigint({sql})"),
        _ => sql,
    }
}

// Simple CASE, IN and BETWEEN compare several values with one common type.
// Put the collation on the left: SQLite ignores collations on IN-list items.
/// The client sends the ciphertext of a value that it compares with an
/// encrypted column. Compare the stored bytes, not the declared type.
fn compare_ciphertext<'a>(
    ctx: &BindContext<'_>, exprs: impl IntoIterator<Item = &'a Expr>, values: &mut [BoundExpr],
) -> Result<(), SqlError> {
    if !values.iter().any(|v| is_binary_value(&v.sql_type)) {
        return Ok(());
    }
    for (expr, value) in exprs.into_iter().zip(values) {
        if !is_binary_value(&value.sql_type) && ctx.is_encrypted_column(expr)? {
            value.sql_type = SqlType::VarBinary(None);
        }
    }
    Ok(())
}

/// A binary operand takes the type of the other operands.
/// Lowered SQL quotes each name of a column with double quotes.
fn names_column(sql: &str) -> bool {
    sql.split('\'').step_by(2).any(|code| code.contains('"') || code.contains("__item"))
}

fn convert_binary_operands(values: &mut [BoundExpr], compared: bool) -> Result<(), SqlError> {
    if !values.iter().any(|v| is_binary_value(&v.sql_type)) {
        return Ok(());
    }
    let mut ty = values.iter().map(|v| &v.sql_type).filter(|ty| !is_binary_value(ty)).fold(SqlType::Null, widen_branch_type);
    // The small integer of a row cuts the bytes to its width, and the one of
    // a variable does not.
    if compared && matches!(ty, SqlType::TinyInt | SqlType::SmallInt)
        && !values.iter().any(|v| !is_binary_value(&v.sql_type) && names_column(&v.sql))
    {
        ty = SqlType::Int;
    }
    for value in values.iter_mut().filter(|v| is_binary_value(&v.sql_type)) {
        let source = if value.sql_type == SqlType::RowVersion { SqlType::Binary(8) } else { value.sql_type.clone() };
        if ty.is_string() || pockettsql_types::convert::applies(&source, &ty) {
            value.sql = branch_sql(std::mem::take(&mut value.sql), &source, &ty);
            value.sql_type = ty.clone();
            value.nullable = true;
        }
    }
    Ok(())
}

pub(crate) fn check_sortable(ty: &SqlType) -> Result<(), SqlError> {
    check_key(ty, "ORDER BY")
}

/// Whether the SQL of a name with dots reads a property of a column, which has
/// no name of its own.
pub fn is_property(sql: &str) -> bool {
    sql.starts_with("tsql_spatial(")
}

fn check_key(ty: &SqlType, clause: &str) -> Result<(), SqlError> {
    match ty {
        SqlType::Geometry | SqlType::Geography => Err(SqlError::new(249, 16, 1, format!(
            "The type \"{}\" is not comparable. It cannot be used in the {clause} clause.", ty.sql_server_name()))),
        ty if ty.is_comparable() => Ok(()),
        _ => Err(not_comparable(ty, 2)),
    }
}

fn not_comparable(ty: &SqlType, state: u8) -> SqlError {
    if *ty == SqlType::Xml {
        SqlError::new(305, 16, 1, "The XML data type cannot be compared or sorted, except when using the IS NULL operator.")
    } else {
        SqlError::new(306, 16, state, "The text, ntext, and image data types cannot be compared or sorted, except when using IS NULL or LIKE operator.")
    }
}

/// The large types and xml have no comparison operators.
/// An error about a comparison names the narrowest type of an integer literal.
fn compared_type<'a>(expr: &Expr, ty: &'a SqlType) -> std::borrow::Cow<'a, SqlType> {
    use std::borrow::Cow;
    let value = match expr {
        Expr::Int(text) => text.parse::<i64>().ok(),
        Expr::Unary { op: UnaryOp::Minus, expr } => match expr.as_ref() {
            Expr::Int(text) => text.parse::<i64>().ok().map(|n| -n),
            _ => None,
        },
        _ => None,
    };
    match value.filter(|_| *ty == SqlType::Int) {
        Some(0..=255) => Cow::Owned(SqlType::TinyInt),
        Some(-32768..=32767) => Cow::Owned(SqlType::SmallInt),
        _ => Cow::Borrowed(ty),
    }
}

fn check_compared(l: (&Expr, &SqlType), r: (&Expr, &SqlType), operator: &str) -> Result<(), SqlError> {
    check_comparable(&compared_type(l.0, l.1), &compared_type(r.0, r.1), operator)
}

/// Check the first operand against each of the others.
fn check_all_compared<'a>(operands: impl IntoIterator<Item = &'a Expr>, keys: &[BoundExpr]) -> Result<(), SqlError> {
    let mut operands = operands.into_iter().zip(keys).map(|(expr, key)| (expr, &key.sql_type));
    let Some(first) = operands.next() else { return Ok(()) };
    operands.try_for_each(|other| check_compared(first, other, "equal to"))
}

pub(crate) fn check_comparable(l: &SqlType, r: &SqlType, operator: &str) -> Result<(), SqlError> {
    if [l, r].into_iter().any(|ty| matches!(ty, SqlType::Geometry | SqlType::Geography)) {
        return type_pair::check(Operation::Compare(operator), l, r);
    }
    if [l, r].into_iter().all(type_pair::knows) && *l != SqlType::Null && *r != SqlType::Null {
        return type_pair::check(Operation::Compare(operator), l, r);
    }
    let large = match (l.is_comparable(), r.is_comparable()) {
        (true, true) => return Ok(()),
        (false, _) => l,
        _ => r,
    };
    if *l == SqlType::Null || *r == SqlType::Null {
        return Err(not_comparable(large, 1));
    }
    Err(SqlError::new(206, 16, 2, format!("Operand type clash: {} is incompatible with {}", l.sql_server_name(), r.sql_server_name())))
}

fn operator_name(op: &BinaryOp) -> &'static str {
    match op {
        BinaryOp::Neq => "not equal to",
        BinaryOp::Lt => "less than",
        BinaryOp::Le => "less than or equal to",
        BinaryOp::Gt => "greater than",
        BinaryOp::Ge => "greater than or equal to",
        _ => "equal to",
    }
}

/// Give the branches of a conditional the common type where the conversion
/// depends on the type of the branch. The session decides how text is read as
/// a date, but not how a date of another branch is.
/// The branches of a CASE, to find out whether its result can be NULL.
#[derive(Default)]
struct Branches {
    /// The condition if it is constant, whether the value can be NULL, and its type.
    list: Vec<(Option<bool>, bool, SqlType)>,
}

impl Branches {
    fn add(&mut self, condition: Option<bool>, value: &BoundExpr) {
        self.list.push((condition, value.nullable, value.sql_type.clone()));
    }

    /// The type of a constant text that the server chooses before the query runs.
    fn known_type(&self, result: &SqlType) -> Option<SqlType> {
        let at = self.list.iter().position(|(holds, ..)| *holds != Some(false))?;
        let (holds, _, ty) = &self.list[at];
        let known = *holds == Some(true) || at > 0 && at == self.list.len() - 1;
        (known && matches!((ty, result), (SqlType::VarChar(Some(_)), SqlType::VarChar(Some(_))) | (SqlType::NVarChar(Some(_)), SqlType::NVarChar(Some(_)))))
            .then(|| ty.clone())
    }

    /// `converted` tells whether a conversion can fail or lose the value.
    fn nullable(&self, has_else: bool, result: &SqlType, converted: bool) -> bool {
        let last = self.list.iter().position(|(holds, ..)| *holds == Some(true));
        let possible: Vec<_> = self.list[..last.map_or(self.list.len(), |at| at + 1)].iter()
            .filter(|(holds, ..)| *holds != Some(false)).collect();
        // The server looks at all branches again if it has to convert a value.
        let kept = |ty: &SqlType| ty == result || ty.is_string() && result.is_string() || is_binary_value(ty) && is_binary_value(result);
        if (last.is_some() || has_else) && possible.iter().all(|(_, _, ty)| kept(ty)) {
            return possible.iter().any(|(_, nullable, _)| *nullable);
        }
        converted || !has_else || self.list.iter().any(|(_, nullable, _)| *nullable)
    }
}

fn convert_branches(sqls: &mut [String], types: &mut [SqlType]) -> Result<bool, SqlError> {
    let mut ty = SqlType::Null;
    for branch in types.iter() {
        type_pair::check(Operation::Branch, &ty, branch)?;
        ty = widen_branch_type(ty, branch);
    }
    let mut converted = false;
    if ty == SqlType::Null || is_binary_value(&ty) {
        return Ok(converted);
    }
    let exact = |ty: &SqlType| matches!(ty, SqlType::Decimal { .. } | SqlType::Numeric { .. });
    let bits = types.iter().all(|ty| matches!(ty, SqlType::Bit | SqlType::Null) || exact(ty));
    for (sql, source) in sqls.iter_mut().zip(types) {
        let typed = match &ty {
            SqlType::SqlVariant => *source != SqlType::Null,
            SqlType::UniqueIdentifier | SqlType::Char(_) | SqlType::NChar(_) => source.is_string(),
            SqlType::Money | SqlType::SmallMoney => source.is_integer() || source.is_string(),
            ty if ty.is_clr() => source.is_string(),
            ty if ty.is_datetime() => source.is_string() || source.is_numeric() || *source == SqlType::DateTime,
            ty => *source == SqlType::Bit && bits && exact(ty),
        };
        let counted = is_binary_value(source) || ty == SqlType::SqlVariant;
        if *source != ty && (typed || is_binary_value(source)) {
            *sql = branch_sql(std::mem::take(sql), source, &ty);
            *source = ty.clone();
            converted |= counted;
        }
    }
    Ok(converted)
}

pub(crate) fn is_unicode(ty: &SqlType) -> bool {
    matches!(ty, SqlType::NChar(_) | SqlType::NVarChar(_) | SqlType::NText | SqlType::Xml)
}

pub(crate) fn is_binary_value(ty: &SqlType) -> bool {
    matches!(ty, SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::RowVersion)
}

fn normalize_typed_operands(ctx: &mut BindContext<'_>, values: &mut [BoundExpr]) -> Result<(), SqlError> {
    if values.iter().any(|v| v.sql_type == SqlType::SqlVariant) {
        for value in values {
            value.sql = format!("({}) COLLATE TSQL_VARIANT", pack_variant(ctx, &value.sql_type, &value.sql, false)?);
            value.sql_type = SqlType::SqlVariant;
        }
        return Ok(());
    }
    convert_binary_operands(values, true)?;
    // Approximate numerics outrank exact numerics. SQLite compares INTEGER
    // and REAL without rounding the integer and stores DECIMAL as text.
    // Apply the common type before any predicate chooses its comparison key.
    if values.iter().any(|v| matches!(v.sql_type, SqlType::Float | SqlType::Real))
        && values.iter().all(|v| v.sql_type.is_numeric() || v.sql_type.is_string() || v.sql_type == SqlType::Null)
    {
        let ty = values.iter().map(|v| &v.sql_type).fold(SqlType::Null, widen_branch_type);
        for v in values.iter_mut().filter(|v| v.sql_type != ty && v.sql_type != SqlType::Null) {
            v.sql = branch_sql(std::mem::take(&mut v.sql), &v.sql_type, &ty);
            v.sql_type = ty.clone();
        }
        return Ok(());
    }
    if values.iter().any(|v| v.sql_type.is_datetime()) {
        let mut ty = values.iter().map(|v| &v.sql_type).fold(SqlType::Null, widen_branch_type);
        // Text meets a date or time with all seven digits.
        if values.iter().any(|v| v.sql_type.is_string())
            && let SqlType::DateTime2(digits) | SqlType::DateTimeOffset(digits) | SqlType::Time(digits) = &mut ty
        {
            *digits = 7;
        }
        if ty.is_datetime() {
            for v in values.iter_mut() {
                if !matches!(ty, SqlType::Time(_)) && std::mem::discriminant(&v.sql_type) == std::mem::discriminant(&ty) {
                    // More digits do not change the stored value, and it keeps its index.
                    v.sql_type = ty.clone();
                } else if v.sql_type == SqlType::DateTime && matches!(ty, SqlType::DateTime2(_) | SqlType::DateTimeOffset(_)) {
                    // Compare the exact tick, which seven digits cannot hold.
                    let zone = if matches!(ty, SqlType::DateTimeOffset(_)) { " || ' +00:00'" } else { "" };
                    v.sql = format!("(tsql_datetime_instant({}){zone})", v.sql);
                    v.sql_type = ty.clone();
                } else if v.sql_type != ty && (v.sql_type.is_numeric() || ty.common_temporal(&v.sql_type).is_some()) {
                    v.sql = branch_sql(std::mem::take(&mut v.sql), &v.sql_type, &ty);
                    v.sql_type = ty.clone();
                }
            }
        }
    }

    // Text takes the precision and scale of the number that it is compared with.
    if let Some(ty) = values.iter().map(|v| &v.sql_type).filter(|t| t.is_decimal())
        .max_by_key(|t| t.max_length_bytes()).cloned()
    {
        for v in values.iter_mut().filter(|v| v.sql_type.is_string()) {
            v.sql = convert_sql(std::mem::take(&mut v.sql), &v.sql_type, &ty);
            v.sql_type = ty.clone();
        }
    }

    if let Some(ty) = values.iter().map(|v| &v.sql_type).find(|ty| ty.is_clr()).cloned() {
        for v in values.iter_mut().filter(|v| v.sql_type.is_string()) {
            v.sql = convert_sql(std::mem::take(&mut v.sql), &v.sql_type, &ty);
            v.sql_type = ty.clone();
            v.nullable = true;
        }
    }

    if values.iter().any(|v| v.sql_type == SqlType::UniqueIdentifier) {
        for v in values.iter_mut().filter(|v| v.sql_type.is_string()) {
            v.sql = format!("tsql_convert('UNIQUEIDENTIFIER', {}, 0, 0)", v.sql);
            v.sql_type = SqlType::UniqueIdentifier;
        }
    }
    Ok(())
}

/// The name of a stored DATE column in lowered SQL, without its parentheses.
fn date_column(value: &BoundExpr) -> Option<String> {
    column_name(value).filter(|_| value.sql_type == SqlType::Date)
}

/// Whether a comparison can hold the lowered expression more than once. Another
/// call of these functions gives another value, and a subquery or a function of
/// the user takes its time again.
fn can_repeat(sql: &str) -> bool {
    const ONCE: [&str; 7] = ["SELECT ", "tsql_newid(", "tsql_rand(", "tsql_crypt_gen_random(", "tsql_encryptbykey(",
        "tsql_encryptbypassphrase(", "tsql_eval_scalar_udf("];
    !ONCE.iter().any(|call| sql.contains(call))
}

/// The function that compares exact numbers hides the index of a column. The
/// column itself has a collation with the same order.
fn number_index_bound(l: &BoundExpr, op: &str, r: &BoundExpr) -> Option<String> {
    let exact = |ty: &SqlType| ty.is_decimal() || ty.is_integer();
    let column = |value: &BoundExpr| column_name(value).filter(|_| value.sql_type.is_decimal());
    if !["=", "<", "<=", ">", ">="].contains(&op) || !exact(&l.sql_type) || !exact(&r.sql_type) {
        return None;
    }
    let text = |value: &BoundExpr| format!("CAST(({}) AS TEXT) COLLATE TSQL_DECIMAL", value.sql);
    match (column(l), column(r)) {
        (None, None) => None,
        _ if !can_repeat(&l.sql) || !can_repeat(&r.sql) => None,
        (l_name, r_name) => Some(format!("{} {op} {}", l_name.unwrap_or_else(|| text(l)), r_name.unwrap_or_else(|| text(r)))),
    }
}

fn column_name(value: &BoundExpr) -> Option<String> {
    let mut name = value.sql.as_str();
    while let Some(inner) = name.strip_prefix('(').and_then(|n| n.strip_suffix(')')) {
        name = inner;
    }
    let quoted = |part: &str| part.len() > 2 && part.starts_with('"') && part.ends_with('"')
        && !part[1..part.len() - 1].contains('"');
    name.split('.').all(quoted).then(|| name.to_owned())
}

/// The comparison `full` of a DATE column with a timestamp, with the day of the
/// timestamp. The column takes the type of the timestamp, and that conversion
/// hides its index, takes most of the time and fails for a date that the older
/// types do not have, which SQL Server compares. The day decides the result for
/// all other days. Each part is NULL wherever the comparison is, so the result
/// is the same in three-valued logic, also below a NOT.
fn date_comparison(column: Option<&str>, op: &str, other: &BoundExpr, full: &str) -> Option<String> {
    let column = column.filter(|_| matches!(other.sql_type, SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_))
        && can_repeat(&other.sql))?;
    let day = format!("substr({}, 1, 10)", other.sql);
    // A stored timestamp starts with its day, so as a text it comes after the
    // date of the same day. This lets it use its own index too.
    let second = " 00:00:01";
    let stored = column_name(other).map(|time| match op {
        "=" => format!(" AND {time} >= {column} AND {time} < {column} || '{second}'"),
        "<" | "<=" => format!(" AND {time} >= {column}"),
        ">" => format!(" AND {time} < {column}"),
        _ => format!(" AND {time} < {column} || '{second}'"),
    }).unwrap_or_default();
    Some(match op {
        "=" => format!("({column} = {day} AND {full}{stored})"),
        "<>" => format!("({column} <> {day} OR {full})"),
        // A date is the first moment of its day.
        "<=" | ">" => format!("({column} {op} {day}{stored})"),
        "<" => format!("({column} <= {day} AND ({column} < {day} OR {full}){stored})"),
        ">=" => format!("({column} >= {day} AND ({column} > {day} OR {full}){stored})"),
        _ => return None,
    })
}

/// Whether a date or time must meet each value of a list by the types of these
/// two, since the values have several types. The first operand is the one to find.
fn needs_pairs(operands: &[BoundExpr]) -> bool {
    let mut types = operands.iter().skip(1).map(|v| &v.sql_type).filter(|ty| **ty != SqlType::Null);
    let first = types.next();
    let same = |ty: &SqlType| first.is_some_and(|first| first == ty || first.is_string() && ty.is_string());
    operands.iter().any(|v| v.sql_type.is_datetime()) && !types.all(same)
}

fn equal(left: &Expr, right: &Expr) -> Expr {
    Expr::BinaryOp { op: BinaryOp::Eq, left: Box::new(left.clone()), right: Box::new(right.clone()) }
}

fn comparison_keys(values: &mut [BoundExpr], collation: Option<String>, ctx: &mut BindContext<'_>) -> Result<(), SqlError> {
    if let Some((first, others)) = values.split_first() {
        for other in others { check_comparable(&first.sql_type, &other.sql_type, "equal to")?; }
    }
    normalize_typed_operands(ctx, values)?;
    // Values of different lengths compare as if zeros followed the shorter one.
    if values.iter().all(|v| is_binary_value(&v.sql_type) || v.sql_type == SqlType::Null)
        && !values.iter().all(|v| matches!(v.sql_type, SqlType::Binary(_) | SqlType::RowVersion) && v.sql_type == values[0].sql_type)
    {
        for value in values {
            value.sql = format!("tsql_bin_key({})", value.sql);
        }
        return Ok(());
    }
    if let Some(first) = values.first_mut() && matches!(first.sql_type, SqlType::DateTimeOffset(_)) {
        first.sql = format!("({}) COLLATE DateTimeOffset_UTC", first.sql);
        return Ok(());
    }
    if let Some(ty) = values.iter().map(|v| &v.sql_type)
        .filter(|t| t.is_numeric())
        .max_by_key(|t| (matches!(t, SqlType::Float | SqlType::Real), t.is_decimal(), t.max_length_bytes(), **t != SqlType::Bit))
        .cloned()
    {
        if ty.is_decimal() {
            for v in values {
                if v.sql_type.is_string() {
                    v.sql = format!("tsql_convert('{}', {}, 0, 0{})", ty.serialize_spec(), v.sql, conversion_source(&v.sql_type, &ty));
                    v.sql_type = ty.clone();
                }
                v.sql = format!("CAST(({}) AS TEXT) COLLATE TSQL_DECIMAL", v.sql);
            }
            return Ok(());
        }
        for v in values.iter_mut().filter(|v| v.sql_type.is_string()) {
            v.sql = format!("tsql_convert('{}', {}, 0, 0{})", ty.serialize_spec(), v.sql, conversion_source(&v.sql_type, &ty));
            v.sql_type = ty.clone();
        }
    } else if let Some(lhs) = values.first_mut() && lhs.sql_type.is_string() {
        let coll = collation.as_deref().unwrap_or_else(|| database_collation().name);
        let coll = pockettsql_types::collation::comparison_name(coll, &lhs.sql_type);
        lhs.sql = format!("({}) COLLATE {coll}", lhs.sql);
    }
    Ok(())
}

pub(crate) fn invalid_variant_argument(position: usize, function: &str) -> SqlError {
    invalid_argument(&SqlType::SqlVariant, position, function)
}

pub(crate) fn invalid_argument(ty: &SqlType, position: usize, function: &str) -> SqlError {
    let name = if *ty == SqlType::Null { "NULL" } else { type_pair::shown(ty) };
    SqlError::new(8116, 16, 1, format!("Argument data type {name} is invalid for argument {} of {function} function.", position + 1))
}

pub(crate) fn invalid_operand(ty: &SqlType, operator: &str) -> SqlError {
    if matches!(ty, SqlType::Geometry | SqlType::Geography | SqlType::HierarchyId) && matches!(operator, "minus" | "'~'") {
        return type_pair::no_operator(ty, operator);
    }
    SqlError::new(8117, 16, 1, format!("Operand data type {} is invalid for {operator} operator.", type_pair::shown(ty)))
}

fn is_bitwise(ty: &SqlType) -> bool {
    ty.is_integer() || matches!(ty, SqlType::Bit | SqlType::Null)
}

/// Bitwise operators work on integers. One operand may be a string or a
/// binary value, which takes the integer type of the other.
fn bitwise_operands(op: BinaryOp, l: &mut BoundExpr, r: &mut BoundExpr) {
    if !matches!(op, BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor) {
        return;
    }
    match (is_bitwise(&l.sql_type), is_bitwise(&r.sql_type)) {
        (true, false) => bitwise_value(r, &l.sql_type),
        (false, true) => bitwise_value(l, &r.sql_type),
        _ => {}
    }
}

fn bitwise_value(value: &mut BoundExpr, ty: &SqlType) {
    let ty = if *ty == SqlType::Null { &SqlType::Int } else { ty };
    value.sql = format!("tsql_convert('{}', {}, 0, 0{})", ty.serialize_spec(), value.sql, conversion_source(&value.sql_type, ty));
    value.sql_type = ty.clone();
    value.nullable = true;
}

/// Reject operand pairs that have no arithmetic or string meaning.
fn check_operand_pair(op: BinaryOp, l: &SqlType, r: &SqlType) -> Result<(), SqlError> {
    let operation = match op {
        BinaryOp::Add => Operation::Add,
        BinaryOp::Sub => Operation::Subtract,
        BinaryOp::Mul => Operation::Multiply,
        BinaryOp::Div => Operation::Divide,
        BinaryOp::Mod => Operation::Modulo,
        BinaryOp::BitAnd => Operation::Bitwise('&'),
        BinaryOp::BitOr => Operation::Bitwise('|'),
        BinaryOp::BitXor => Operation::Bitwise('^'),
        _ => return Ok(()),
    };
    type_pair::check(operation, l, r)
}

fn legacy_result(l: &SqlType, r: &SqlType) -> SqlType {
    if *l == SqlType::DateTime || *r == SqlType::DateTime { SqlType::DateTime } else { SqlType::SmallDateTime }
}

fn string_sum(sql: String, l: &SqlType, r: &SqlType, nullable: bool) -> BoundExpr {
    let sql_type = l.string_sum(r);
    let width = |ty: &SqlType| match ty {
        SqlType::Char(n) | SqlType::NChar(n) => u32::from(*n),
        SqlType::VarChar(n) | SqlType::NVarChar(n) => n.map_or(0, u32::from),
        _ => 0,
    };
    // The bounded types drop whatever does not fit in 8000 bytes.
    let sql = if width(&sql_type) > 0 && width(l) + width(r) > width(&sql_type) {
        format!("tsql_convert('{}', {sql}, 0, 0)", sql_type.serialize_spec())
    } else {
        sql
    };
    BoundExpr { sql, sql_type, nullable }
}

fn binary_sum(l: &SqlType, r: &SqlType) -> SqlType {
    let width = |ty: &SqlType| match ty {
        SqlType::Binary(n) => Some(*n),
        SqlType::VarBinary(n) => *n,
        _ => None,
    };
    let n = width(l).zip(width(r)).map(|(a, b)| a.saturating_add(b).min(8000));
    match (l, r, n) {
        (SqlType::Binary(_), SqlType::Binary(_), Some(n)) => SqlType::Binary(n),
        _ => SqlType::VarBinary(n),
    }
}

impl BoundExpr {
    /// Character functions and LIKE accept typed input. Give them the text
    /// that SQL Server converts it to rather than the storage string.
    /// Text for a function or LIKE, which also read the bytes of a binary
    /// value as characters.
    fn text_argument(self) -> Self {
        let width = match self.sql_type {
            SqlType::Binary(n) => Some(n),
            SqlType::VarBinary(n) => n,
            _ => return self.implicit_text(),
        };
        let ty = SqlType::VarChar(width);
        Self { sql: branch_sql(self.sql, &self.sql_type, &ty), sql_type: ty, nullable: self.nullable }
    }

    pub(crate) fn implicit_text(self) -> Self {
        if !self.sql_type.renders_as_text() || self.sql_type.is_clr() {
            return self;
        }
        let ty = self.sql_type.implicit_text_input();
        let sql = if self.sql_type.is_integer() || matches!(self.sql_type,
            SqlType::Bit | SqlType::Decimal { .. } | SqlType::Numeric { .. })
        {
            self.sql
        } else {
            let hint = conversion_source(&self.sql_type, &ty);
            format!("tsql_convert('{}', {}, 0, 0{hint})", ty.serialize_spec(), self.sql)
        };
        Self { sql, sql_type: ty, nullable: self.nullable }
    }
}

// SQLite stores exact decimals as text. Preserve the distinction at integer casts.
/// An implicit conversion that always takes place.
pub(crate) fn convert_sql(sql: String, source: &SqlType, target: &SqlType) -> String {
    format!("tsql_convert('{}', {sql}, 0, 0{})", target.serialize_spec(), conversion_source(source, target))
}

pub(crate) fn conversion_source(source: &SqlType, target: &SqlType) -> String {
    // Integers of any width share one storage form.
    let plain = source == target && !source.is_clr() || (source.is_integer() && target.is_integer());
    if (target.is_string() && (source.renders_as_text() || *source == SqlType::SqlVariant))
        || (!plain && pockettsql_types::convert::applies(source, target))
        || (!plain && target.is_datetime() && !(*source == SqlType::Date && matches!(target, SqlType::DateTime2(_))) && (source.is_datetime() || source.is_string()))
    {
        // The marker says that no style was given.
        return format!(", '~{}'", source.serialize_spec());
    }
    conversion_hint(source, target).to_owned()
}

/// A value as JSON text, for JSON_OBJECT, JSON_ARRAY and JSON_MODIFY.
pub(crate) fn json_cell(value: &BoundExpr, raw: bool) -> String {
    if value.sql_type == SqlType::Null {
        return "NULL".into();
    }
    let (sql, ty) = if let Some(geography) = pockettsql_types::spatial::is_geography(&value.sql_type) {
        // The server writes a CLR value as an empty XML element.
        (format!("tsql_spatial_element({}, {})", u8::from(geography), value.sql), SqlType::NVarChar(None))
    } else if value.sql_type == SqlType::HierarchyId {
        (format!("CASE WHEN ({}) IS NOT NULL THEN '{}' END", value.sql, pockettsql_types::hierarchy::JSON_ELEMENT), SqlType::NVarChar(None))
    } else {
        (value.sql.clone(), value.sql_type.clone())
    };
    format!("tsql_json_cell({sql}, '{}', {})", ty.serialize_spec(), u8::from(raw))
}

fn json_member(value: &Expr, ctx: &mut BindContext<'_>, scope: &[ScopeColumn]) -> Result<String, SqlError> {
    let bound = lower_expr(value, ctx, scope)?;
    let mark = crate::binder::json_mark(value, &bound.sql_type, true, ctx, scope);
    Ok(json_cell(&bound, mark != crate::binder::JsonMark::None))
}

/// The type of JSON_OBJECT and JSON_ARRAY.
fn json_type(ctx: &BindContext<'_>) -> SqlType {
    if ctx.vars.compat_level() >= 170 { SqlType::Json } else { SqlType::NVarChar(None) }
}

fn conversion_hint(source: &SqlType, target: &SqlType) -> &'static str {
    if source.is_binary() && target.is_string() {
        return ", 'binary'";
    }
    if *source == SqlType::Date && matches!(target, SqlType::DateTime2(_)) {
        return ", 'date'";
    }
    if *source == SqlType::Xml && target.is_string() {
        return ", 'xml'";
    }
    if *target == SqlType::Xml {
        return match source {
            SqlType::Char(_) | SqlType::VarChar(_) | SqlType::Text => ", 'ansi'",
            ty if ty.is_string() => ", 'unicode'",
            _ => "",
        };
    }
    if matches!(target, SqlType::Binary(_) | SqlType::VarBinary(_)) {
        return match source {
            SqlType::NChar(_) | SqlType::NVarChar(_) => ", 'unicode'",
            SqlType::Char(_) | SqlType::VarChar(_) => ", 'ansi'",
            SqlType::TinyInt | SqlType::Bit => ", 'byte'",
            SqlType::SmallInt => ", 'smallint'",
            SqlType::Int => ", 'int'",
            SqlType::Xml => ", 'xml'",
            _ => "",
        };
    }
    if !target.is_integer() {
        return "";
    }
    match source {
        SqlType::BigInt if matches!(target, SqlType::TinyInt | SqlType::SmallInt) => ", 'bigint'",
        SqlType::Decimal { .. } | SqlType::Numeric { .. } => ", 'decimal'",
        SqlType::Char(_) | SqlType::VarChar(_) => ", 'varchar'",
        ty if ty.is_string() => ", 'text'",
        _ => "",
    }
}

/// Normalize before set membership, aggregation or ordering. Changing only
/// output metadata is too late for SQLite to compare mixed storage classes.
pub(crate) fn branch_sql(sql: String, source: &SqlType, target: &SqlType) -> String {
    if source == target || *source == SqlType::Null {
        return sql;
    }
    if matches!(target, SqlType::Char(_) | SqlType::NChar(_)) && source.is_string() {
        return format!("tsql_convert('{}', {sql}, 0, 0{})", target.serialize_spec(), conversion_source(source, target));
    }
    if *target == SqlType::SqlVariant {
        return format!("tsql_variant_pack('{}', {sql})", source.serialize_spec());
    }
    if *target == SqlType::UniqueIdentifier && source.is_string() {
        return format!("tsql_convert('UNIQUEIDENTIFIER', {sql}, 0, 0{})", conversion_source(source, target));
    }
    if target.is_clr() && source.is_string() {
        return convert_sql(sql, source, target);
    }
    if *target == SqlType::Xml && source.is_string() {
        return format!("tsql_convert('XML', {sql}, 0, 0{})", conversion_source(source, target));
    }
    if is_binary_value(source) && !is_binary_value(target)
        && (target.is_string() || pockettsql_types::convert::applies(source, target))
    {
        let hint = conversion_source(source, target);
        return format!("tsql_convert('{}', {sql}, 0, 0{hint})", target.serialize_spec());
    }
    if target.is_datetime() && (source.is_datetime() || source.is_string() || source.is_numeric()) {
        let hint = conversion_source(source, target);
        return format!("tsql_convert('{}', {sql}, 0, 0{hint})", target.serialize_spec());
    }
    if target.is_numeric() && (source.is_numeric() || source.is_string()) {
        if target.is_integer() && source.is_integer() {
            return sql;
        }
        let spec = target.serialize_spec();
        let hint = conversion_source(source, target);
        return format!("tsql_convert('{spec}', {sql}, 0, 0{hint})");
    }
    sql
}

// Only the declared source type can identify an already packed variant.
// User text may itself be a perfectly valid storage envelope.
pub(crate) fn pack_variant(ctx: &mut BindContext<'_>, ty: &SqlType, sql: &str, explicit: bool) -> Result<String, SqlError> {
    pockettsql_types::variant::validate_source(ty, explicit)?;
    if matches!(ty, SqlType::SqlVariant | SqlType::Null) {
        return Ok(sql.to_owned());
    }
    let spec = ctx.push_param(SqlValue::String(ty.serialize_spec()));
    Ok(format!("tsql_variant_pack(?{spec}, {sql})"))
}

// Convert only the selected value. Wrapping the complete expression preserves
// CASE/COALESCE short-circuiting, including conversion failures in unused arms.
/// CAST takes only the types of the system.
pub fn unknown_cast_type(ty: &SqlType, conn: &rusqlite::Connection) -> Option<SqlError> {
    let SqlType::UserDefined(name) = ty else { return None };
    let name = pockettsql_types::without_size(name);
    let ty = &SqlType::UserDefined(Box::new(name.to_owned()));
    let known = pockettsql_catalog::resolve_sql_type_alias(conn, ty).is_ok();
    Some(SqlError::new(243, 16, if known { 2 } else { 1 }, format!("Type {name} is not a defined system type.")))
}

fn conditional_result(
    ctx: &mut BindContext<'_>,
    sql: String,
    types: &[SqlType],
    nullable: bool,
) -> BoundExpr {
    let ty = types.iter().fold(SqlType::Null, widen_branch_type);
    // The selected value must inhabit the common domain before a parent
    // consumes it. In particular, a decimal scale reduction can change
    // arithmetic even when both projections display the same value.
    let converted = ty.is_integer() && types.iter().any(SqlType::is_string);
    let sql = if (ty.is_datetime() || ty.is_decimal() || matches!(ty, SqlType::Real | SqlType::Float))
        && types.iter().any(|t| t != &ty && *t != SqlType::Null) {
        format!("tsql_convert('{}', {sql}, 0, 0)", ty.serialize_spec())
    } else if ty == SqlType::Text && types.iter().any(is_unicode) {
        format!("tsql_fit({sql}, {})", database_collation().code_page)
    } else if ty == SqlType::Xml && types.iter().any(SqlType::is_string) {
        format!("tsql_convert('XML', {sql}, 0, 0)")
    } else if converted {
        let idx = ctx.push_param(SqlValue::String(ty.serialize_spec()));
        let kind = if types.iter().any(is_unicode) { "text" } else { "varchar" };
        format!("tsql_convert(?{idx}, {sql}, 0, 0, '{kind}')")
    } else {
        sql
    };
    BoundExpr { sql, sql_type: ty, nullable: nullable || converted }
}

pub fn lower_expr(
    expr: &Expr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    lower_with_origin(expr, ctx, scope, &mut false)
}

// Only the outermost expression can be a direct projection. Nested
// identifiers (including unary +id) do not export column properties.
pub(crate) fn lower_projection(
    expr: &Expr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<(BoundExpr, bool), SqlError> {
    let mut identity = false;
    let value = lower_with_origin(expr, ctx, scope, &mut identity)?;
    Ok((value, identity))
}

fn lower_with_origin(
    expr: &Expr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
    identity: &mut bool,
) -> Result<BoundExpr, SqlError> {
    let lazy = u32::from(crate::binder::startup::is_lazy(expr));
    ctx.startup.lazy += lazy;
    let value = lower_value(expr, ctx, scope, identity);
    ctx.startup.lazy -= lazy;
    let mut value = value?;
    if value.sql_type.is_string() && computes_text(expr) {
        let name = projected_collation(expr, ctx).unwrap_or_else(|| database_collation().name);
        value.sql = format!("({} COLLATE {})", value.sql, pockettsql_types::collation::comparison_name(name, &value.sql_type));
    }
    Ok(value)
}

fn null_case_error() -> SqlError {
    SqlError::new(8133, 16, 1,
        "At least one of the result expressions in a CASE specification must be an expression other than the NULL constant.")
}

fn lower_value(
    expr: &Expr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
    identity: &mut bool,
) -> Result<BoundExpr, SqlError> {
    pockettsql_types::stack::check()?;
    if let Some(omitted) = ctx.grouping.as_ref().and_then(|group| group.replaced(expr)) {
        // Bind once against input scope to keep type, errors and placeholders.
        // SQLite's lazy CASE suppresses evaluation of the absent key.
        let group = ctx.grouping.take();
        let source = lower_expr(expr, ctx, scope);
        ctx.grouping = group;
        let source = source?;
        if !omitted {
            return Ok(source);
        }
        return Ok(BoundExpr {
            sql: format!("CASE WHEN 0 THEN {} END", source.sql),
            sql_type: source.sql_type,
            nullable: true,
        });
    }
    if ctx.output_object.is_some() && matches!(expr, Expr::Subquery(_) | Expr::Exists { .. }
        | Expr::InSubquery { .. } | Expr::QuantifiedCompare { .. }) {
        return Err(SqlError::new(1046, 15, 1, "Subqueries are not allowed in this context. Only scalar expressions are allowed."));
    }
    match expr {
        Expr::Null => Ok(BoundExpr {
            sql: "NULL".into(),
            sql_type: SqlType::Null,
            nullable: true,
        }),
        Expr::Bool(b) => {
            let idx = ctx.push_param(SqlValue::Bit(*b));
            Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: SqlType::Bit,
                nullable: false,
            })
        }
        Expr::Money(value) => {
            let idx = ctx.push_param(SqlValue::Decimal(*value));
            Ok(BoundExpr { sql: format!("?{idx}"), sql_type: SqlType::Money, nullable: false })
        }
        Expr::Int(s) | Expr::Float(s) => {
            let (sql_type, value) = SqlValue::numeric_literal(s)?;
            let idx = ctx.push_param(value);
            Ok(BoundExpr { sql: format!("?{idx}"), sql_type, nullable: false })
        }
        Expr::String { value, is_unicode } => {
            let ty = SqlType::inferred_text(value, *is_unicode);
            let idx = ctx.push_param(SqlValue::String(ty.held_text(value).into_owned()));
            Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: ty,
                nullable: false,
            })
        }
        Expr::Binary(b) => {
            let ty = SqlType::inferred_binary(b.len());
            let idx = ctx.push_param(SqlValue::Binary(b.clone()));
            Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: ty,
                nullable: false,
            })
        }
        Expr::Var(name) => {
            let (ty, val) = ctx.resolve_var(name)?;
            let idx = ctx.push_var_param(name, val);
            let slot = ctx.running.as_ref().and_then(|slots| slots.get(&name.name_key()));
            Ok(BoundExpr {
                sql: slot.map_or_else(|| format!("?{idx}"), |slot| format!("tsql_running({slot}, ?{idx})")),
                sql_type: ty,
                nullable: true,
            })
        }
        Expr::SysVar(name) => {
            ctx.has_volatile_sysvar = true;
            let (ty, val) = ctx.resolve_sys_var(name)?;
            let idx = ctx.push_param(val);
            Ok(BoundExpr {
                sql: format!("?{idx}"),
                sql_type: ty,
                nullable: name.trim_start_matches('@').eq_ignore_ascii_case("IDENTITY"),
            })
        }
        Expr::QuotedIdent(name) => {
            if !ctx.vars.quoted_identifier() {
                let idx = ctx.push_param(SqlValue::String(name.clone()));
                Ok(BoundExpr {
                    sql: format!("?{idx}"),
                    sql_type: SqlType::inferred_text(name, false),
                    nullable: false,
                })
            } else {
                lower_ident_expr(name, ctx, scope, identity)
            }
        }
        Expr::Ident(name) => lower_ident_expr(name, ctx, scope, identity),
        Expr::CompoundIdent(parts) => lower_compound_ident(parts, ctx, scope, identity),
        Expr::Unary { op: UnaryOp::Minus, expr } if matches!(expr.as_ref(),
            Expr::Int(n) if n.parse::<u32>() == Ok(i32::MIN.unsigned_abs())) => {
            let idx = ctx.push_param(SqlValue::Int(i32::MIN));
            Ok(BoundExpr { sql: format!("?{idx}"), sql_type: SqlType::Int, nullable: false })
        }
        Expr::Unary { op, expr } => lower_unary_expr(*op, expr, ctx, scope),
        Expr::BinaryOp { op, left, right } => lower_binary_expr(*op, left, right, ctx, scope),
        Expr::IsNull { expr, negated } => {
            let inner = lower_method_target(expr, ctx, scope)?;
            let kw = if *negated { "IS NOT NULL" } else { "IS NULL" };
            Ok(BoundExpr {
                sql: format!("(({}) {kw})", inner.sql),
                sql_type: SqlType::Bit,
                nullable: false,
            })
        }
        Expr::IsDistinctFrom { left, right, negated } => lower_is_distinct_from(left, right, *negated, ctx, scope),
        Expr::JsonObject { .. }
        | Expr::JsonArray { .. }
        | Expr::JsonObjectAgg { .. }
        | Expr::JsonArrayAgg { .. } => lower_json_expr(expr, ctx, scope),
        Expr::InList { expr, list, negated } => lower_in_list(expr, list, *negated, ctx, scope),
        Expr::InSubquery { expr, subquery, negated } => lower_in_subquery(expr, subquery, *negated, ctx, scope),
        Expr::Between { expr, low, high, negated } => lower_between(expr, low, high, *negated, ctx, scope),
        Expr::Like { expr, pattern, escape, negated } => lower_like(expr, pattern, escape.as_deref(), *negated, ctx, scope),
        Expr::QuantifiedCompare { left, op, quantifier, subquery } => {
            lower_quantified_compare(left, *op, *quantifier, subquery, ctx, scope)
        }
        Expr::Exists { subquery, negated } => lower_exists_expr(subquery, *negated, ctx, scope),
        Expr::Subquery(sq) => lower_subquery_expr(sq, ctx, scope),
        Expr::Case { operand, when_clauses, else_clause } => {
            lower_case_expr(operand.as_deref(), when_clauses, else_clause.as_deref(), ctx, scope)
        }
        // Explicit conversion is nullable in SQL Server result metadata.
        // Eliding an identity or widening conversion must retain this flag.
        Expr::Cast { expr: input, sql_type, is_try }
        | Expr::Convert { expr: input, sql_type, is_try, .. } => {
            let style = match expr {
                Expr::Convert { style, .. } => style.as_deref(),
                _ => None,
            };
            lower_cast_or_convert(input, sql_type, *is_try, style, ctx, scope)
        }
        Expr::FunctionCall {
            name,
            distinct,
            args,
            within_group,
            over,
            ignore_nulls,
        } => lower_function_call(
            name,
            *distinct,
            args,
            within_group.as_deref(),
            over.as_ref(),
            *ignore_nulls,
            ctx,
            scope,
        ),
        Expr::MethodCall {
            target,
            method,
            args,
            call,
        } => {
            let target_be = lower_method_target(target, ctx, scope)?;
            if !call && target_be.sql_type.is_clr() {
                return helpers::lower_property(target_be, method);
            }
            lower_method_call(target, target_be, method, args, ctx, scope)
        }
        Expr::StaticMethodCall {
            type_name,
            method,
            args,
        } => lower_static_method_call(type_name, method, args, ctx, scope),
        Expr::DollarAction => Ok(BoundExpr {
            sql: format!("?{}", ctx.merge_action_slot.ok_or_else(|| SqlError::invalid_column("$action"))?),
            sql_type: SqlType::NVarChar(Some(10)),
            nullable: false,
        }),
        Expr::Default => Ok(BoundExpr {
            sql: "NULL".into(),
            sql_type: SqlType::Null,
            nullable: true,
        }),
        // The engine puts the row of the cursor here before it binds a write.
        Expr::CurrentOf { .. } => Ok(BoundExpr { sql: "0".into(), sql_type: SqlType::Bit, nullable: false }),
        Expr::NextValueFor { name, over } => next_value(name, over.as_ref(), ctx, scope),
        Expr::Collate { expr, collation } => lower_collate_expr(expr, collation, ctx, scope),
        Expr::AtTimeZone { expr, tz } => lower_at_time_zone(expr, tz, ctx, scope),
    }
}

fn lower_compound_ident(
    parts: &[String],
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
    identity: &mut bool,
) -> Result<BoundExpr, SqlError> {
    let col_name = parts.last().map(|s| s.as_str()).unwrap_or("");
    if parts.len() == 2 && col_name == "__pockettsql_tgt_rowid" {
        let key = pockettsql_catalog::schema::storage_rowid(scope.iter()
            .filter(|c| c.qualifier.as_deref().is_some_and(|q| q.same_name(&parts[0])))
            .map(|c| c.physical_name.as_str()))?;
        return Ok(BoundExpr {
            sql: format!("{}.{key}", sqlite_ident(&parts[0])),
            sql_type: SqlType::BigInt,
            nullable: false,
        });
    }
    // In a 3-part identifier `a.b.c`, if `a` matches a table/alias in scope
    // (and is not a schema prefix for `b`), SQL Server resolves `a.b` as a
    // CLR column and reports 207 for `b` if it does not exist.
    if parts.len() == 3 {
        let first = parts[0].as_str();
        let second = parts[1].as_str();
        if let Ok(target) = resolve_scope_col(Some(first), second, scope, ctx)
            && target.sql_type.is_clr()
        {
            let column = BoundExpr { sql: target.sql_ref(), sql_type: target.sql_type, nullable: target.nullable };
            return helpers::lower_property(column, col_name);
        }
        let first_is_table_qual = scope.iter().any(|c| c.qualifier.as_deref().is_some_and(|q| q.same_name(first)));
        let first_is_schema = first.same_name("dbo")
            || ctx.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM __sys_schemas WHERE name = ?1 COLLATE NOCASE)",
                [first],
                |r| r.get::<_, bool>(0),
            ).unwrap_or(false);
        if first_is_table_qual && !first_is_schema {
            return Err(SqlError::invalid_column(second));
        }
        if !first_is_schema {
            return Err(SqlError::new(4104, 16, 1,
                format!("The multi-part identifier \"{}\" could not be bound.", parts.join("."))));
        }
    }
    let qual = if parts.len() >= 2 {
        Some(parts[parts.len() - 2].as_str())
    } else {
        None
    };
    if parts.len() >= 3
        && let Some(q) = qual
        && let Some((_, meta)) = ctx.table_aliases.iter().rev().find(|(tq, _)| tq.same_name(q))
        && !meta.schema_name.same_name(&parts[parts.len() - 3])
    {
        return Err(SqlError::new(4104, 16, 1,
            format!("The multi-part identifier \"{}\" could not be bound.", parts.join("."))));
    }
    // The error names every part.
    let found = resolve_scope_col(qual, col_name, scope, ctx).map_err(|e| match e.number {
        4104 if parts.len() > 2 => SqlError::new(4104, 16, 1,
            format!("The multi-part identifier \"{}\" could not be bound.", parts.join("."))),
        _ => e,
    });
    match found {
        Ok(col) => {
            ctx.check_output_column(col.qualifier.as_deref())?;
            ctx.check_nodes_column(&col)?;
            *identity = col.is_identity;
            Ok(BoundExpr { sql: col.sql_ref(), sql_type: col.sql_type, nullable: col.nullable })
        },
        Err(e) if parts.len() >= 2 && matches!(e.number, 207 | 4104)
            && let [prefix @ .., column, _] = parts
            && let Ok(target) = resolve_scope_col(prefix.last().map(String::as_str), column, scope, ctx)
            && target.sql_type.is_clr() => {
                let column = BoundExpr { sql: target.sql_ref(), sql_type: target.sql_type, nullable: target.nullable };
                helpers::lower_property(column, col_name)
            }
        Err(e) => Err(e),
    }
}

fn lower_unary_expr(
    op: UnaryOp,
    expr: &Expr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let inner = lower_expr(expr, ctx, scope)?;
    match op {
        UnaryOp::Plus => Ok(inner),
        UnaryOp::Minus if !(inner.sql_type.is_numeric() || inner.sql_type == SqlType::Null) || inner.sql_type == SqlType::Bit =>
            Err(match expr {
                Expr::String { .. } | Expr::Binary(_) => SqlError::new(403, 16, 1, format!(
                    "Invalid operator for data type. Operator equals minus, type equals {}.", inner.sql_type.sql_server_name())),
                _ => invalid_operand(&inner.sql_type, "minus"),
            }),
        UnaryOp::BitNot if !is_bitwise(&inner.sql_type) => Err(invalid_operand(&inner.sql_type, "'~'")),
        UnaryOp::Minus => {
            let nullable = inner.nullable || !matches!(expr, Expr::Int(_) | Expr::Float(_) | Expr::Money(_));
            if inner.sql_type.is_decimal() {
                Ok(BoundExpr {
                    sql: format!("tsql_dec_neg({})", inner.sql),
                    sql_type: inner.sql_type,
                    nullable,
                })
            } else {
                let ty = match inner.sql_type {
                    SqlType::TinyInt => SqlType::SmallInt,
                    ty => ty,
                };
                Ok(BoundExpr {
                    // The negative of a literal always fits. Only a product keeps the sign of a zero.
                    sql: if matches!(ty, SqlType::Float | SqlType::Real) { format!("(({}) * -1.0)", inner.sql) } else if matches!(expr, Expr::Int(_)) { format!("(-({}))", inner.sql) } else { checked_integer(format!("(-({}))", inner.sql), &ty) },
                    sql_type: ty,
                    nullable,
                })
            }
        }
        UnaryOp::Not => Ok(BoundExpr {
            sql: format!("(NOT ({}))", inner.sql),
            sql_type: SqlType::Bit,
            nullable: inner.nullable,
        }),
        UnaryOp::BitNot => Ok(BoundExpr {
            sql: match inner.sql_type {
                SqlType::TinyInt => format!("((~({})) & 255)", inner.sql),
                SqlType::Bit => format!("((~({})) & 1)", inner.sql),
                _ => format!("(~({}))", inner.sql),
            },
            sql_type: inner.sql_type,
            nullable: inner.nullable,
        }),
    }
}

fn lower_binary_expr(
    op: BinaryOp,
    left: &Expr,
    right: &Expr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let mut l = lower_expr(left, ctx, scope)?;
    let mut r = lower_expr(right, ctx, scope)?;
    check_operand_pair(op, &l.sql_type, &r.sql_type)?;
    let numeric = |ty: &SqlType| ty.is_numeric() || matches!(ty, SqlType::DateTime | SqlType::SmallDateTime);
    if matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod
        | BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor)
        && (numeric(&l.sql_type) || numeric(&r.sql_type))
    {
        let mut operands = [l, r];
        convert_binary_operands(&mut operands, false)?;
        [l, r] = operands;
    }
    // Numeric operators can produce NULL on arithmetic failure.
    // The metadata is independent of the current ARITHABORT mode.
    bitwise_operands(op, &mut l, &mut r);
    let nullable = l.nullable || r.nullable ||
        (l.sql_type.is_string() && r.sql_type.is_numeric()) || (l.sql_type.is_numeric() && r.sql_type.is_string()) ||
        (matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod)
            && l.sql_type.is_numeric() && r.sql_type.is_numeric());

    let given = [&l, &r].map(|side| (side.sql_type.clone(), side.nullable));

    // Normalize string literal compared against UniqueIdentifier
    if matches!(l.sql_type, SqlType::UniqueIdentifier) && r.sql_type.is_string() {
        if let Expr::String { value, .. } = right
            && let Ok(bytes) = parse_guid_str(value) {
                let idx = ctx.push_param(SqlValue::Guid(bytes));
                r.sql = format!("?{idx}");
                r.sql_type = SqlType::UniqueIdentifier;
            }
    } else if matches!(r.sql_type, SqlType::UniqueIdentifier) && l.sql_type.is_string()
        && let Expr::String { value, .. } = left
            && let Ok(bytes) = parse_guid_str(value) {
                let idx = ctx.push_param(SqlValue::Guid(bytes));
                l.sql = format!("?{idx}");
                l.sql_type = SqlType::UniqueIdentifier;
            }

    let is_dt_arith = |ty: &SqlType| {
        matches!(
            ty,
            SqlType::DateTime
                | SqlType::SmallDateTime
                | SqlType::DateTime2(_)
                | SqlType::Date
                | SqlType::DateTimeOffset(_)
                | SqlType::Time(_)
        )
    };

    // Numeric precedence wins over character strings, even for +.
    if matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod) {
        let mut convert = |text: &mut BoundExpr, ty: &SqlType| {
            let legacy = matches!(ty, SqlType::DateTime | SqlType::SmallDateTime);
            if text.sql_type.is_string() && (legacy || ty.is_numeric() && *ty != SqlType::Bit) {
                let idx = ctx.push_param(SqlValue::String(ty.serialize_spec()));
                text.sql = format!("tsql_convert(?{idx}, {}, 0, 0{})", text.sql, conversion_source(&text.sql_type, ty));
                text.sql_type = ty.clone();
            }
        };
        convert(&mut l, &r.sql_type);
        convert(&mut r, &l.sql_type);
        if l.sql_type.is_numeric() && r.sql_type.is_numeric() {
            let ty = widen_numeric(&l.sql_type, &r.sql_type);
            if matches!(ty, SqlType::Float | SqlType::Real) {
                let symbol = match op {
                    BinaryOp::Add => "+",
                    BinaryOp::Sub => "-",
                    BinaryOp::Mul => "*",
                    BinaryOp::Div => "/",
                    _ => return Err(SqlError::internal("Invalid approximate operation")),
                };
                let single = u8::from(ty == SqlType::Real);
                // An operand that the result type holds exactly cannot give NULL.
                let exact = |from: &SqlType| *from == ty || matches!(from, SqlType::Real | SqlType::TinyInt | SqlType::SmallInt)
                    || *from == SqlType::Int && ty == SqlType::Float;
                return Ok(BoundExpr {
                    sql: format!("tsql_approx({}, {}, '{symbol}', {single})", l.sql, r.sql),
                    nullable: given.iter().any(|(from, nullable)| *nullable || !exact(from)),
                    sql_type: ty,
                });
            }
        }
    }
    if matches!(op, BinaryOp::Add | BinaryOp::Sub) && (is_dt_arith(&l.sql_type) || is_dt_arith(&r.sql_type))
        && [&l, &r].iter().all(|side| is_dt_arith(&side.sql_type) || side.sql_type.is_numeric())
    {
        let ty = legacy_result(&l.sql_type, &r.sql_type);
        let sql = format!("tsql_legacy_sum({}, {}, {}, {})",
            branch_sql(l.sql, &l.sql_type, &ty), branch_sql(r.sql, &r.sql_type, &ty),
            u8::from(op == BinaryOp::Sub), u8::from(ty == SqlType::DateTime));
        return Ok(BoundExpr { sql, sql_type: ty, nullable: true });
    }
    // A bit takes the type of a decimal operand.
    let sides = [l.sql_type.clone(), r.sql_type.clone()];
    for (bit, other) in [(&mut l, &sides[1]), (&mut r, &sides[0])] {
        if bit.sql_type == SqlType::Bit && matches!(other, SqlType::Decimal { .. } | SqlType::Numeric { .. })
            && matches!(op, BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod)
        {
            bit.sql = branch_sql(std::mem::take(&mut bit.sql), &SqlType::Bit, other);
            bit.sql_type = other.clone();
        }
    }
    let arithmetic = |sql: String| {
        let sql_type = widen_numeric(&l.sql_type, &r.sql_type);
        let sql = if l.sql_type.is_integer() && r.sql_type.is_integer() {
            checked_integer(sql, &sql_type)
        } else {
            sql
        };
        Ok(BoundExpr { sql, sql_type, nullable })
    };
    match op {
        BinaryOp::Add => {
            if l.sql_type.is_string() || r.sql_type.is_string() {
                let sql = if !ctx.vars.concat_null_yields_null() {
                    format!(
                        "(COALESCE(CAST(({}) AS TEXT), '') || COALESCE(CAST(({}) AS TEXT), ''))",
                        l.sql, r.sql
                    )
                } else {
                    format!("(({}) || ({}))", l.sql, r.sql)
                };
                let sum = string_sum(sql, &l.sql_type, &r.sql_type, nullable);
                helpers::check_common_collation([left, right], &sum.sql_type, "add", ctx)?;
                Ok(sum)
            } else if let (SqlType::Binary(_) | SqlType::VarBinary(_), SqlType::Binary(_) | SqlType::VarBinary(_))
                = (&l.sql_type, &r.sql_type)
            {
                Ok(BoundExpr {
                    sql: format!("CAST((({}) || ({})) AS BLOB)", l.sql, r.sql),
                    sql_type: binary_sum(&l.sql_type, &r.sql_type),
                    nullable,
                })
            } else if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                decimal_arithmetic(op, left, right, &l, &r, ctx.parameterized_integers)
            } else {
                arithmetic(format!("(({}) + ({}))", l.sql, r.sql))
            }
        }
        BinaryOp::Concat => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::invalid_syntax("Incorrect syntax near '||'."));
            }
            Ok(BoundExpr {
                sql: format!(
                    "(CASE WHEN ({a}) IS NULL OR ({b}) IS NULL THEN NULL ELSE CAST(({a}) AS TEXT) || CAST(({b}) AS TEXT) END)",
                    a = l.sql,
                    b = r.sql
                ),
                sql_type: SqlType::NVarChar(None),
                nullable: l.nullable || r.nullable,
            })
        }
        BinaryOp::Sub => {
            if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                decimal_arithmetic(op, left, right, &l, &r, ctx.parameterized_integers)
            } else {
                arithmetic(format!("(({}) - ({}))", l.sql, r.sql))
            }
        }
        BinaryOp::Mul => {
            if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                decimal_arithmetic(op, left, right, &l, &r, ctx.parameterized_integers)
            } else {
                arithmetic(format!("(({}) * ({}))", l.sql, r.sql))
            }
        }
        BinaryOp::Div => {
            if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                decimal_arithmetic(op, left, right, &l, &r, ctx.parameterized_integers)
            } else if l.sql_type.is_integer() && r.sql_type.is_integer() {
                let wide = u8::from(widen_numeric(&l.sql_type, &r.sql_type) == SqlType::BigInt);
                arithmetic(format!("tsql_idiv({}, {}, {wide})", l.sql, r.sql))
            } else {
                let suppress = pockettsql_types::arithmetic_returns_null(ctx.vars.ansi_warnings(), ctx.vars.arithabort());
                let sql = if suppress {
                    format!(
                        "(CASE WHEN CAST(({r}) AS REAL) = 0.0 THEN NULL ELSE (({l}) / ({r})) END)",
                        l = l.sql,
                        r = r.sql
                    )
                } else {
                    format!("(({}) / ({}))", l.sql, r.sql)
                };
                Ok(BoundExpr {
                    sql,
                    sql_type: SqlType::Float,
                    nullable,
                })
            }
        }
        BinaryOp::Mod => {
            if l.sql_type.is_integer() && r.sql_type.is_integer() {
                let sql_type = widen_numeric(&l.sql_type, &r.sql_type);
                let wide = u8::from(sql_type == SqlType::BigInt);
                Ok(BoundExpr {
                    sql: format!("tsql_imod({}, {}, {wide})", l.sql, r.sql),
                    sql_type,
                    nullable,
                })
            } else if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                decimal_arithmetic(op, left, right, &l, &r, ctx.parameterized_integers)
            } else {
                Ok(BoundExpr {
                    sql: format!("(({}) % ({}))", l.sql, r.sql),
                    sql_type: widen_numeric(&l.sql_type, &r.sql_type),
                    nullable,
                })
            }
        }
        BinaryOp::BitAnd => Ok(BoundExpr {
            sql: format!("(({}) & ({}))", l.sql, r.sql),
            sql_type: widen_numeric(&l.sql_type, &r.sql_type),
            nullable,
        }),
        BinaryOp::BitOr => Ok(BoundExpr {
            sql: format!("(({}) | ({}))", l.sql, r.sql),
            sql_type: widen_numeric(&l.sql_type, &r.sql_type),
            nullable,
        }),
        BinaryOp::BitXor => Ok(BoundExpr {
            sql: format!("(((({a}) | ({b})) - (({a}) & ({b}))))", a = l.sql, b = r.sql),
            sql_type: widen_numeric(&l.sql_type, &r.sql_type),
            nullable,
        }),
        BinaryOp::Eq
        | BinaryOp::Neq
        | BinaryOp::Lt
        | BinaryOp::Le
        | BinaryOp::Gt
        | BinaryOp::Ge => {
            let sym = match op {
                BinaryOp::Eq => "=",
                BinaryOp::Neq => "<>",
                BinaryOp::Lt => "<",
                BinaryOp::Le => "<=",
                BinaryOp::Gt => ">",
                BinaryOp::Ge => ">=",
                _ => unreachable!(),
            };
            let use_ansi_null_off = !ctx.vars.ansi_nulls()
                && matches!(op, BinaryOp::Eq | BinaryOp::Neq)
                && (matches!(left, Expr::Null | Expr::Var(_))
                    || matches!(right, Expr::Null | Expr::Var(_)));
            let eff_sym = if use_ansi_null_off {
                if matches!(op, BinaryOp::Eq) { "IS" } else { "IS NOT" }
            } else {
                sym
            };
            let has_explicit_collate = matches!(left, Expr::Collate { .. })
                || matches!(right, Expr::Collate { .. });
            check_compared((left, &l.sql_type), (right, &r.sql_type), operator_name(&op))?;
            let columns = [date_column(&l), date_column(&r)];
            let mut operands = [l, r];
            compare_ciphertext(ctx, [left, right], &mut operands)?;
            normalize_typed_operands(ctx, &mut operands)?;
            let [l, r] = operands;
            let swapped = match sym { "<" => ">", "<=" => ">=", ">" => "<", ">=" => "<=", same => same };
            let sql = if matches!(op, BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge)
                && l.sql_type == SqlType::UniqueIdentifier && r.sql_type == SqlType::UniqueIdentifier
            {
                format!("({} {sym} {})", l.clone().into_order_sql(), r.clone().into_order_sql())
            } else if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
                if use_ansi_null_off {
                    let eq_expr = format!(
                        "((({}) IS NULL AND ({}) IS NULL) OR (tsql_dec_cmp({}, {}) = 0))",
                        l.sql, r.sql, l.sql, r.sql
                    );
                    if matches!(op, BinaryOp::Eq) {
                        eq_expr
                    } else {
                        format!("(NOT {eq_expr})")
                    }
                } else {
                    let full = format!("(tsql_dec_cmp({}, {}) {} 0)", l.sql, r.sql, sym);
                    match number_index_bound(&l, sym, &r) {
                        Some(bound) => format!("({bound} AND {full})"),
                        None => full,
                    }
                }
            } else if matches!(l.sql_type, SqlType::DateTimeOffset(_))
                || matches!(r.sql_type, SqlType::DateTimeOffset(_))
            {
                format!(
                    "(({}) {} ({}) COLLATE DateTimeOffset_UTC)",
                    l.sql, eff_sym, r.sql
                )
            } else if matches!(
                l.sql_type,
                SqlType::Binary(_) | SqlType::VarBinary(_)
            ) && matches!(
                r.sql_type,
                SqlType::Binary(_) | SqlType::VarBinary(_)
            ) {
                if use_ansi_null_off {
                    let eq_expr = format!(
                        "((({}) IS NULL AND ({}) IS NULL) OR (tsql_bin_cmp({}, {}) = 0))",
                        l.sql, r.sql, l.sql, r.sql
                    );
                    if matches!(op, BinaryOp::Eq) {
                        eq_expr
                    } else {
                        format!("(NOT {eq_expr})")
                    }
                } else {
                    format!("(tsql_bin_cmp({}, {}) {} 0)", l.sql, r.sql, sym)
                }
            } else if has_explicit_collate {
                let coll = helpers::comparison_collation([left, right], operator_name(&op), ctx)?;
                let coll = comparison_name(&coll, &l.sql_type, &r.sql_type);
                format!("((({}) COLLATE {coll}) {} ({}))", l.sql, eff_sym, r.sql)
            } else if l.sql_type.is_string() && r.sql_type.is_numeric() {
                let spec_idx = ctx.push_param(SqlValue::String(r.sql_type.serialize_spec()));
                let conv_l = format!("tsql_convert(?{spec_idx}, {}, 0, 0{})", l.sql, conversion_source(&l.sql_type, &r.sql_type));
                format!("(({conv_l}) {eff_sym} ({}))", r.sql)
            } else if r.sql_type.is_string() && l.sql_type.is_numeric() {
                let spec_idx = ctx.push_param(SqlValue::String(l.sql_type.serialize_spec()));
                let conv_r = format!("tsql_convert(?{spec_idx}, {}, 0, 0{})", r.sql, conversion_source(&r.sql_type, &l.sql_type));
                format!("(({}) {eff_sym} ({conv_r}))", l.sql)
            } else if l.sql_type.is_string() || r.sql_type.is_string() {
                let coll = helpers::comparison_collation([left, right], operator_name(&op), ctx)?;
                let coll = comparison_name(&coll, &l.sql_type, &r.sql_type);
                format!("((({}) COLLATE {coll}) {} ({}))", l.sql, eff_sym, r.sql)
            } else {
                format!("(({}) {} ({}))", l.sql, eff_sym, r.sql)
            };
            let by_day = if use_ansi_null_off { None } else {
                date_comparison(columns[0].as_deref(), sym, &r, &sql)
                    .or_else(|| date_comparison(columns[1].as_deref(), swapped, &l, &sql))
            };
            let sql = by_day.unwrap_or(sql);
            Ok(BoundExpr {
                sql,
                sql_type: SqlType::Bit,
                nullable,
            })
        }
        BinaryOp::And | BinaryOp::Or => {
            // The server knows constants before it reads a row, and calls functions last.
            let calls = |sql: &str| sql.contains("tsql_eval_scalar_udf(");
            let settled = crate::binder::is_settled;
            let word = if op == BinaryOp::And { "AND" } else { "OR" };
            // The other side is never computed, not even its constants. Its parameters stay.
            let decides = |side: &Expr| crate::binder::truth(side) == Some(op == BinaryOp::Or);
            if let Some(known) = if decides(left) { Some(&l.sql) } else { decides(right).then_some(&r.sql) } {
                let rest = if ctx.params.is_empty() { "0".into() } else { format!("?{} IS NULL", ctx.params.len()) };
                return Ok(BoundExpr { sql: format!("(({known}) {word} ({rest}))"), sql_type: SqlType::Bit, nullable });
            }
            let (first, last) = if !settled(left) && (settled(right) || calls(&l.sql) && !calls(&r.sql)) {
                (r.sql, l.sql)
            } else {
                (l.sql, r.sql)
            };
            Ok(BoundExpr { sql: format!("(({first}) {word} ({last}))"), sql_type: SqlType::Bit, nullable })
        }
    }
}

fn lower_is_distinct_from(
    left: &Expr,
    right: &Expr,
    negated: bool,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    if ctx.vars.server_level() < 160 {
        return Err(SqlError::invalid_syntax("Incorrect syntax near 'DISTINCT'."));
    }
    let mut operands = [lower_expr(left, ctx, scope)?, lower_expr(right, ctx, scope)?];
    check_compared((left, &operands[0].sql_type), (right, &operands[1].sql_type), "equal to")?;
    let alike = |a: &SqlType, b: &SqlType| std::mem::discriminant(a) == std::mem::discriminant(b)
        || *a == SqlType::Null || *b == SqlType::Null || a.is_string() && b.is_string()
        || a.is_integer() && b.is_integer() || a.is_decimal() && b.is_decimal() || is_binary_value(a) && is_binary_value(b);
    if !alike(&operands[0].sql_type, &operands[1].sql_type) {
        // Only the comparison knows how to convert one of the values.
        let equal = lower_expr(&equal(left, right), ctx, scope)?.sql;
        let [l, r] = operands;
        let same = format!("COALESCE(({equal}), ({}) IS NULL AND ({}) IS NULL)", l.sql, r.sql);
        return Ok(BoundExpr {
            sql: if negated { same } else { format!("(NOT {same})") }, sql_type: SqlType::Bit, nullable: false,
        });
    }
    normalize_typed_operands(ctx, &mut operands)?;
    let [l, r] = operands;
    let sql = if l.sql_type.is_decimal() || r.sql_type.is_decimal() {
        if negated {
            format!(
                "(CASE WHEN ({a}) IS NULL AND ({b}) IS NULL THEN 1 WHEN ({a}) IS NULL OR ({b}) IS NULL THEN 0 WHEN tsql_dec_cmp({a}, {b}) = 0 THEN 1 ELSE 0 END)",
                a = l.sql,
                b = r.sql
            )
        } else {
            format!(
                "(CASE WHEN ({a}) IS NULL AND ({b}) IS NULL THEN 0 WHEN ({a}) IS NULL OR ({b}) IS NULL THEN 1 WHEN tsql_dec_cmp({a}, {b}) <> 0 THEN 1 ELSE 0 END)",
                a = l.sql,
                b = r.sql
            )
        }
    } else if l.sql_type.is_string() || r.sql_type.is_string() {
        let coll = helpers::comparison_collation([left, right], "is not distinct from", ctx)?;
        let coll = comparison_name(&coll, &l.sql_type, &r.sql_type);
        let op = if negated { "IS" } else { "IS NOT" };
        format!("((({}) COLLATE {coll}) {op} (({}) COLLATE {coll}))", l.sql, r.sql)
    } else {
        let op = if negated { "IS" } else { "IS NOT" };
        let binary = is_binary_value(&l.sql_type) || is_binary_value(&r.sql_type);
        let key = if binary { "tsql_bin_key" } else { "" };
        format!("({key}({}) {op} {key}({}))", l.sql, r.sql)
    };
    Ok(BoundExpr {
        sql,
        sql_type: SqlType::Bit,
        nullable: false,
    })
}

fn lower_json_expr(
    expr: &Expr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    match expr {
        Expr::JsonObject {
            pairs,
            absent_on_null,
        } => {
            let mut fn_args = vec![u8::from(*absent_on_null).to_string()];
            for (key, value) in pairs {
                let key = lower_expr(key, ctx, scope)?;
                fn_args.push(json_cell(&key, false));
                fn_args.push(json_member(value, ctx, scope)?);
            }
            Ok(BoundExpr {
                sql: format!("tsql_json_members({})", fn_args.join(", ")),
                sql_type: json_type(ctx),
                nullable: true,
            })
        }
        Expr::JsonArray {
            items,
            absent_on_null,
        } => {
            let mut fn_args = vec![u8::from(*absent_on_null).to_string()];
            for item in items {
                fn_args.push(json_member(item, ctx, scope)?);
            }
            Ok(BoundExpr {
                sql: format!("tsql_json_items({})", fn_args.join(", ")),
                sql_type: json_type(ctx),
                nullable: true,
            })
        }
        Expr::JsonObjectAgg {
            key,
            value,
            absent_on_null,
        } => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::new(102, 15, 10, "Incorrect syntax near 'JSON_OBJECTAGG'."));
            }
            let bk = lower_expr(key, ctx, scope)?;
            let bv = lower_expr(value, ctx, scope)?;
            let abs = if *absent_on_null { 1 } else { 0 };
            Ok(BoundExpr {
                sql: format!(
                    "tsql_json_objectagg_finalize({abs}, GROUP_CONCAT(tsql_json_agg_pack_kv({}, {}), char(10)))",
                    bk.sql, bv.sql
                ),
                sql_type: SqlType::Json,
                nullable: true,
            })
        }
        Expr::JsonArrayAgg {
            value,
            order_by,
            absent_on_null,
        } => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    "'JSON_ARRAYAGG' is not a recognized built-in function name.",
                ));
            }
            let bv = lower_expr(value, ctx, scope)?;
            let ob_clause = if order_by.is_empty() {
                String::new()
            } else {
                let mut o_sqls = Vec::new();
                for o in order_by {
                    let bo = lower_expr(&o.expr, ctx, scope)?;
                    let dir = if o.asc { "ASC" } else { "DESC" };
                    o_sqls.push(format!("{} {dir}", bo.sql));
                }
                format!(" ORDER BY {}", o_sqls.join(", "))
            };
            let abs = if *absent_on_null { 1 } else { 0 };
            Ok(BoundExpr {
                sql: format!(
                    "tsql_json_arrayagg_finalize({abs}, GROUP_CONCAT(tsql_json_agg_pack_val({}), char(10){ob_clause}))",
                    bv.sql
                ),
                sql_type: SqlType::Json,
                nullable: true,
            })
        }
        _ => unreachable!(),
    }
}

fn lower_in_list(
    expr: &Expr,
    list: &[Expr],
    negated: bool,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let first = ctx.params.len();
    let lhs = lower_expr(expr, ctx, scope)?;
    let kw = if negated { "NOT IN" } else { "IN" };
    let mut keys = vec![lhs];
    for item in list {
        keys.push(lower_comparison_operand(item, &keys[0].sql_type, ctx, scope)?);
    }
    if needs_pairs(&keys) {
        ctx.drop_params(first);
        let any = list.iter().map(|item| equal(expr, item))
            .reduce(|left, right| Expr::BinaryOp { op: BinaryOp::Or, left: Box::new(left), right: Box::new(right) })
            .ok_or_else(|| SqlError::internal("An IN list has no values."))?;
        let any = if negated { Expr::Unary { op: UnaryOp::Not, expr: Box::new(any) } } else { any };
        return lower_expr(&any, ctx, scope);
    }
    let operands = std::iter::once(expr).chain(list.iter());
    check_all_compared(operands.clone(), &keys)?;
    compare_ciphertext(ctx, operands.clone(), &mut keys)?;
    comparison_keys(&mut keys, Some(helpers::comparison_collation(operands, "equal to", ctx)?), ctx)?;
    let items = keys[1..].iter().map(|v| v.sql.as_str()).collect::<Vec<_>>();
    Ok(BoundExpr {
        sql: format!("(({}) {kw} ({}))", keys[0].sql, items.join(", ")),
        sql_type: SqlType::Bit,
        nullable: keys.iter().any(|v| v.nullable),
    })
}

fn lower_in_subquery(
    expr: &Expr,
    subquery: &pockettsql_parser::SelectStmt,
    negated: bool,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    // The server treats `IN (SELECT 2)` as `IN (2)`, so it can go before a function.
    if let Some(value @ Expr::Int(_)) = crate::binder::one_value(subquery) {
        let list = Expr::InList { expr: Box::new(expr.clone()), list: vec![value.clone()], negated };
        return lower_expr(&list, ctx, scope);
    }
    let lhs = lower_expr(expr, ctx, scope)?;
    let sub = lower_correlated_subquery(subquery, ctx, scope)?;
    let kw = if negated { "NOT IN" } else { "IN" };
    let [column] = sub.columns.as_slice() else {
        return Err(SqlError::new(116, 16, 1, "Only one expression can be specified in the select list when the subquery is not introduced with EXISTS."));
    };
    let rhs = BoundExpr {
        sql: "__item".into(),
        sql_type: column.sql_type.clone(),
        nullable: column.nullable,
    };
    let mut keys = [lhs, rhs];
    comparison_keys(&mut keys, helpers::membership_collation(expr, &sub, "equal to", ctx)?, ctx)?;
    let [lhs, rhs] = keys;
    let query = if rhs.sql == "__item" {
        sub.sql
    } else {
        let name = crate::binder::private_cte_name("__in_values", &sub.sql);
        format!("WITH {name}(__item) AS ({}) SELECT {} FROM {name}", sub.sql, rhs.sql)
    };
    Ok(BoundExpr {
        sql: format!("(({}) {kw} ({query}))", lhs.sql),
        sql_type: SqlType::Bit,
        nullable: lhs.nullable || rhs.nullable,
    })
}

fn lower_between(
    expr: &Expr,
    low: &Expr,
    high: &Expr,
    negated: bool,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let first = ctx.params.len();
    let v = lower_expr(expr, ctx, scope)?;
    let lo = lower_comparison_operand(low, &v.sql_type, ctx, scope)?;
    let hi = lower_comparison_operand(high, &v.sql_type, ctx, scope)?;
    for (text, bound, operator) in [(low, &lo, "greater than or equal to"), (high, &hi, "less than or equal to")] {
        check_compared((expr, &v.sql_type), (text, &bound.sql_type), operator)?;
    }
    // Each bound converts and orders the value by its own type.
    let ansi = |ty: &SqlType| ty.is_string() && !is_unicode(ty);
    let kind = |ty: &SqlType| (std::mem::discriminant(ty), ty.is_integer());
    let differs = ![&lo, &hi].iter().any(|bound| bound.sql_type == SqlType::Null)
        && kind(&lo.sql_type) != kind(&hi.sql_type) && !(lo.sql_type.is_integer() && hi.sql_type.is_integer())
        && !(ansi(&lo.sql_type) && ansi(&hi.sql_type));
    if differs || ansi(&v.sql_type) && [&lo, &hi].iter().any(|bound| is_unicode(&bound.sql_type)) {
        ctx.drop_params(first);
        let compare = |op, bound: &Expr| Box::new(Expr::BinaryOp { op, left: Box::new(expr.clone()), right: Box::new(bound.clone()) });
        let both = Expr::BinaryOp { op: BinaryOp::And, left: compare(BinaryOp::Ge, low), right: compare(BinaryOp::Le, high) };
        let both = if negated { Expr::Unary { op: UnaryOp::Not, expr: Box::new(both) } } else { both };
        return lower_expr(&both, ctx, scope);
    }
    let [column, first, last] = [&v, &lo, &hi].map(date_column);
    let mut keys = [v, lo, hi];
    let operands = [expr, low, high];
    comparison_keys(&mut keys, Some(helpers::comparison_collation(operands, "greater than or equal to", ctx)?), ctx)?;
    let [v, lo, hi] = keys;
    let kw = if negated { "NOT BETWEEN" } else { "BETWEEN" };
    let nullable = v.nullable || lo.nullable || hi.nullable;
    let sides = [(lo.clone(), first, ">=", "<="), (hi.clone(), last, "<=", ">=")].map(|(side, own, op, swapped)| {
        let full = format!("(({}) {op} ({}))", v.clone().into_order_sql(), side.clone().into_order_sql());
        date_comparison(column.as_deref(), op, &side, &full).or_else(|| date_comparison(own.as_deref(), swapped, &v, &full)).ok_or(full)
    });
    let sql = match sides {
        [Err(_), Err(_)] => format!("(({}) {kw} ({}) AND ({}))", v.into_order_sql(), lo.into_order_sql(), hi.into_order_sql()),
        sides => format!("({}({}))", if negated { "NOT " } else { "" }, sides.map(|side| side.unwrap_or_else(|full| full)).join(" AND ")),
    };
    Ok(BoundExpr {
        sql,
        sql_type: SqlType::Bit,
        nullable,
    })
}

fn lower_like(
    expr: &Expr,
    pattern: &Expr,
    escape: Option<&Expr>,
    negated: bool,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let lhs = lower_expr(expr, ctx, scope)?.text_argument();
    let pat = lower_expr(pattern, ctx, scope)?.text_argument();
    for (position, side) in [&lhs, &pat].into_iter().enumerate() {
        if matches!(side.sql_type, SqlType::SqlVariant | SqlType::Xml) || side.sql_type.is_clr() {
            return Err(invalid_argument(&side.sql_type, position, "like"));
        }
    }
    if lhs.sql_type == SqlType::Image {
        return Err(invalid_argument(&pat.sql_type, 1, "like"));
    }
    let eq_val = if negated { "0" } else { "1" };
    let collation = helpers::comparison_collation([expr, pattern], "like", ctx)?;
    let esc_sql = if let Some(e) = escape {
        lower_expr(e, ctx, scope)?.sql
    } else {
        "NULL".into()
    };
    let function = if is_unicode(&lhs.sql_type) || is_unicode(&pat.sql_type) { "tsql_like_collated" } else { "tsql_like_ansi" };
    let call = format!("{function}({}, {}, {esc_sql}, '{collation}')", lhs.sql, pat.sql);
    Ok(BoundExpr {
        sql: format!("({call} = {eq_val})"),
        sql_type: SqlType::Bit,
        nullable: lhs.nullable || pat.nullable,
    })
}

fn lower_quantified_compare(
    left: &Expr,
    op: BinaryOp,
    quantifier: Quantifier,
    subquery: &pockettsql_parser::SelectStmt,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let lhs = lower_expr(left, ctx, scope)?;
    let sub = lower_correlated_subquery(subquery, ctx, scope)?;
    let sym = match op {
        BinaryOp::Eq => "=",
        BinaryOp::Neq => "<>",
        BinaryOp::Lt => "<",
        BinaryOp::Le => "<=",
        BinaryOp::Gt => ">",
        BinaryOp::Ge => ">=",
        _ => "=",
    };
    let [column] = sub.columns.as_slice() else {
        return Err(SqlError::new(116, 16, 1, "Only one expression can be specified in the select list when the subquery is not introduced with EXISTS."));
    };
    // The left expression still references outer columns inside the
    // reduction. Neither its qualifier nor a bare name can be captured.
    let name = crate::binder::private_cte_name("__quantified", &format!("{} {}", lhs.sql, sub.sql));
    let item = crate::binder::private_cte_name("__item", &lhs.sql);
    let rhs = BoundExpr {
        sql: format!("{name}.{item}"),
        sql_type: column.sql_type.clone(),
        nullable: column.nullable,
    };
    check_comparable(&lhs.sql_type, &rhs.sql_type, operator_name(&op))?;
    let mut keys = [lhs, rhs];
    comparison_keys(&mut keys, helpers::membership_collation(left, &sub, operator_name(&op), ctx)?, ctx)?;
    let [a, b] = keys;
    let (lhs, rhs) = (a.into_order_sql(), b.into_order_sql());
    // FALSE < UNKNOWN < TRUE. Reduce once, retaining empty-set identities
    // without repeating correlated subqueries or volatile expressions.
    let (aggregate, empty) = match quantifier {
        Quantifier::All => ("MIN", 2),
        Quantifier::Any => ("MAX", 0),
    };
    let sql = format!(
        "(WITH {name}({item}) AS ({}) SELECT CASE COALESCE({aggregate}(COALESCE(2 * (({lhs}) {sym} ({rhs})), 1)), {empty}) WHEN 0 THEN 0 WHEN 2 THEN 1 ELSE NULL END FROM {name})",
        sub.sql
    );
    Ok(BoundExpr {
        sql,
        sql_type: SqlType::Bit,
        nullable: true,
    })
}

fn lower_exists_expr(
    subquery: &pockettsql_parser::SelectStmt,
    negated: bool,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    // The star of EXISTS (SELECT * ...) reads no column. It needs no table either.
    let mut subquery = std::borrow::Cow::Borrowed(subquery);
    if let pockettsql_parser::SetExpr::Query(q) = &subquery.body
        && q.projection.contains(&pockettsql_parser::SelectItem::Wildcard)
    {
        let mut q = q.clone();
        for item in &mut q.projection {
            if *item == pockettsql_parser::SelectItem::Wildcard {
                *item = pockettsql_parser::SelectItem::Expr { expr: Expr::Int("1".into()), alias: None };
            }
        }
        subquery.to_mut().body = pockettsql_parser::SetExpr::Query(q);
    }
    // Nobody reads the select list of EXISTS.
    let quiet = std::mem::replace(&mut ctx.quiet_nulls, true);
    ctx.startup.unread = matches!(subquery.body, pockettsql_parser::SetExpr::Query(_));
    let sub = lower_correlated_subquery(&subquery, ctx, scope);
    ctx.quiet_nulls = quiet;
    let sub = sub?;
    let kw = if negated { "NOT EXISTS" } else { "EXISTS" };
    Ok(BoundExpr {
        sql: format!("({kw} ({}))", sub.sql),
        sql_type: SqlType::Bit,
        nullable: false,
    })
}

fn lower_subquery_expr(
    sq: &pockettsql_parser::SelectStmt,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    if let Some(fx) = &sq.for_xml {
        return crate::binder::lower_for_xml_scalar(sq, fx, ctx, scope);
    }
    if let Some(fj) = &sq.for_json {
        return crate::binder::lower_for_json_scalar(sq, fj, ctx, scope);
    }
    let sub = lower_correlated_subquery(sq, ctx, scope)?;
    let [column] = sub.columns.as_slice() else {
        return Err(SqlError::new(
            116, 16, 1,
            "Only one expression can be specified in the select list when the subquery is not introduced with EXISTS.",
        ));
    };
    ctx.last_subquery = sub.projection_semantics.first().copied().unwrap_or_default();
    // SQLite scalar subqueries silently discard every row after the first.
    // Inspect at most two rows of the completed relation in one pass.
    // COUNT(*) includes NULLs. The bare value is read only for a singleton.
    // A total without groups is one row, and so is a row without FROM.
    let sql = if matches!(&sq.body, pockettsql_parser::SetExpr::Query(q)
        if q.group_by_sets.is_none() && (q.from.is_empty() || crate::binder::is_one_total(q))) {
        format!("({})", sub.sql)
    } else {
        let source = crate::binder::private_cte_name("__scalar_input", &sub.sql);
        format!(
            "(WITH {source}(v) AS ({}) SELECT CASE COUNT(*) WHEN 0 THEN NULL WHEN 1 THEN v ELSE tsql_err_512() END FROM (SELECT v FROM {source} LIMIT 2))",
            sub.sql
        )
    };
    Ok(BoundExpr {
        sql,
        sql_type: column.sql_type.clone(),
        nullable: true,
    })
}

fn lower_case_expr(
    operand: Option<&Expr>,
    when_clauses: &[(Expr, Expr)],
    else_clause: Option<&Expr>,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    if when_clauses.iter().map(|(_, value)| value).chain(else_clause).all(|value| matches!(value, Expr::Null)) {
        return Err(null_case_error());
    }
    let mut parts = vec!["CASE".to_string()];
    let mut values = Branches::default();
    let mut branch_types = Vec::with_capacity(when_clauses.len() + 1);
    let mut branches = Vec::with_capacity(when_clauses.len() + 1);
    let mut conditions = Vec::with_capacity(when_clauses.len());
    let mut keys = Vec::with_capacity(when_clauses.len() + 1);
    if let Some(op) = operand {
        let first = ctx.params.len();
        keys.push(lower_expr(op, ctx, scope)?);
        for (w, _) in when_clauses {
            keys.push(lower_comparison_operand(w, &keys[0].sql_type, ctx, scope)?);
        }
        if needs_pairs(&keys) {
            ctx.drop_params(first);
            return lower_expr(&Expr::Case {
                operand: None,
                when_clauses: when_clauses.iter().map(|(when, then)| (equal(op, when), then.clone())).collect(),
                else_clause: else_clause.cloned().map(Box::new),
            }, ctx, scope);
        }
        let operands = std::iter::once(op).chain(when_clauses.iter().map(|(w, _)| w));
        check_all_compared(operands.clone(), &keys)?;
        comparison_keys(&mut keys, Some(helpers::comparison_collation(operands, "equal to", ctx)?), ctx)?;
        parts.push(keys[0].sql.clone());
    }
    for (idx, (w, t)) in when_clauses.iter().enumerate() {
        let when = if operand.is_some() {
            keys[idx + 1].sql.clone()
        } else {
            lower_expr(w, ctx, scope)?.sql
        };
        let bt = lower_expr(t, ctx, scope)?;
        values.add(if operand.is_none() { crate::binder::truth(w) } else { None }, &bt);
        branch_types.push(bt.sql_type);
        conditions.push(when);
        branches.push(bt.sql);
    }
    if let Some(el) = else_clause {
        let bel = lower_expr(el, ctx, scope)?;
        values.add(None, &bel);
        branch_types.push(bel.sql_type);
        branches.push(bel.sql);
    }
    let converted = convert_branches(&mut branches, &mut branch_types)?;
    for (when, value) in conditions.iter().zip(&branches) {
        parts.push(format!("WHEN {when} THEN {value}"));
    }
    if let Some(value) = branches.get(conditions.len()) {
        parts.push(format!("ELSE {value}"));
    }
    parts.push("END".into());
    let list = when_clauses.iter().map(|(_, value)| value).chain(else_clause);
    let fitted = fit_integer_literals(list.clone(), &mut branch_types);
    let mut result = conditional_result(ctx, parts.join(" "), &branch_types, converted || fitted);
    result.nullable = values.nullable(else_clause.is_some(), &result.sql_type, result.nullable);
    if let Some(ty) = values.known_type(&result.sql_type) {
        result.sql_type = ty;
    }
    helpers::check_common_collation(list, &result.sql_type, "CASE", ctx)?;
    Ok(result)
}

fn lower_cast_or_convert(
    input: &Expr,
    sql_type: &SqlType,
    is_try: bool,
    style: Option<&Expr>,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    // A conversion takes only system types. The state tells whether the
    // database has a type with this name.
    if let Some(error) = unknown_cast_type(sql_type, ctx.conn) {
        return Err(error);
    }
    let inner = lower_expr(input, ctx, scope)?;
    inner.sql_type.validate_explicit_conversion(sql_type)?;
    if *sql_type == SqlType::SqlVariant {
        return Ok(BoundExpr {
            sql: pack_variant(ctx, &inner.sql_type, &inner.sql, true)?,
            sql_type: SqlType::SqlVariant,
            nullable: true,
        });
    }
    if style.is_none() && inner.sql_type.widens_integer_to(sql_type) {
        return Ok(BoundExpr {
            sql: inner.sql,
            sql_type: sql_type.clone(),
            nullable: true,
        });
    }
    // The conversion depends on the base type, so keep the variant packed.
    let packed = inner.sql_type == SqlType::SqlVariant && !sql_type.is_string();
    let inner_sql = inner.sql;
    let page = helpers::code_page(input, ctx);
    let wide = inner.sql_type.is_string() && !inner.sql_type.is_ansi();
    let inner_sql = if sql_type.is_ansi() && wide { format!("tsql_fit({inner_sql}, {page})") } else { inner_sql };
    // A style has no meaning between two texts.
    let plain = inner.sql_type.is_string() && sql_type.is_string();
    let style_sql = match style {
        Some(Expr::Int(_)) if plain => "0".into(),
        Some(s) => {
            let bound = lower_expr(s, ctx, scope)?;
            if !matches!(bound.sql_type, SqlType::Null | SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt) {
                return Err(SqlError::new(8116, 16, 1, format!(
                    "Argument data type {} is invalid for argument 3 of convert function.",
                    bound.sql_type.sql_server_name()
                )));
            }
            if plain { format!("({} * 0)", bound.sql) } else { bound.sql }
        }
        None => "0".into(),
    };
    let spec_idx = ctx.push_param(SqlValue::String(sql_type.serialize_spec()));
    let try_flag = if is_try { 1 } else { 0 };
    let source = if sql_type.is_binary() && inner.sql_type.is_ansi() && page != 1252 {
        format!(", 'cp{page}'")
    } else if packed {
        format!(", '~{}'", inner.sql_type.serialize_spec())
    } else {
        let source = conversion_source(&inner.sql_type, sql_type);
        if style.is_some() && !plain { source.replacen('~', "=", 1) } else { source }
    };
    Ok(BoundExpr {
        sql: format!(
            "tsql_convert(?{spec_idx}, {inner_sql}, {style_sql}, {try_flag}{source})"
        ),
        sql_type: sql_type.clone(),
        nullable: true,
    })
}

fn lower_collate_expr(
    expr: &Expr,
    collation: &str,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let be = lower_expr(expr, ctx, scope)?;
    if !be.sql_type.is_string() && !matches!(be.sql_type, SqlType::Text | SqlType::NText | SqlType::UserDefined(_)) {
        return Err(SqlError::new(447, 16, 0, format!(
            "Expression type {} is invalid for COLLATE clause.",
            if matches!(expr, Expr::Null) { "NULL" } else { be.sql_type.sql_server_name() })));
    }
    let canon = pockettsql_types::canonical_collation_name(collation).ok_or_else(|| {
        SqlError::new(448, 16, 1, format!("Invalid collation '{collation}'."))
    })?;
    let page = pockettsql_types::CollationInfo::find(canon).unwrap_or_else(database_collation).code_page;
    let sql = if be.sql_type.is_ansi() && page != helpers::code_page(expr, ctx) {
        format!("tsql_fit({}, {page})", be.sql)
    } else {
        be.sql
    };
    Ok(BoundExpr {
        sql: format!("({sql} COLLATE {})", pockettsql_types::collation::comparison_name(canon, &be.sql_type)),
        sql_type: be.sql_type,
        nullable: be.nullable,
    })
}

fn lower_at_time_zone(
    expr: &Expr,
    tz: &Expr,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    const NAME: &str = "AT TIME ZONE";
    let inner = lower_expr(expr, ctx, scope)?;
    let tz_be = lower_expr(tz, ctx, scope)?;
    if !matches!(inner.sql_type, SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_)
        | SqlType::DateTimeOffset(_) | SqlType::Null)
    {
        return Err(invalid_argument(&inner.sql_type, 0, NAME));
    }
    if !tz_be.sql_type.is_string() && tz_be.sql_type != SqlType::Null {
        return Err(invalid_argument(&tz_be.sql_type, 1, NAME));
    }
    let is_dto = i32::from(matches!(inner.sql_type, SqlType::DateTimeOffset(_)));
    Ok(BoundExpr {
        sql: format!("tsql_at_time_zone({}, {}, {is_dto})", inner.sql, tz_be.sql),
        sql_type: inner.sql_type.with_offset(),
        nullable: true,
    })
}


/// A missing sequence fails before the first row.
static NEXT_SITE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);

/// All references to a sequence in one row have the same value, so each
/// reference tells the storage function where it stands.
pub(crate) fn next_value(
    name: &ObjectName, over: Option<&pockettsql_parser::WindowSpec>, ctx: &mut BindContext<'_>, scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    if ctx.vars.rowcount_limit() > 0 {
        return Err(pockettsql_parser::sequence_error(11739));
    }
    let sql_type = sequence_type(name, ctx)?;
    let schema = name.schema_name().unwrap_or(ctx.default_schema).to_string();
    let key = format!("{}.{}", schema.name_key(), name.table_name().name_key());
    if ctx.sequences.iter().any(|(used, other)| *used == key && other.as_ref() != over) {
        return Err(SqlError::new(11727, 16, 1,
            "NEXT VALUE FOR functions for a given sequence object must have exactly the same OVER clause definition."));
    }
    ctx.sequences.push((key, over.cloned()));
    let rank = match over {
        None => String::new(),
        Some(over) => {
            let rank = Expr::FunctionCall {
                name: ObjectName::from(vec!["ROW_NUMBER".into()]), distinct: false, args: Vec::new(),
                within_group: None, over: Some(over.clone()), ignore_nulls: false,
            };
            format!(", {}", lower_expr(&rank, ctx, scope)?.sql)
        }
    };
    let schema = ctx.push_param(SqlValue::String(schema));
    let object = ctx.push_param(SqlValue::String(name.table_name().to_string()));
    let site = ctx.push_param(SqlValue::BigInt(NEXT_SITE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    let row = ctx.push_param(SqlValue::BigInt(ctx.value_row));
    Ok(BoundExpr {
        sql: branch_sql(format!("tsql_next_seq(?{schema}, ?{object}, ?{site}, ?{row}{rank})"), &SqlType::BigInt, &sql_type),
        sql_type,
        nullable: false,
    })
}

impl BindContext<'_> {
    pub(crate) fn has_sequence(&self, schema: &str, name: &str) -> bool {
        self.conn.prepare_cached(
            "SELECT 1 FROM __sys_sequences q JOIN __sys_schemas s ON s.schema_id = q.schema_id
             WHERE q.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS AND s.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS")
            .and_then(|mut stmt| stmt.exists([name, schema])).unwrap_or(false)
    }

    /// The statement binds and runs once for every row.
    pub fn bind_single_row(&mut self) {
        self.value_row = NEXT_SITE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

fn sequence_type(name: &ObjectName, ctx: &BindContext<'_>) -> Result<SqlType, SqlError> {
    if name.db_name().is_some_and(|db| !db.is_empty()) {
        return Ok(SqlType::BigInt);
    }
    let schema = name.schema_name().unwrap_or(ctx.default_schema);
    use rusqlite::OptionalExtension;
    let internal = |error: rusqlite::Error| SqlError::internal(error.to_string());
    let found: Option<(u8, u8)> = ctx.conn.prepare_cached(
        "SELECT q.system_type_id, q.precision FROM __sys_sequences q JOIN __sys_schemas s ON s.schema_id = q.schema_id
         WHERE q.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
           AND s.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS")
        .and_then(|mut stmt| stmt.query_row([name.table_name(), schema], |row| Ok((row.get(0)?, row.get(1)?))).optional())
        .map_err(internal)?;
    match found {
        Some((48, _)) => Ok(SqlType::TinyInt),
        Some((52, _)) => Ok(SqlType::SmallInt),
        Some((56, _)) => Ok(SqlType::Int),
        Some((id @ (106 | 108), precision)) => Ok(SqlType::fixed_decimal(precision, 0, id == 108)),
        Some(_) => Ok(SqlType::BigInt),
        None => {
            let other: bool = ctx.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM (SELECT schema_id, name FROM __sys_tables UNION ALL SELECT schema_id, name FROM __sys_modules) o
                 JOIN __sys_schemas s ON s.schema_id = o.schema_id
                 WHERE o.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS AND s.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                [name.table_name(), schema], |row| row.get(0)).map_err(internal)?;
            Err(if other {
                SqlError::new(11726, 16, 1, format!("Object '{}' is not a sequence object.", name.display()))
            } else {
                SqlError::new(208, 16, 211, format!("Invalid object name '{}'.", name.display()))
            })
        }
    }
}
