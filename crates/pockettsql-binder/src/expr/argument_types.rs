//! The argument types that each built-in function refuses, measured on SQL
//! Server 2022. NULL stands for the literal, which has no type of its own.
use pockettsql_types::{SqlError, SqlType};

use super::invalid_argument;

fn is_shift(function: &str) -> bool {
    matches!(function, "LEFT_SHIFT" | "RIGHT_SHIFT" | "<<" | ">>")
}

/// The name of the function in the message.
fn shown(function: &str) -> String {
    match function {
        "TRIM" => "Trim".into(),
        "COMPRESS" => "Compress".into(),
        "DECOMPRESS" => "Decompress".into(),
        "<<" => "LeftShift".into(),
        ">>" => "RightShift".into(),
        name => name.to_ascii_lowercase(),
    }
}

pub(super) fn check(function: &str, position: usize, count: usize, ty: &SqlType) -> Result<(), SqlError> {
    let text = ty.is_string();
    let large = matches!(ty, SqlType::Text | SqlType::NText);
    let null = *ty == SqlType::Null;
    let bytes = matches!(ty, SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::Image | SqlType::RowVersion);
    let integer = ty.is_integer() && *ty != SqlType::Bit;
    let later_date = matches!(ty, SqlType::Date | SqlType::Time(_) | SqlType::DateTime2(_) | SqlType::DateTimeOffset(_));
    let taken = match (function, position) {
        ("QUOTENAME", 0) if *ty == SqlType::SqlVariant => return Err(SqlError::implicit_variant("nvarchar")),
        ("TRIM", _) => text || bytes || null,
        ("ISNUMERIC" | "ISDATE", 0) => !later_date && !large && !matches!(ty, SqlType::SqlVariant | SqlType::Xml),
        ("ISJSON" | "JSON_VALUE" | "JSON_QUERY" | "JSON_MODIFY" | "JSON_PATH_EXISTS", 0) => text && !large || null || *ty == SqlType::Json,
        ("JSON_VALUE" | "JSON_MODIFY" | "STRING_ESCAPE", 1) | ("HASHBYTES", 0) => text,
        ("JSON_MODIFY", 2) => text && !large || null || ty.is_integer()
            || matches!(ty, SqlType::Bit | SqlType::Decimal { .. } | SqlType::Numeric { .. } | SqlType::Float | SqlType::Real | SqlType::Json),
        ("STRING_ESCAPE", 0) => text && !large || null,
        ("JSON_QUERY" | "JSON_PATH_EXISTS", 1) | ("TRANSLATE", 1 | 2) => text || null,
        ("SESSION_CONTEXT", 0) => matches!(ty, SqlType::NVarChar(_) | SqlType::NChar(_)),
        ("APPLOCK_MODE" | "APPLOCK_TEST", _) => !null,
        ("COMPRESS", 0) => text || bytes || null,
        ("DECOMPRESS", 0) => bytes || null,
        ("PATINDEX", 1) => text,
        ("HASHBYTES", 1) => text || bytes,
        ("STRING_AGG", 0) => !bytes && !null && *ty != SqlType::UniqueIdentifier,
        ("EOMONTH", 0) => text || null || ty.is_datetime() && !matches!(ty, SqlType::Time(_)),
        ("BIT_COUNT" | "GET_BIT" | "SET_BIT", 0) => integer || bytes,
        ("GET_BIT" | "SET_BIT", _) => integer,
        (name, 0) if is_shift(name) => integer || bytes,
        (name, _) if is_shift(name) => integer,
        ("SUBSTRING" | "STUFF", 1 | 2) | ("CHARINDEX", 2) =>
            null || ty.is_numeric() && !matches!(ty, SqlType::Bit | SqlType::Float | SqlType::Real | SqlType::Money | SqlType::SmallMoney),
        ("CHARINDEX", 0) => text || large || bytes || null,
        ("ROUND", 1) => null || ty.is_numeric() && *ty != SqlType::Bit,
        ("PARSENAME", 0) => !matches!(ty, SqlType::SqlVariant | SqlType::Xml),
        ("FORMATMESSAGE", 0) => text || integer || null,
        _ => true,
    };
    if taken {
        return Ok(());
    }
    // TRIM names the characters first, and the text after FROM second.
    let position = if function == "TRIM" && count == 2 { 1 - position } else { position };
    Err(invalid_argument(ty, position, &shown(function)))
}

/// The bits that a shift or a bit function works on. A binary value has its own length.
pub(super) fn bit_width(ty: &SqlType) -> u32 {
    match ty {
        SqlType::TinyInt => 8,
        SqlType::SmallInt => 16,
        SqlType::Int => 32,
        _ => 64,
    }
}
