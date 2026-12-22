//! Ordering of sql_variant keys. Compare families before promoting within
//! a family. The storage envelope is never the key for a valid variant.
use crate::{SqlDecimal, SqlType, SqlValue, guid_order_key};
use chrono::{Duration, NaiveDateTime, NaiveTime};
use std::cmp::Ordering;

// Family rank is the declaration order. Keep TIME apart from calendar
// values and approximate numbers apart from exact ones.
#[derive(Eq, PartialEq, Ord, PartialOrd)]
enum Key {
    Invalid(String),
    Guid([u8; 16]),
    Binary(Vec<u8>),
    Character(String),
    Exact(SqlDecimal),
    Approximate(u64),
    Time(NaiveTime),
    Timestamp(NaiveDateTime),
}

fn approximate(value: f64) -> Key {
    // Normalize signed zero and map IEEE sign/magnitude to unsigned order.
    let bits = if value == 0.0 { 0 } else { value.to_bits() };
    let sign = 1_u64 << 63;
    Key::Approximate(if bits & sign == 0 { bits ^ sign } else { !bits })
}

fn key(encoded: &str) -> Option<Key> {
    let (ty, value) = SqlValue::decode_variant_json(encoded)?;
    Some(match value {
        SqlValue::Guid(g) => Key::Guid(guid_order_key(g)),
        SqlValue::Binary(mut bytes) => {
            while bytes.last() == Some(&0) {
                bytes.pop();
            }
            Key::Binary(bytes)
        }
        SqlValue::String(s) if ty.is_string() => Key::Character(s),
        SqlValue::Decimal(d) => Key::Exact(d),
        SqlValue::Real(f) => approximate(f64::from(f)),
        SqlValue::Float(f) => approximate(f),
        SqlValue::Date(d) => Key::Timestamp(d.and_hms_opt(0, 0, 0)?),
        SqlValue::DateTime2(dt) if matches!(ty, SqlType::Time(_)) => Key::Time(dt.time()),
        SqlValue::DateTime2(dt) => Key::Timestamp(dt),
        SqlValue::DateTimeOffset { dt, offset_minutes } => {
            Key::Timestamp(dt.checked_sub_signed(Duration::minutes(i64::from(offset_minutes)))?)
        }
        n if ty.is_integer() => Key::Exact(SqlDecimal::from_i64(n.as_i64().ok()??)),
        _ => return None,
    })
}

pub fn is_valid_key(encoded: &str) -> bool {
    key(encoded).is_some()
}

pub fn compare(a: &str, b: &str) -> Ordering {
    if let (Some(x), Some(y)) = (SqlValue::variant_integer(a), SqlValue::variant_integer(b)) {
        return x.cmp(&y);
    }
    // SQLite collation callbacks cannot return errors. Keep invalid legacy
    // payloads in a separate class so the ordering remains transitive.
    let left = key(a).unwrap_or_else(|| Key::Invalid(a.to_owned()));
    let right = key(b).unwrap_or_else(|| Key::Invalid(b.to_owned()));
    match (&left, &right) {
        (Key::Character(a), Key::Character(b)) => crate::Collation::default().for_type(&crate::SqlType::NVarChar(None)).compare(a, b),
        _ => left.cmp(&right),
    }
}

/// Admission depends on the declared source type even for NULL and TRY_CAST.
pub fn validate_source(ty: &SqlType, explicit: bool) -> Result<(), crate::SqlError> {
    if !explicit {
        ty.validate_assignment_pair(&SqlType::SqlVariant)?;
    }
    let source = match ty {
        SqlType::VarChar(None) => "varchar(max)",
        SqlType::NVarChar(None) => "nvarchar(max)",
        SqlType::VarBinary(None) => "varbinary(max)",
        SqlType::Xml => "xml",
        SqlType::HierarchyId => "master.sys.hierarchyid",
        SqlType::Geography => "master.sys.geography",
        SqlType::Geometry => "master.sys.geometry",
        _ => return Ok(()),
    };
    Err(if explicit {
        crate::SqlError::new(
            529,
            16,
            1,
            format!("Explicit conversion from data type {source} to sql_variant is not allowed."),
        )
    } else {
        crate::SqlError::new(
            206,
            16,
            2,
            format!("Operand type clash: {source} is incompatible with sql_variant"),
        )
    })
}
