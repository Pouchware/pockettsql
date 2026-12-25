use pockettsql_types::{
    SqlDecimal, SqlError, SqlType, SqlValue, format_guid_upper, parse_guid_str,
};
use rusqlite::types::Value as SqliteValue;

pub use pockettsql_types::sqlite_ident;

/// Formats a physical table identifier; supports attached filegroup shard names (`fg_alias.bare_phys`).
pub fn sqlite_table_ref(phys: &str) -> String {
    if let Some((schema_alias, table)) = phys.split_once('.') {
        format!("{}.{}", sqlite_ident(schema_alias), sqlite_ident(table))
    } else {
        sqlite_ident(phys)
    }
}

pub fn sql_value_to_sqlite_param(val: &SqlValue) -> SqliteValue {
    match val {
        SqlValue::Null => SqliteValue::Null,
        SqlValue::Bit(b) => SqliteValue::Integer(if *b { 1 } else { 0 }),
        SqlValue::TinyInt(v) => SqliteValue::Integer(*v as i64),
        SqlValue::SmallInt(v) => SqliteValue::Integer(*v as i64),
        SqlValue::Int(v) => SqliteValue::Integer(*v as i64),
        SqlValue::BigInt(v) => SqliteValue::Integer(*v),
        SqlValue::Real(v) => SqliteValue::Real(*v as f64),
        SqlValue::Float(v) => SqliteValue::Real(*v),
        SqlValue::Decimal(d) => SqliteValue::Text(d.to_string()),
        SqlValue::String(s) => SqliteValue::Text(s.clone()),
        SqlValue::Binary(b) => SqliteValue::Blob(b.clone()),
        SqlValue::Guid(g) => SqliteValue::Blob(g.to_vec()),
        SqlValue::Date(d) => SqliteValue::Text(d.format("%Y-%m-%d").to_string()),
        SqlValue::DateTime2(dt) => SqliteValue::Text(pockettsql_types::temporal::format_timestamp(*dt)),
        SqlValue::DateTimeOffset { dt, offset_minutes } => {
            let sign = if *offset_minutes >= 0 { '+' } else { '-' };
            let abs = offset_minutes.abs();
            SqliteValue::Text(format!(
                "{} {}{:02}:{:02}",
                pockettsql_types::temporal::format_timestamp(*dt),
                sign,
                abs / 60,
                abs % 60
            ))
        }
        SqlValue::Variant { base_type, value } => {
            SqliteValue::Text(SqlValue::encode_variant_json(base_type, value))
        }
    }
}

/// Numeric storage boundary shared by buffered rows, compiled reads and
/// parallel results. SQLite storage class alone does not establish SQL width.
#[inline]
pub fn decode_numeric(val: rusqlite::types::ValueRef<'_>, ty: &SqlType) -> Result<SqlValue, SqlError> {
    use rusqlite::types::ValueRef;
    let value = match val {
        ValueRef::Null => return Ok(SqlValue::Null),
        ValueRef::Integer(i) if ty.is_integer() || *ty == SqlType::Null =>
            return ty.checked_integer(i),
        ValueRef::Integer(i) => SqlValue::BigInt(i),
        ValueRef::Real(f) => SqlValue::Float(f),
        ValueRef::Text(bytes) => {
            let s = storage_text(bytes, ty)?;
            if ty.is_decimal() {
                let d = match ty {
                    SqlType::Decimal { .. } | SqlType::Numeric { .. } => SqlDecimal::parse(s)?,
                    _ => SqlDecimal::parse_money(s, *ty == SqlType::SmallMoney)?,
                };
                return ty.checked_decimal(d).map(SqlValue::Decimal);
            }
            SqlValue::String(s.into())
        }
        ValueRef::Blob(_) => return Err(SqlError::conversion_failed("binary storage", ty.sql_server_name())),
    };
    value.coerce_numeric(ty)
}

/// SQLite TEXT can contain arbitrary bytes. Only binary consumers may bypass validation.
#[inline]
pub fn storage_text<'a>(bytes: &'a [u8], ty: &SqlType) -> Result<&'a str, SqlError> {
    std::str::from_utf8(bytes)
        .map_err(|_| SqlError::conversion_failed("invalid UTF-8", ty.sql_server_name()))
}

