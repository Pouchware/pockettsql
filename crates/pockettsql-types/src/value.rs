use chrono::{NaiveDate, NaiveDateTime};

use crate::decimal::SqlDecimal;
use crate::error::SqlError;
use crate::guid::format_guid_upper;
use crate::types::SqlType;

/// Text to BIT is a zero test, not a bounded integer conversion.
/// SQL Server accepts spaces after the optional sign, but not tabs.
pub fn text_to_bit(text: &str) -> Option<bool> {
    let text = text.trim_matches(' ');
    if text.eq_ignore_ascii_case("true") { return Some(true); }
    if text.eq_ignore_ascii_case("false") { return Some(false); }
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text).trim_start_matches(' ');
    let mut nonzero = false;
    for byte in digits.bytes() {
        if !byte.is_ascii_digit() { return None; }
        nonzero |= byte != b'0';
    }
    Some(nonzero)
}

#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    Bit(bool),
    TinyInt(u8),
    SmallInt(i16),
    Int(i32),
    BigInt(i64),
    Real(f32),
    Float(f64),
    Decimal(SqlDecimal),
    String(String),
    Binary(Vec<u8>),
    /// Canonical big-endian 16-byte UUID representation.
    Guid([u8; 16]),
    Date(NaiveDate),
    DateTime2(NaiveDateTime),
    DateTimeOffset {
        dt: NaiveDateTime,
        offset_minutes: i16,
    },
    Variant {
        base_type: Box<SqlType>,
        value: Box<SqlValue>,
    },
}

const _: () = assert!(std::mem::size_of::<SqlValue>() <= 32);

