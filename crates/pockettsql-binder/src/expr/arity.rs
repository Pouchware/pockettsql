//! The number of arguments that each built-in function takes. SQL Server
//! checks it before anything else.
use pockettsql_types::collation::Name;
use pockettsql_parser::{Expr, FunctionArg};
use pockettsql_types::{SqlError, SqlType, SqlValue};

use super::{BoundExpr, ScopeColumn, invalid_argument, lower_expr};
use crate::binder::BindContext;

fn range(name: &str) -> Option<(usize, usize)> {
    Some(match name {
        "PI" | "GETDATE" | "GETUTCDATE" | "SYSDATETIME" | "SYSUTCDATETIME" | "SYSDATETIMEOFFSET" | "NEWID" => (0, 0),
        "LEN" | "UPPER" | "LOWER" | "REVERSE" | "SPACE" | "ASCII" | "CHAR" | "NCHAR" | "UNICODE" | "SOUNDEX" | "ABS"
        | "SQRT" | "SQUARE" | "CEILING" | "FLOOR" | "SIGN" | "EXP" | "LOG10" | "SIN" | "COS" | "TAN" | "COT" | "ASIN"
        | "ACOS" | "ATAN" | "DEGREES" | "RADIANS" | "YEAR" | "MONTH" | "DAY" | "ISDATE" | "ISNUMERIC" | "DATALENGTH"
        | "SUM" | "AVG" | "MIN" | "MAX" | "COUNT" | "COUNT_BIG" | "STDEV" | "STDEVP" | "VAR" | "VARP" => (1, 1),
        "LEFT" | "RIGHT" | "REPLICATE" | "DIFFERENCE" | "POWER" | "ATN2" | "DATEPART" | "DATENAME" | "DATETRUNC"
        | "COL_NAME" | "PARSENAME" | "JSON_VALUE" | "HASHBYTES" | "ISNULL" | "PATINDEX" | "STRING_AGG" => (2, 2),
        "REPLACE" | "TRANSLATE" | "DATEADD" | "DATEDIFF" | "DATEDIFF_BIG" | "DATEFROMPARTS" | "JSON_MODIFY" => (3, 3),
        "STUFF" => (4, 4),
        "SMALLDATETIMEFROMPARTS" => (5, 5),
        "DATETIMEFROMPARTS" => (7, 7),
        "RAND" | "DB_NAME" | "SCHEMA_NAME" => (0, 1),
        "LTRIM" | "RTRIM" | "QUOTENAME" | "LOG" | "EOMONTH" | "OBJECT_ID" | "OBJECT_NAME" | "JSON_QUERY" | "ISJSON" => (1, 2),
        "TRIM" | "STR" => (1, 3),
        "CHARINDEX" | "FORMAT" | "ROUND" => (2, 3),
        "SUBSTRING" => (3, 3),
        _ => return None,
    })
}

fn is_aggregate(name: &str) -> bool {
    matches!(name, "SUM" | "AVG" | "MIN" | "MAX" | "COUNT" | "COUNT_BIG" | "STDEV" | "STDEVP" | "VAR" | "VARP" | "STRING_AGG")
}

pub(super) fn check(name: &str, count: usize, compat: i32) -> Result<(), SqlError> {
    let near = |text| Err(SqlError::invalid_syntax(format!("Incorrect syntax near '{text}'.")));
    match (name, count) {
        ("NULLIF", 0 | 1) | ("IIF", 0..=2) => return near(")"),
        ("NULLIF", 3..) | ("IIF", 4..) => return near(","),
        ("CHOOSE", 0 | 1) | ("CHECKSUM" | "BINARY_CHECKSUM", 0) => {
            let least = if name == "CHOOSE" { 2 } else { 1 };
            return Err(SqlError::new(1076, 15, 1, format!(
                "Function '{}' requires at least {least} argument(s).", name.name_key())));
        }
        _ => {}
    }
    let Some((min, max)) = range(name) else { return Ok(()) };
    // SUBSTRING reads to the end of the text since level 170.
    let min = if name == "SUBSTRING" && compat >= 170 { 2 } else { min };
    if (min..=max).contains(&count) {
        return Ok(());
    }
    let shown = match name {
        "TRIM" => "Trim".to_owned(),
        _ if is_aggregate(name) => name.to_owned(),
        _ => name.name_key(),
    };
    let state = if compat >= 170 && matches!(name, "JSON_VALUE" | "JSON_QUERY") { 2 } else { 1 };
    Err(if min == max {
        SqlError::new(174, 15, state, format!("The {shown} function requires {min} argument(s)."))
    } else {
        SqlError::new(189, 15, state, format!("The {shown} function requires {min} to {max} arguments."))
    })
}