pub fn sqlite_value_to_sql_value(
    val: rusqlite::types::ValueRef<'_>,
    expected: &SqlType,
) -> Result<SqlValue, SqlError> {
    use rusqlite::types::ValueRef;
    if matches!(val, ValueRef::Null) {
        return Ok(SqlValue::Null);
    }

    match expected {
        SqlType::Bit | SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt
        | SqlType::Null | SqlType::Float | SqlType::Real | SqlType::Decimal { .. } | SqlType::Numeric { .. }
        | SqlType::Money | SqlType::SmallMoney => decode_numeric(val, expected),
        SqlType::UniqueIdentifier => match val {
            ValueRef::Blob(b) if b.len() == 16 => {
                let arr: [u8; 16] = b.try_into().unwrap();
                Ok(SqlValue::Guid(arr))
            }
            ValueRef::Text(t) => {
                let s = storage_text(t, expected)?;
                Ok(SqlValue::Guid(parse_guid_str(s)?))
            }
            _ => Err(SqlError::conversion_failed("value", "uniqueidentifier")),
        },
        SqlType::Image | SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::RowVersion => match val {
            ValueRef::Blob(b) => Ok(SqlValue::Binary(b.to_vec())),
            ValueRef::Text(t) => Ok(SqlValue::Binary(t.to_vec())),
            ValueRef::Integer(i) => Ok(SqlValue::Binary(i.to_be_bytes().to_vec())),
            _ => Ok(SqlValue::Binary(Vec::new())),
        },
        SqlType::HierarchyId => match val {
            ValueRef::Blob(b) => Ok(SqlValue::Binary(b.to_vec())),
            ValueRef::Text(t) => pockettsql_types::hierarchy::parse(storage_text(t, expected)?).map(SqlValue::Binary),
            _ => Err(SqlError::conversion_failed("value", "hierarchyid")),
        },
        SqlType::Date => {
            let s = match val {
                ValueRef::Text(t) => storage_text(t, expected)?.to_string(),
                _ => return Err(SqlError::conversion_failed("value", "date")),
            };
            if s.trim().is_empty() {
                return Ok(SqlValue::Date(
                    chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
                ));
            }
            let dt = pockettsql_catalog::functions::parse_datetime_with_dateformat(&s, "mdy")
                .ok_or_else(|| SqlError::conversion_failed(&s, "date"))?;
            Ok(SqlValue::Date(dt.date()))
        }
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => {
            let s = match val {
                ValueRef::Text(t) => storage_text(t, expected)?.to_string(),
                _ => return Err(SqlError::conversion_failed("value", "datetime2")),
            };
            if s.trim().is_empty() {
                return Ok(SqlValue::DateTime2(
                    chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap(),
                ));
            }
            let dt = pockettsql_catalog::functions::parse_datetime_with_dateformat(&s, "mdy")
                .ok_or_else(|| SqlError::conversion_failed(&s, "datetime2"))?;
            Ok(SqlValue::DateTime2(dt))
        }
        SqlType::DateTimeOffset(_) => {
            let s = match val {
                ValueRef::Text(t) => storage_text(t, expected)?.to_string(),
                _ => return Err(SqlError::conversion_failed("value", "datetimeoffset")),
            };
            if s.trim().is_empty() {
                return Ok(SqlValue::DateTimeOffset {
                    dt: chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap(),
                    offset_minutes: 0,
                });
            }
            let (dt, offset_minutes) = pockettsql_catalog::tz::parse_datetimeoffset_any(&s)
                .ok_or_else(|| SqlError::conversion_failed(&s, "datetimeoffset"))?;
            Ok(SqlValue::DateTimeOffset { dt, offset_minutes })
        }
        SqlType::SqlVariant => match val {
            ValueRef::Text(t) => {
                let s = storage_text(t, expected)?;
                if let Some((bt, v)) = SqlValue::decode_variant_json(s) {
                    Ok(SqlValue::Variant {
                        base_type: Box::new(bt),
                        value: Box::new(v),
                    })
                } else {
                    Ok(SqlValue::Variant {
                        base_type: Box::new(SqlType::NVarChar(Some(s.encode_utf16().count().clamp(1, 4000) as u16))),
                        value: Box::new(SqlValue::String(s.to_owned())),
                    })
                }
            }
            ValueRef::Integer(i) => {
                let (ty, value) = match i32::try_from(i) {
                    Ok(n) => (SqlType::Int, SqlValue::Int(n)),
                    Err(_) => (SqlType::BigInt, SqlValue::BigInt(i)),
                };
                Ok(SqlValue::Variant {
                    base_type: Box::new(ty),
                    value: Box::new(value),
                })
            }
            ValueRef::Real(f) => Ok(SqlValue::Variant {
                base_type: Box::new(SqlType::Float),
                value: Box::new(SqlValue::Float(f)),
            }),
            ValueRef::Blob(b) => Ok(SqlValue::Variant {
                base_type: Box::new(SqlType::VarBinary(Some(b.len().clamp(1, 8000) as u16))),
                value: Box::new(SqlValue::Binary(b.to_vec())),
            }),
            ValueRef::Null => Ok(SqlValue::Null),
        },
        SqlType::Char(_)
        | SqlType::VarChar(_)
        | SqlType::NChar(_)
        | SqlType::NVarChar(_)
        | SqlType::Text | SqlType::NText
        | SqlType::Time(_)
        | SqlType::Xml
        | SqlType::Geometry
        | SqlType::Geography
        | SqlType::Json
        | SqlType::Vector(_)
        | SqlType::UserDefined(_) => {
            match val {
                ValueRef::Text(t) => Ok(SqlValue::String(
                    storage_text(t, expected)?.to_owned(),
                )),
                ValueRef::Integer(i) => Ok(SqlValue::String(i.to_string())),
                ValueRef::Real(f) => Ok(SqlValue::String(f.to_string())),
                ValueRef::Blob(b) if b.len() == 16 => {
                    let arr: [u8; 16] = b.try_into().unwrap();
                    Ok(SqlValue::String(format_guid_upper(&arr)))
                }
                ValueRef::Blob(b) => Ok(SqlValue::String(format!("0x{}", hex::encode_upper(b)))),
                ValueRef::Null => Ok(SqlValue::Null),
            }
        }
    }
}

pub(crate) mod hex {
    pub fn encode_upper(b: &[u8]) -> String {
        let mut s = String::with_capacity(b.len() * 2);
        for byte in b {
            use std::fmt::Write;
            let _ = write!(&mut s, "{byte:02X}");
        }
        s
    }
}