impl SqlValue {
    /// SET CONTEXT_INFO checks the original payload before right-padding.
    /// Converting to a bounded varbinary first would silently truncate it.
    pub fn into_context_info(self, source: &SqlType) -> Result<Option<Vec<u8>>, SqlError> {
        let invalid = || SqlError::new(2743, 16, 3,
            "SET CONTEXT_INFO option requires varbinary (128) NOT NULL parameter.");
        let mut bytes = match self {
            Self::Binary(bytes) => bytes,
            Self::Bit(value) => vec![u8::from(value)],
            Self::TinyInt(value) => vec![value],
            Self::SmallInt(value) => value.to_be_bytes().to_vec(),
            Self::Int(value) => value.to_be_bytes().to_vec(),
            Self::BigInt(value) => value.to_be_bytes().to_vec(),
            Self::Real(value) => value.to_be_bytes().to_vec(),
            Self::Float(value) => value.to_be_bytes().to_vec(),
            Self::Guid(value) => crate::guid_to_bytes_le(value).to_vec(),
            Self::Decimal(value) => match *source {
                SqlType::Money => i64::try_from(value.rescale(4)?.unscaled)
                    .map_err(|_| invalid())?.to_be_bytes().to_vec(),
                SqlType::SmallMoney => i32::try_from(value.rescale(4)?.unscaled)
                    .map_err(|_| invalid())?.to_be_bytes().to_vec(),
                SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale } => {
                    let raw = value.rescale(scale)?.unscaled;
                    let mut out = vec![precision, scale, 0, u8::from(raw >= 0)];
                    out.extend_from_slice(&raw.unsigned_abs().to_le_bytes());
                    out
                }
                _ => return Err(invalid()),
            },
            _ => return Err(invalid()),
        };
        match bytes.len() {
            0 => Ok(None),
            1..=128 => {
                bytes.resize(128, 0);
                Ok(Some(bytes))
            }
            _ => Err(invalid()),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, SqlValue::Null)
    }

    pub fn default_type(&self) -> SqlType {
        match self {
            SqlValue::Null => SqlType::Null,
            SqlValue::Bit(_) => SqlType::Bit,
            SqlValue::TinyInt(_) => SqlType::TinyInt,
            SqlValue::SmallInt(_) => SqlType::SmallInt,
            SqlValue::Int(_) => SqlType::Int,
            SqlValue::BigInt(_) => SqlType::BigInt,
            SqlValue::Real(_) => SqlType::Real,
            SqlValue::Float(_) => SqlType::Float,
            SqlValue::Decimal(d) => SqlType::Decimal {
                precision: 38,
                scale: d.scale,
            },
            SqlValue::String(s) => {
                SqlType::inferred_text(s, true)
            }
            SqlValue::Binary(b) => SqlType::inferred_binary(b.len()),
            SqlValue::Guid(_) => SqlType::UniqueIdentifier,
            SqlValue::Date(_) => SqlType::Date,
            SqlValue::DateTime2(_) => SqlType::DateTime2(7),
            SqlValue::DateTimeOffset { .. } => SqlType::DateTimeOffset(7),
            SqlValue::Variant { .. } => SqlType::SqlVariant,
        }
    }

    pub fn as_i64(&self) -> Result<Option<i64>, SqlError> {
        match self {
            SqlValue::Null => Ok(None),
            SqlValue::Bit(b) => Ok(Some(if *b { 1 } else { 0 })),
            SqlValue::TinyInt(v) => Ok(Some(*v as i64)),
            SqlValue::SmallInt(v) => Ok(Some(*v as i64)),
            SqlValue::Int(v) => Ok(Some(*v as i64)),
            SqlValue::BigInt(v) => Ok(Some(*v)),
            SqlValue::Real(v) => crate::numeric::truncate_float(f64::from(*v)).map(Some),
            SqlValue::Float(v) => crate::numeric::truncate_float(*v).map(Some),
            SqlValue::Decimal(d) => {
                let factor = 10_i128.checked_pow(u32::from(d.scale))
                    .ok_or_else(|| SqlError::arithmetic_overflow("Invalid decimal scale"))?;
                i64::try_from(d.unscaled / factor).map(Some)
                    .map_err(|_| SqlError::arithmetic_overflow("Arithmetic overflow converting decimal to bigint."))
            }
            SqlValue::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(Some(0))
                } else {
                    t.parse::<i64>()
                        .map(Some)
                        .map_err(|_| SqlError::conversion_failed(s, "bigint"))
                }
            }
            other => Err(SqlError::conversion_failed(
                &other.to_display_string(),
                "bigint",
            )),
        }
    }

    pub fn as_bool(&self) -> Result<Option<bool>, SqlError> {
        match self {
            SqlValue::Null => Ok(None),
            SqlValue::Bit(b) => Ok(Some(*b)),
            SqlValue::TinyInt(v) => Ok(Some(*v != 0)),
            SqlValue::SmallInt(v) => Ok(Some(*v != 0)),
            SqlValue::Int(v) => Ok(Some(*v != 0)),
            SqlValue::BigInt(v) => Ok(Some(*v != 0)),
            SqlValue::Real(f) => Ok(Some(*f != 0.0)),
            SqlValue::Float(f) => Ok(Some(*f != 0.0)),
            SqlValue::Decimal(d) => Ok(Some(d.unscaled != 0)),
            SqlValue::String(s) => text_to_bit(s).map(Some)
                .ok_or_else(|| SqlError::conversion_failed(s, "bit")),
            other => Err(SqlError::conversion_failed(&other.to_display_string(), "bit")),
        }
    }

    /// The value in the error of a duplicate key.
    pub fn key_text(&self) -> String {
        match self {
            SqlValue::Null => "<NULL>".into(),
            SqlValue::Binary(bytes) => format!("0x{}", hex_encode(bytes).to_ascii_lowercase()),
            value => value.to_display_string(),
        }
    }

    pub fn to_display_string(&self) -> String {
        match self {
            SqlValue::Null => "NULL".into(),
            SqlValue::Bit(b) => if *b { "1" } else { "0" }.into(),
            SqlValue::TinyInt(v) => v.to_string(),
            SqlValue::SmallInt(v) => v.to_string(),
            SqlValue::Int(v) => v.to_string(),
            SqlValue::BigInt(v) => v.to_string(),
            SqlValue::Real(v) => v.to_string(),
            SqlValue::Float(v) => v.to_string(),
            SqlValue::Decimal(d) => d.to_string(),
            SqlValue::String(s) => s.clone(),
            SqlValue::Binary(b) => format!("0x{}", hex_encode(b)),
            SqlValue::Guid(g) => format_guid_upper(g),
            SqlValue::Date(d) => d.format("%Y-%m-%d").to_string(),
            SqlValue::DateTime2(dt) => dt.format("%Y-%m-%d %H:%M:%S%.f").to_string(),
            SqlValue::DateTimeOffset { dt, offset_minutes } => {
                let sign = if *offset_minutes >= 0 { '+' } else { '-' };
                let abs = offset_minutes.abs();
                format!(
                    "{} {}{:02}:{:02}",
                    dt.format("%Y-%m-%d %H:%M:%S%.f"),
                    sign,
                    abs / 60,
                    abs % 60
                )
            }
            SqlValue::Variant { value, .. } => value.to_display_string(),
        }
    }

    /// SQL_VARIANT stores a base value plus a type-specific header. Neither
    /// count includes the SQLite transport encoding or TDS framing.
    pub fn variant_lengths(&self, ty: &SqlType) -> Result<(i64, i64), SqlError> {
        let (bytes, header) = match (ty, self) {
            (SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. }, Self::Decimal(d)) => (i64::from(d.data_length(*scale)?), 4),
            (SqlType::Binary(_) | SqlType::VarBinary(_), Self::Binary(b)) => (b.len().try_into().map_err(|_| SqlError::arithmetic_overflow("binary length"))?, 4),
            (SqlType::Char(_) | SqlType::VarChar(_), Self::String(s)) => {
                let n = crate::Collation::default().varchar_bytes(s);
                (i64::try_from(n).map_err(|_| SqlError::arithmetic_overflow("varchar length"))?, 8)
            }
            (SqlType::NChar(_) | SqlType::NVarChar(_), Self::String(s)) => {
                let n = i64::try_from(s.encode_utf16().count()).map_err(|_| SqlError::arithmetic_overflow("nvarchar length"))?;
                (2 * n, 8)
            }
            (SqlType::DateTime2(_) | SqlType::DateTimeOffset(_) | SqlType::Time(_), _) => (i64::from(ty.max_length_bytes()), 3),
            _ => (i64::from(ty.scalar_storage_bytes().ok_or_else(|| SqlError::internal("Invalid sql_variant base value."))?), 2),
        };
        Ok((bytes, bytes + header))
    }

    pub fn encode_variant_json(base_type: &SqlType, value: &SqlValue) -> String {
        if value.is_null() {
            return format!("{{\"t\":\"{}\",\"v\":null}}", base_type.serialize_spec());
        }
        let s = match (base_type, value) {
            (SqlType::Time(_), Self::DateTime2(dt)) => dt.format("%H:%M:%S%.f").to_string(),
            _ => value.to_display_string(),
        };
        let mut esc = String::with_capacity(s.len());
        for ch in s.chars() {
            match ch {
                '\\' => esc.push_str("\\\\"),
                '"' => esc.push_str("\\\""),
                '\n' => esc.push_str("\\n"),
                '\r' => esc.push_str("\\r"),
                '\t' => esc.push_str("\\t"),
                c => esc.push(c),
            }
        }
        format!("{{\"t\":\"{}\",\"v\":\"{esc}\"}}", base_type.serialize_spec())
    }

    // Index comparisons repeatedly read the canonical integer envelopes.
    // Borrow the digits and validate their declared width without allocating.
    // Other encodings, including escaped text, go through the general codec.
    pub(crate) fn variant_integer(s: &str) -> Option<i64> {
        let rest = s.strip_prefix(r#"{"t":""#)?;
        let (ty, digits) = if let Some(v) = rest.strip_prefix(r#"INT","v":""#) {
            (SqlType::Int, v)
        } else if let Some(v) = rest.strip_prefix(r#"BIGINT","v":""#) {
            (SqlType::BigInt, v)
        } else if let Some(v) = rest.strip_prefix(r#"SMALLINT","v":""#) {
            (SqlType::SmallInt, v)
        } else if let Some(v) = rest.strip_prefix(r#"TINYINT","v":""#) {
            (SqlType::TinyInt, v)
        } else {
            (SqlType::Bit, rest.strip_prefix(r#"BIT","v":""#)?)
        };
        let n = digits.strip_suffix(r#""}"#)?.parse::<i64>().ok()?;
        ty.accepts_integer_storage(n).then_some(n)
    }

    pub fn decode_variant_json(s: &str) -> Option<(SqlType, SqlValue)> {
        let trimmed = s.trim();
        let rest = trimmed.strip_prefix("{\"t\":\"")?;
        let mid = rest.find("\",\"v\":")?;
        let spec = &rest[..mid];
        let base_type = SqlType::deserialize_spec(spec)?;
        let val_part = rest[mid + 6..].strip_suffix('}')?.trim();
        if val_part == "null" {
            return Some((base_type, SqlValue::Null));
        }
        let inner = val_part.strip_prefix('"')?.strip_suffix('"')?;
        let mut unesc = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => unesc.push('\n'),
                    Some('r') => unesc.push('\r'),
                    Some('t') => unesc.push('\t'),
                    Some('"') => unesc.push('"'),
                    Some('\\') => unesc.push('\\'),
                    Some(other) => {
                        unesc.push('\\');
                        unesc.push(other);
                    }
                    None => break,
                }
            } else {
                unesc.push(c);
            }
        }
        let val = match &base_type {
            // These are canonical storage strings, not session-formatted
            // user literals. Recover the native cell before TDS serialization.
            SqlType::Date => SqlValue::Date(NaiveDate::parse_from_str(&unesc, "%Y-%m-%d").ok()?),
            SqlType::Time(_) => {
                let time = chrono::NaiveTime::parse_from_str(&unesc, "%H:%M:%S%.f").ok()?;
                SqlValue::DateTime2(NaiveDate::from_ymd_opt(1900, 1, 1)?.and_time(time))
            }
            SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) =>
                SqlValue::DateTime2(NaiveDateTime::parse_from_str(&unesc, "%Y-%m-%d %H:%M:%S%.f").ok()?),
            SqlType::DateTimeOffset(_) => {
                let value = chrono::DateTime::parse_from_str(&unesc, "%Y-%m-%d %H:%M:%S%.f %:z").ok()?;
                SqlValue::DateTimeOffset {
                    dt: value.naive_local(),
                    offset_minutes: i16::try_from(value.offset().local_minus_utc() / 60).ok()?,
                }
            }
            SqlType::Binary(_) | SqlType::VarBinary(_) => {
                let digits = unesc.strip_prefix("0x")?;
                if !digits.is_ascii() || !digits.len().is_multiple_of(2) { return None; }
                let bytes = (0..digits.len()).step_by(2)
                    .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).ok())
                    .collect::<Option<Vec<_>>>()?;
                SqlValue::Binary(bytes)
            }
            ty if ty.is_numeric() => SqlValue::String(unesc).coerce_numeric(ty).ok()?,
            SqlType::UniqueIdentifier => SqlValue::Guid(crate::guid::parse_guid_str(&unesc).ok()?),
            _ => SqlValue::String(unesc),
        };
        Some((base_type, val))
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02X}");
    }
    out
}

#[cfg(test)]
mod bit_tests {
    use super::*;

    #[test]
    fn bit_text_conversion_scans_all_digits_without_integer_overflow() {
        for (text, expected) in [
            ("-  00", false), ("+", false), ("-1", true), ("  TRUE  ", true),
            ("99999999999999999999999999999999999999999", true),
        ] {
            assert_eq!(SqlValue::String(text.into()).coerce_numeric(&SqlType::Bit).unwrap(),
                SqlValue::Bit(expected));
        }
        for text in ["0.1", "1e2", "1 0", "1\t", "99999999999999999999999999999999999999999x"] {
            assert!(SqlValue::String(text.into()).coerce_numeric(&SqlType::Bit).is_err());
        }
    }
}
