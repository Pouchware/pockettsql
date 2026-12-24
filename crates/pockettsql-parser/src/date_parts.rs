//! The date parts of DATEPART, DATEADD and the functions like them.
use crate::ast::{Expr, FunctionArg};
use pockettsql_types::SqlError;

pub fn canonical_datepart(part: &str) -> Option<&'static str> {
    Some(match part.trim().to_ascii_lowercase().as_str() {
        "year" | "yy" | "yyyy" => "year",
        "quarter" | "qq" | "q" => "quarter",
        "month" | "mm" | "m" => "month",
        "dayofyear" | "dy" | "y" => "dayofyear",
        "day" | "dd" | "d" => "day",
        "week" | "wk" | "ww" => "week",
        "weekday" | "dw" | "w" => "weekday",
        "iso_week" | "isowk" | "isoww" => "iso_week",
        "tzoffset" | "tz" => "tzoffset",
        "hour" | "hh" => "hour",
        "minute" | "mi" | "n" => "minute",
        "second" | "ss" | "s" => "second",
        "millisecond" | "ms" => "millisecond",
        "microsecond" | "mcs" => "microsecond",
        "nanosecond" | "ns" => "nanosecond",
        _ => return None,
    })
}

/// The name of a date part, which must be written as a word. `function` is the
/// name that the server shows.
pub fn date_part(function: &str, arg: &FunctionArg, quoted_identifier: bool) -> Result<String, SqlError> {
    let part = match arg {
        FunctionArg::Expr(Expr::Ident(part)) => part.clone(),
        FunctionArg::Expr(Expr::QuotedIdent(part)) if quoted_identifier => part.clone(),
        FunctionArg::Expr(Expr::CompoundIdent(parts)) => parts.join("."),
        _ => return Err(SqlError::new(1023, 15, 1, format!("Invalid parameter 1 specified for {function}."))),
    };
    if canonical_datepart(&part).is_none() {
        return Err(SqlError::new(155, 15, 1, format!("'{part}' is not a recognized {function} option.")));
    }
    Ok(part)
}

/// Check the first argument of a call that has the right number of them.
pub(crate) fn check_call(name: &str, args: &[FunctionArg]) -> Result<(), SqlError> {
    let function = match (name.to_ascii_uppercase().as_str(), args.len()) {
        ("DATEPART" | "DATENAME" | "DATETRUNC", 2) | ("DATEADD" | "DATEDIFF" | "DATEDIFF_BIG", 3) => name.to_ascii_lowercase(),
        ("DATE_BUCKET", 3 | 4) => "Date_Bucket".to_owned(),
        _ => return Ok(()),
    };
    date_part(&function, &args[0], true).map(drop)
}