/// The name of a date part, which must be written as a word.
pub(super) fn date_part<'a>(function: &str, arg: &'a FunctionArg, quoted_identifier: bool) -> Result<&'a str, SqlError> {
    let part = match arg {
        FunctionArg::Expr(Expr::Ident(part)) => part,
        FunctionArg::Expr(Expr::QuotedIdent(part)) if quoted_identifier => part,
        _ => return Err(SqlError::new(1023, 15, 1, format!("Invalid parameter 1 specified for {function}."))),
    };
    if super::functions::canonical_datepart(part).is_none() {
        return Err(SqlError::new(155, 15, 1, format!("'{part}' is not a recognized {function} option.")));
    }
    Ok(part)
}

/// The bound argument, whose type is NULL for the literal.
fn argument(arg: &FunctionArg, ctx: &mut BindContext<'_>, scope: &[ScopeColumn]) -> Result<BoundExpr, SqlError> {
    let FunctionArg::Expr(expr) = arg else {
        return Err(SqlError::invalid_syntax("Incorrect syntax near '*'."));
    };
    let mut value = lower_expr(expr, ctx, scope)?;
    if matches!(expr, Expr::Null) {
        value.sql_type = SqlType::Null;
    }
    Ok(value)
}

pub(super) fn lower_date_bucket(args: &[FunctionArg], ctx: &mut BindContext<'_>, scope: &[ScopeColumn]) -> Result<BoundExpr, SqlError> {
    const NAME: &str = "Date_Bucket";
    if !(3..=4).contains(&args.len()) {
        return Err(SqlError::new(189, 15, 1, "The Date_Bucket function requires 3 to 4 arguments."));
    }
    let written = date_part(NAME, &args[0], ctx.vars.quoted_identifier())?;
    let part = super::functions::canonical_datepart(written).unwrap_or_default();
    let width = argument(&args[1], ctx, scope)?;
    if !width.sql_type.is_numeric() {
        return Err(invalid_argument(&width.sql_type, 1, NAME));
    }
    let date = argument(&args[2], ctx, scope)?;
    let ty = date.sql_type.clone();
    if !ty.is_datetime() {
        return Err(invalid_argument(&ty, 2, NAME));
    }
    let mut result = ty.clone();
    let supported = match part {
        "year" | "quarter" | "month" | "week" | "day" => !matches!(ty, SqlType::Time(_)),
        "hour" | "minute" | "second" | "millisecond" => ty != SqlType::Date,
        _ => false,
    };
    if !supported {
        let message = format!("The datepart {part} is not supported by date function {NAME} for data type {}.", ty.sql_server_name());
        // A part that the type itself does not have is refused earlier.
        let date_only = matches!(part, "dayofyear" | "weekday" | "iso_week");
        if matches!((&ty, date_only), (SqlType::Date, false) | (SqlType::Time(_), true)) || matches!(ty, SqlType::Time(_)) && !matches!(part, "microsecond" | "nanosecond") {
            return Err(SqlError::new(9810, 16, 1, message));
        }
        let sql = format!("tsql_datepart_error(9810, 1, '{message}', {}, {})", width.sql, date.sql);
        return Ok(BoundExpr { sql, sql_type: ty, nullable: true });
    }
    let origin = match args.get(3) {
        None => "NULL".to_owned(),
        Some(arg) => {
            let origin = argument(arg, ctx, scope)?;
            if origin.sql_type != SqlType::Null && std::mem::discriminant(&origin.sql_type) != std::mem::discriminant(&ty) {
                return Err(invalid_argument(&origin.sql_type, 3, NAME));
            }
            // The result is as precise as the finer of the two.
            if let (SqlType::Time(a), SqlType::Time(b)) | (SqlType::DateTime2(a), SqlType::DateTime2(b))
                | (SqlType::DateTimeOffset(a), SqlType::DateTimeOffset(b)) = (&mut result, &origin.sql_type)
            {
                *a = (*a).max(*b);
            }
            origin.sql
        }
    };
    let width = if width.sql_type.is_integer() { width.sql } else { format!("tsql_convert('BIGINT', {}, 0, 0)", width.sql) };
    Ok(BoundExpr {
        sql: format!("tsql_date_bucket('{part}', {width}, {}, {origin}, '{}')", date.sql, result.serialize_spec()),
        sql_type: result,
        nullable: true,
    })
}

