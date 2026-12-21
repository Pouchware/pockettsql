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

impl SqlValue {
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

    pub fn encode_variant_json(base_type: &SqlType, value: &SqlValue) -> String {
        if value.is_null() {
            return format!("{{\"t\":\"{}\",\"v\":null}}", base_type.serialize_spec());
        }
        let s = value.to_display_string();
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
            SqlType::Bit => SqlValue::Bit(unesc == "1" || unesc.eq_ignore_ascii_case("true")),
            SqlType::TinyInt => SqlValue::TinyInt(unesc.trim().parse().unwrap_or(0)),
            SqlType::SmallInt => SqlValue::SmallInt(unesc.trim().parse().unwrap_or(0)),
            SqlType::Int => SqlValue::Int(unesc.trim().parse().unwrap_or(0)),
            SqlType::BigInt => SqlValue::BigInt(unesc.trim().parse().unwrap_or(0)),
            SqlType::Real => SqlValue::Real(unesc.trim().parse().unwrap_or(0.0)),
            SqlType::Float => SqlValue::Float(unesc.trim().parse().unwrap_or(0.0)),
            SqlType::Decimal { scale, .. } => SqlDecimal::parse(&unesc)
                .and_then(|d| d.rescale(*scale))
                .map(SqlValue::Decimal)
                .unwrap_or(SqlValue::String(unesc)),
            SqlType::Money | SqlType::SmallMoney => SqlDecimal::parse(&unesc)
                .and_then(|d| d.rescale(4))
                .map(SqlValue::Decimal)
                .unwrap_or(SqlValue::String(unesc)),
            SqlType::UniqueIdentifier => crate::guid::parse_guid_str(&unesc)
                .map(SqlValue::Guid)
                .unwrap_or(SqlValue::String(unesc)),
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
