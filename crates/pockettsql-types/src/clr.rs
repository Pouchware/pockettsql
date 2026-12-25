//! What `hierarchyid`, `geometry` and `geography` have in common: their
//! values are stored and sent as bytes, and texts become values.

use crate::error::SqlError;
use crate::hierarchy::{self, clr_error_with};
use crate::spatial::{self, Spatial};
use crate::types::SqlType;
use crate::value::SqlValue;

/// The value of a text.
pub fn parse(ty: &SqlType, text: &str) -> Result<SqlValue, SqlError> {
    match spatial::is_geography(ty) {
        Some(geography) => Ok(Spatial::parse(geography, text)?.map_or(SqlValue::Null, |value| SqlValue::Binary(value.to_bytes()))),
        None => hierarchy::parse(text).map(SqlValue::Binary),
    }
}

/// The value of bytes from outside.
pub fn from_bytes(ty: &SqlType, bytes: &[u8]) -> Result<SqlValue, SqlError> {
    match spatial::is_geography(ty) {
        Some(geography) => Ok(Spatial::from_bytes(geography, bytes)?.map_or(SqlValue::Null, |_| SqlValue::Binary(bytes.to_vec()))),
        None => hierarchy::from_bytes(bytes).map(SqlValue::Binary),
    }
}

/// `ToString` of a stored value.
pub fn to_text(ty: &SqlType, bytes: &[u8]) -> Result<String, SqlError> {
    match spatial::is_geography(ty) {
        Some(geography) => Ok(Spatial::from_bytes(geography, bytes)?.map(|value| value.to_text(true)).unwrap_or_default()),
        None => hierarchy::to_text(bytes),
    }
}

/// Conversion from or to a CLR type.
pub fn convert(value: &SqlValue, source: &SqlType, target: &SqlType) -> Result<SqlValue, SqlError> {
    let value = match value {
        SqlValue::Binary(_) if source.is_clr() => value.clone(),
        SqlValue::Binary(bytes) => from_bytes(target, bytes)?,
        other => parse(if target.is_clr() { target } else { source }, &other.to_display_string())?,
    };
    let SqlValue::Binary(bytes) = value else { return Ok(value) };
    let name = source.sql_server_name();
    match target {
        SqlType::VarBinary(Some(n)) | SqlType::Binary(n) if bytes.len() > usize::from(*n) => Err(SqlError::new(9801, 16, 1,
            format!("Error converting sys.{name} to binary. The result would be truncated."))),
        SqlType::Binary(n) if bytes.len() < usize::from(*n) => Err(SqlError::new(6207, 16, 1, format!(
            "Error converting sys.{name} to fixed length binary type. The result would be padded and cannot be converted back."))),
        ty if ty.is_string() => {
            let mut text = to_text(source, &bytes)?;
            if let SqlType::Char(n) | SqlType::NChar(n) | SqlType::VarChar(Some(n)) | SqlType::NVarChar(Some(n)) = target {
                let (used, width) = (text.encode_utf16().count(), usize::from(*n));
                if used > width {
                    let mut error = clr_error_with(name, TRUNCATION, &format!(
                        "Trying to convert return value or output parameter of size {} bytes to a T-SQL type with a smaller size limit of {} bytes.",
                        used * 2, width * 2),
                        "   at System.Data.SqlServer.Internal.CXVariantBase.StringToWSTR(String pstrValue, Int64 cbMaxLength, Int32 iOffset, EPadding ePad)\r\n");
                    if *source != SqlType::HierarchyId {
                        error.state = 1;
                    }
                    return Err(error);
                }
                if matches!(target, SqlType::Char(_) | SqlType::NChar(_)) {
                    text.push_str(&" ".repeat(width - used));
                }
            }
            Ok(SqlValue::String(text))
        }
        _ => Ok(SqlValue::Binary(bytes)),
    }
}

const TRUNCATION: &str = "System.Data.SqlServer.TruncationException";

/// `TRY_CAST` does not hide a text that is too long for its type.
pub fn is_truncation(error: &SqlError) -> bool {
    error.number == 6522 && error.message.contains(TRUNCATION)
}
