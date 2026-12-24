//! CHECKSUM and BINARY_CHECKSUM, measured on SQL Server 2022. Both rotate the
//! sum by four bits and add the next part with XOR.
use super::*;
use super::crypto_agg::text_bytes;
use pockettsql_types::{Collation, CollationInfo, SqlError, guid_to_bytes_le};

/// The characters that stand for two letters.
const DOUBLE: [u8; 3] = [0xC6, 0xDF, 0xE6];
const NULL: u32 = 0x7FFF_FFFF;

/// The part of each character of code page 1252 in the default collation.
/// The letters that expand to two, such as sharp s, rotate twice.
const DEFAULT_ORDER: [u16; 256] = [
    0x0, 0x1, 0x2, 0x3, 0x4, 0x5, 0x6, 0x7, 0x8, 0x9, 0xA, 0xB, 0xC, 0xD, 0xE, 0xF,
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1A, 0x1B, 0x1C, 0x1D, 0x1E, 0x1F,
    0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x2B, 0x2C, 0x2D, 0x2E, 0x2F,
    0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A, 0x8B, 0x8C, 0x8D, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35,
    0x36, 0x8E, 0x8F, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0x9B, 0x9C,
    0x9D, 0x9E, 0x9F, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0x37, 0x38, 0x39, 0x3A, 0x3B,
    0x3C, 0x8E, 0x8F, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9A, 0x9B, 0x9C,
    0x9D, 0x9E, 0x9F, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7, 0x3D, 0x3E, 0x3F, 0x40, 0x41,
    0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D, 0x4E, 0x4F, 0x50, 0x51,
    0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A, 0x5B, 0x5C, 0x5D, 0x5E, 0x5F, 0x60, 0x61,
    0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x6F, 0x70, 0x71,
    0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x7B, 0x7C, 0x7D, 0x7E, 0x7F, 0x80, 0x81,
    0x28E, 0x38E, 0x48E, 0x58E, 0x68E, 0x78E, 0x1972, 0x190, 0x292, 0x392, 0x492, 0x592, 0x196, 0x296, 0x396, 0x496,
    0xA8, 0x19B, 0x19C, 0x29C, 0x39C, 0x49C, 0x59C, 0x82, 0x69C, 0x1A2, 0x2A2, 0x3A2, 0x4A2, 0x1A6, 0xA9, 0x1BA0,
    0x28E, 0x38E, 0x48E, 0x58E, 0x68E, 0x78E, 0x1972, 0x190, 0x292, 0x392, 0x492, 0x592, 0x196, 0x296, 0x396, 0x496,
    0xA8, 0x19B, 0x19C, 0x29C, 0x39C, 0x49C, 0x59C, 0x83, 0x69C, 0x1A2, 0x2A2, 0x3A2, 0x4A2, 0x1A6, 0xA9, 0x2A6,
];

fn roll(parts: impl IntoIterator<Item = u32>) -> u32 {
    parts.into_iter().fold(0, |sum, part| sum.rotate_left(4) ^ part)
}