/// The optional culture of FORMAT and PARSE, as one more SQL argument.
fn lower_culture(
    function: &str, position: usize, culture: Option<&FunctionArg>, ctx: &mut BindContext<'_>, scope: &[ScopeColumn],
) -> Result<String, SqlError> {
    let Some(culture) = culture else { return Ok(String::new()) };
    let culture = argument(culture, ctx, scope)?;
    if !culture.sql_type.is_string() && culture.sql_type != SqlType::Null {
        return Err(invalid_argument(&culture.sql_type, position, function));
    }
    Ok(format!(", {}", culture.sql))
}

/// FORMAT takes numbers and dates only.
pub(super) fn lower_format(args: &[FunctionArg], ctx: &mut BindContext<'_>, scope: &[ScopeColumn]) -> Result<BoundExpr, SqlError> {
    let [value, format, culture @ ..] = args else {
        return Err(SqlError::internal("FORMAT needs a value and a format."));
    };
    let value = argument(value, ctx, scope)?;
    let ty = value.sql_type;
    if !(ty.is_numeric() && ty != SqlType::Bit || ty.is_datetime()) {
        return Err(invalid_argument(&ty, 0, "format"));
    }
    let format = argument(format, ctx, scope)?;
    if !format.sql_type.is_string() {
        return Err(invalid_argument(&format.sql_type, 1, "format"));
    }
    let culture = lower_culture("format", 2, culture.first(), ctx, scope)?;
    Ok(BoundExpr {
        sql: format!("tsql_format({}, {}, '{}'{culture})", value.sql, format.sql, ty.serialize_spec()),
        sql_type: SqlType::NVarChar(Some(4000)),
        nullable: true,
    })
}

/// PARSE and TRY_PARSE. The parser gives the target type as text.
pub(super) fn lower_parse(
    function: &str, value: &Expr, spec: &str, culture: Option<&FunctionArg>, ctx: &mut BindContext<'_>, scope: &[ScopeColumn],
) -> Result<BoundExpr, SqlError> {
    let ty = SqlType::deserialize_spec(spec).ok_or_else(|| SqlError::internal("Invalid PARSE type."))?;
    if !(ty.is_numeric() && ty != SqlType::Bit || ty.is_datetime()) {
        return Err(SqlError::new(10761, 15, 2, format!("Invalid data type {} in function {function}.", ty.sql_server_name())));
    }
    let text = argument(&FunctionArg::Expr(value.clone()), ctx, scope)?;
    if !text.sql_type.is_string() {
        return Err(invalid_argument(&text.sql_type, 0, "parse"));
    }
    let culture = lower_culture("parse", 1, culture, ctx, scope)?;
    let idx = ctx.push_param(SqlValue::String(ty.serialize_spec()));
    Ok(BoundExpr {
        sql: format!("tsql_parse({}, ?{idx}, {}{culture})", text.sql, u8::from(function == "TRY_PARSE")),
        sql_type: ty,
        nullable: true,
    })
}
