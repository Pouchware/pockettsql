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

fn format_dt_sqlite(dt: chrono::NaiveDateTime) -> String {
    let nanos = dt.and_utc().timestamp_subsec_nanos();
    if nanos.is_multiple_of(1_000_000) {
        dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
    } else {
        let frac7 = format!("{:07}", nanos / 100);
        let trimmed = frac7.trim_end_matches('0');
        format!("{}.{}", dt.format("%Y-%m-%d %H:%M:%S"), trimmed)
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
        SqlValue::DateTime2(dt) => SqliteValue::Text(format_dt_sqlite(*dt)),
        SqlValue::DateTimeOffset { dt, offset_minutes } => {
            let sign = if *offset_minutes >= 0 { '+' } else { '-' };
            let abs = offset_minutes.abs();
            SqliteValue::Text(format!(
                "{} {}{:02}:{:02}",
                format_dt_sqlite(*dt),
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

pub fn sqlite_value_to_sql_value(
    val: rusqlite::types::ValueRef<'_>,
    expected: &SqlType,
) -> Result<SqlValue, SqlError> {
    use rusqlite::types::ValueRef;
    if matches!(val, ValueRef::Null) {
        return Ok(SqlValue::Null);
    }

    match expected {
        SqlType::Bit => match val {
            ValueRef::Integer(i) => Ok(SqlValue::Bit(i != 0)),
            ValueRef::Real(f) => Ok(SqlValue::Bit(f != 0.0)),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("");
                Ok(SqlValue::Bit(
                    s == "1" || s.eq_ignore_ascii_case("true"),
                ))
            }
            _ => Ok(SqlValue::Bit(false)),
        },
        SqlType::TinyInt => match val {
            ValueRef::Integer(i) => u8::try_from(i).map(SqlValue::TinyInt)
                .map_err(|_| SqlError::arithmetic_overflow("Arithmetic overflow converting to tinyint.")),
            ValueRef::Real(f) if (u8::MIN as f64..=u8::MAX as f64).contains(&f.trunc()) =>
                Ok(SqlValue::TinyInt(f as u8)),
            ValueRef::Real(_) => Err(SqlError::arithmetic_overflow("Arithmetic overflow converting to tinyint.")),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("0").trim();
                Ok(SqlValue::TinyInt(s.parse().unwrap_or(0)))
            }
            _ => Ok(SqlValue::TinyInt(0)),
        },
        SqlType::SmallInt => match val {
            ValueRef::Integer(i) => i16::try_from(i).map(SqlValue::SmallInt)
                .map_err(|_| SqlError::arithmetic_overflow("Arithmetic overflow converting to smallint.")),
            ValueRef::Real(f) if (i16::MIN as f64..=i16::MAX as f64).contains(&f.trunc()) =>
                Ok(SqlValue::SmallInt(f as i16)),
            ValueRef::Real(_) => Err(SqlError::arithmetic_overflow("Arithmetic overflow converting to smallint.")),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("0").trim();
                Ok(SqlValue::SmallInt(s.parse().unwrap_or(0)))
            }
            _ => Ok(SqlValue::SmallInt(0)),
        },
        SqlType::Int if matches!(val, ValueRef::Integer(i) if i32::try_from(i).is_err())
            || matches!(val, ValueRef::Real(f) if !(i32::MIN as f64..=i32::MAX as f64).contains(&f.trunc())) =>
        {
            Err(SqlError::arithmetic_overflow("Arithmetic overflow error converting expression to data type int."))
        }
        SqlType::Int | SqlType::Null => match val {
            ValueRef::Integer(i) => Ok(SqlValue::Int(i as i32)),
            ValueRef::Real(f) => Ok(SqlValue::Int(f as i32)),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("0").trim();
                Ok(SqlValue::Int(s.parse().unwrap_or(0)))
            }
            _ => Ok(SqlValue::Int(0)),
        },
        SqlType::BigInt => match val {
            ValueRef::Integer(i) => Ok(SqlValue::BigInt(i)),
            ValueRef::Real(f) => Ok(SqlValue::BigInt(f as i64)),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("0").trim();
                Ok(SqlValue::BigInt(s.parse().unwrap_or(0)))
            }
            _ => Ok(SqlValue::BigInt(0)),
        },
        SqlType::Real => match val {
            ValueRef::Real(f) => Ok(SqlValue::Real(f as f32)),
            ValueRef::Integer(i) => Ok(SqlValue::Real(i as f32)),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("0").trim();
                Ok(SqlValue::Real(s.parse().unwrap_or(0.0)))
            }
            _ => Ok(SqlValue::Real(0.0)),
        },
        SqlType::Float => match val {
            ValueRef::Real(f) => Ok(SqlValue::Float(f)),
            ValueRef::Integer(i) => Ok(SqlValue::Float(i as f64)),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("0").trim();
                Ok(SqlValue::Float(s.parse().unwrap_or(0.0)))
            }
            _ => Ok(SqlValue::Float(0.0)),
        },
        SqlType::Decimal { scale, .. } => {
            let dec = match val {
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("0");
                    SqlDecimal::parse(s)?
                }
                ValueRef::Integer(i) => SqlDecimal::from_i64(i),
                ValueRef::Real(f) => SqlDecimal::parse(&f.to_string())?,
                _ => SqlDecimal::zero(*scale),
            };
            Ok(SqlValue::Decimal(dec.rescale(*scale)?))
        }
        SqlType::Money | SqlType::SmallMoney => {
            let is_sm = matches!(expected, SqlType::SmallMoney);
            let dec = match val {
                ValueRef::Text(t) => {
                    SqlDecimal::parse_money(std::str::from_utf8(t).unwrap_or("0"), is_sm)?
                }
                ValueRef::Integer(i) => SqlDecimal::from_i64(i),
                ValueRef::Real(f) => SqlDecimal::parse(&f.to_string())?,
                _ => SqlDecimal::zero(4),
            };
            Ok(SqlValue::Decimal(dec.rescale(4)?))
        }
        SqlType::UniqueIdentifier => match val {
            ValueRef::Blob(b) if b.len() == 16 => {
                let arr: [u8; 16] = b.try_into().unwrap();
                Ok(SqlValue::Guid(arr))
            }
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("");
                Ok(SqlValue::Guid(parse_guid_str(s)?))
            }
            _ => Err(SqlError::conversion_failed("value", "uniqueidentifier")),
        },
        SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::RowVersion => match val {
            ValueRef::Blob(b) => Ok(SqlValue::Binary(b.to_vec())),
            ValueRef::Text(t) => Ok(SqlValue::Binary(t.to_vec())),
            ValueRef::Integer(i) => Ok(SqlValue::Binary(i.to_be_bytes().to_vec())),
            _ => Ok(SqlValue::Binary(Vec::new())),
        },
        SqlType::Date => {
            let s = match val {
                ValueRef::Text(t) => std::str::from_utf8(t).unwrap_or("").to_string(),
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
                ValueRef::Text(t) => std::str::from_utf8(t).unwrap_or("").to_string(),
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
                ValueRef::Text(t) => std::str::from_utf8(t).unwrap_or("").to_string(),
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
                let s = String::from_utf8_lossy(t);
                if let Some((bt, v)) = SqlValue::decode_variant_json(&s) {
                    Ok(SqlValue::Variant {
                        base_type: Box::new(bt),
                        value: Box::new(v),
                    })
                } else {
                    Ok(SqlValue::Variant {
                        base_type: Box::new(SqlType::NVarChar(Some(s.chars().count().clamp(1, 4000) as u16))),
                        value: Box::new(SqlValue::String(s.into_owned())),
                    })
                }
            }
            ValueRef::Integer(i) => Ok(SqlValue::Variant {
                base_type: Box::new(SqlType::Int),
                value: Box::new(SqlValue::Int(i as i32)),
            }),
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
        | SqlType::Time(_)
        | SqlType::Xml
        | SqlType::HierarchyId
        | SqlType::Geometry
        | SqlType::Geography
        | SqlType::Json
        | SqlType::Vector(_)
        | SqlType::UserDefined(_) => {
            match val {
                ValueRef::Text(t) => Ok(SqlValue::String(
                    String::from_utf8_lossy(t).into_owned(),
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

mod hex {
    pub fn encode_upper(b: &[u8]) -> String {
        let mut s = String::with_capacity(b.len() * 2);
        for byte in b {
            use std::fmt::Write;
            let _ = write!(&mut s, "{byte:02X}");
        }
        s
    }
}