/// A sum that differs from the server but is equal for equal values.
fn opaque(bytes: &[u8]) -> u32 {
    bytes.iter().fold(2_166_136_261, |sum, byte| (sum ^ u32::from(*byte)).wrapping_mul(16_777_619))
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn halves(n: i64) -> u32 {
    (n >> 32) as u32 ^ n as u32
}

#[allow(clippy::cast_sign_loss)]
fn text(value: String, ty: &SqlType, collation: &str, binary: bool) -> u32 {
    let value = value.trim_end_matches(' ');
    let known = Collation::from_name(collation).unwrap_or_default();
    if !binary && !known.name().contains("_BIN") {
        if !ty.is_ansi() || known.name() != Collation::default().name() {
            return opaque(known.for_type(ty).key(value).as_bytes());
        }
        return text_bytes(value.to_owned(), 1252).into_iter().fold(0, |sum, byte| {
            sum.rotate_left(if DOUBLE.contains(&byte) { 8 } else { 4 }) ^ u32::from(DEFAULT_ORDER[usize::from(byte)])
        });
    }
    if ty.is_ansi() {
        let page = CollationInfo::find(collation).map_or(1252, |info| info.code_page);
        roll(text_bytes(value.to_owned(), page).into_iter().map(|byte| i32::from(byte as i8) as u32))
    } else {
        roll(value.encode_utf16().map(u32::from))
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn part(raw: ValueRef<'_>, spec: &str, collation: &str, binary: bool) -> Result<u32, SqlError> {
    if matches!(raw, ValueRef::Null) {
        return Ok(NULL);
    }
    let ty = SqlType::deserialize_spec(spec).unwrap_or(SqlType::Null);
    if ty == SqlType::SqlVariant {
        return Ok(opaque(value_ref_to_string(raw).as_bytes()));
    }
    Ok(match string_convert::typed_value(raw, &ty, spec)? {
        SqlValue::Null => NULL,
        SqlValue::BigInt(n) => match ty {
            SqlType::BigInt => halves(n),
            SqlType::SmallInt => u32::from(n as i16 as u16),
            _ => n as i32 as u32,
        },
        SqlValue::Float(f) if ty == SqlType::Real => (f as f32).to_bits(),
        SqlValue::Float(f) => halves(f.to_bits() as i64),
        SqlValue::Decimal(d) if ty == SqlType::SmallMoney => d.rescale(4)?.unscaled as u32,
        SqlValue::Decimal(d) if ty == SqlType::Money =>
            halves(i64::try_from(d.rescale(4)?.unscaled).unwrap_or_default()),
        SqlValue::Decimal(d) => {
            let mut digits = d.unscaled;
            while digits != 0 && digits % 10 == 0 {
                digits /= 10;
            }
            if digits == 0 { 0 } else { opaque(&digits.unsigned_abs().to_le_bytes()) }
        }
        value @ (SqlValue::DateTime2(_) | SqlValue::DateTimeOffset { .. }) => {
            let dt = match value {
                SqlValue::DateTime2(dt) => dt,
                SqlValue::DateTimeOffset { dt, offset_minutes } => dt - Duration::minutes(offset_minutes.into()),
                _ => return Ok(NULL),
            };
            let dt = if let SqlType::DateTime = ty { pockettsql_types::convert::datetime_instant(dt) } else { dt };
            let epoch = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap_or_default();
            let days = if matches!(ty, SqlType::Time(_)) { 0 } else { (dt.date() - epoch).num_days() as i32 as u32 };
            let seconds = i64::from(dt.num_seconds_from_midnight());
            let nanos = i64::from(dt.nanosecond());
            match ty {
                SqlType::Date => days,
                SqlType::SmallDateTime => days << 16 | (seconds / 60) as u32,
                SqlType::DateTime => days ^ (seconds * 300 + (nanos * 3 + 5_000_000) / 10_000_000) as u32,
                _ => days ^ halves(seconds * 10_000_000 + nanos / 100),
            }
        }
        SqlValue::Guid(guid) => roll(guid_to_bytes_le(guid).into_iter().map(u32::from)),
        SqlValue::Binary(bytes) => {
            let end = bytes.iter().rposition(|byte| *byte != 0).map_or(0, |last| last + 1);
            roll(bytes[..end].iter().copied().map(u32::from))
        }
        SqlValue::String(value) => text(value, &ty, collation, binary),
        _ => opaque(value_ref_to_string(raw).as_bytes()),
    })
}

/// The arguments are the kind of sum, and then a type, a collation and a value for each part.
pub(super) fn register(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function("tsql_typed_checksum", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let binary: bool = ctx.get(0)?;
        let mut sum = 0u32;
        for i in (1..ctx.len()).step_by(3) {
            let (spec, collation) = (ctx.get_raw(i).as_str()?, ctx.get_raw(i + 1).as_str()?);
            let part = part(ctx.get_raw(i + 2), spec, collation, binary)
                .map_err(|e| tsql_udf_err(e.number, e.severity, e.state, &e.message))?;
            sum = sum.rotate_left(4) ^ part;
        }
        Ok(sum.cast_signed())
    })
}
