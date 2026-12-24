//! The bytes of typed values, as CAST to and from binary shows them.
use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};

use crate::guid::{guid_from_bytes_le, guid_to_bytes_le};
use crate::{SqlDecimal, SqlError, SqlType, SqlValue};

const TICKS_PER_DAY: i64 = 25_920_000;

/// How a value that does not fill the target is cut and padded.
enum Layout {
    /// A number: the last bytes count, zeros go in front.
    Number,
    /// A decimal: the first bytes count, zeros go in front.
    Decimal,
    /// The first bytes count, zeros go behind.
    Text,
    /// Like `Text`, but the value cannot be cut.
    Whole,
}

fn day_zero() -> NaiveDate {
    NaiveDate::from_ymd_opt(1, 1, 1).unwrap_or_default()
}

fn legacy_epoch() -> NaiveDate {
    NaiveDate::from_ymd_opt(1900, 1, 1).unwrap_or_default()
}

fn date_bytes(date: NaiveDate) -> [u8; 3] {
    let [a, b, c, ..] = (date - day_zero()).num_days().to_le_bytes();
    [a, b, c]
}

fn time_width(scale: u8) -> usize {
    match scale {
        0..=2 => 3,
        3..=4 => 4,
        _ => 5,
    }
}

/// The scale, then the count of the smallest unit since midnight.
fn time_bytes(time: NaiveTime, scale: u8) -> Vec<u8> {
    let units = u64::from(time.num_seconds_from_midnight()) * 10_000_000 + u64::from(time.nanosecond() / 100);
    let units = units / 10_u64.pow(u32::from(7 - scale.min(7)));
    let mut bytes = vec![scale];
    bytes.extend_from_slice(&units.to_le_bytes()[..time_width(scale)]);
    bytes
}

fn decimal_bytes(value: SqlDecimal, precision: u8) -> Vec<u8> {
    let mut bytes = vec![precision, value.scale, 0, u8::from(value.unscaled >= 0)];
    let mantissa = value.unscaled.unsigned_abs().to_le_bytes();
    let used = mantissa.iter().rposition(|b| *b != 0).map_or(1, |i| i / 4 + 1);
    bytes.extend_from_slice(&mantissa[..used * 4]);
    bytes
}

fn encode(value: &SqlValue, source: &SqlType) -> Result<(Vec<u8>, Layout), SqlError> {
    let invalid = || SqlError::internal(format!("Invalid {} value.", source.sql_server_name()));
    let last = |bytes: [u8; 8], n: usize| (bytes[8 - n..].to_vec(), Layout::Number);
    Ok(match (source, value) {
        (SqlType::Money | SqlType::SmallMoney, SqlValue::Decimal(d)) => {
            let units = i64::try_from(d.rescale(4)?.unscaled).map_err(|_| invalid())?;
            last(units.to_be_bytes(), if *source == SqlType::Money { 8 } else { 4 })
        }
        (SqlType::Decimal { precision, .. } | SqlType::Numeric { precision, .. }, SqlValue::Decimal(d)) =>
            (decimal_bytes(*d, *precision), Layout::Decimal),
        (SqlType::Float, SqlValue::Float(f)) => (f.to_be_bytes().to_vec(), Layout::Number),
        #[allow(clippy::cast_possible_truncation)]
        (SqlType::Real, SqlValue::Float(f)) => ((*f as f32).to_be_bytes().to_vec(), Layout::Number),
        (SqlType::Real, SqlValue::Real(f)) => (f.to_be_bytes().to_vec(), Layout::Number),
        (SqlType::DateTime, SqlValue::DateTime2(dt)) => {
            let ticks = crate::convert::datetime_ticks(*dt);
            let days = i32::try_from(ticks.div_euclid(TICKS_PER_DAY)).map_err(|_| invalid())?;
            let time = u32::try_from(ticks.rem_euclid(TICKS_PER_DAY)).map_err(|_| invalid())?;
            ([days.to_be_bytes(), time.to_be_bytes()].concat(), Layout::Number)
        }
        (SqlType::SmallDateTime, SqlValue::DateTime2(dt)) => {
            let days = u16::try_from((dt.date() - legacy_epoch()).num_days()).map_err(|_| invalid())?;
            let minutes = u16::try_from(dt.num_seconds_from_midnight() / 60).map_err(|_| invalid())?;
            ([days.to_be_bytes(), minutes.to_be_bytes()].concat(), Layout::Number)
        }
        (SqlType::Date, SqlValue::DateTime2(dt)) => (date_bytes(dt.date()).to_vec(), Layout::Text),
        (SqlType::Date, SqlValue::Date(date)) => (date_bytes(*date).to_vec(), Layout::Text),
        (SqlType::Time(scale), SqlValue::DateTime2(dt)) => (time_bytes(dt.time(), *scale), Layout::Whole),
        (SqlType::DateTime2(scale), SqlValue::DateTime2(dt)) => {
            let mut bytes = time_bytes(dt.time(), *scale);
            bytes.extend_from_slice(&date_bytes(dt.date()));
            (bytes, Layout::Whole)
        }
        (SqlType::DateTimeOffset(scale), SqlValue::DateTimeOffset { dt, offset_minutes }) => {
            let utc = *dt - Duration::minutes(i64::from(*offset_minutes));
            let mut bytes = time_bytes(utc.time(), *scale);
            bytes.extend_from_slice(&date_bytes(utc.date()));
            bytes.extend_from_slice(&offset_minutes.to_le_bytes());
            (bytes, Layout::Whole)
        }
        (SqlType::UniqueIdentifier, SqlValue::Guid(bytes)) => (guid_to_bytes_le(*bytes).to_vec(), Layout::Text),
        (ty, value) if ty.is_integer() => {
            let width = match ty {
                SqlType::Bit | SqlType::TinyInt => 1,
                SqlType::SmallInt => 2,
                SqlType::Int => 4,
                _ => 8,
            };
            last(value.as_i64()?.ok_or_else(invalid)?.to_be_bytes(), width)
        }
        _ => return Err(invalid()),
    })
}

pub(crate) fn to_binary(value: &SqlValue, source: &SqlType, target: &SqlType) -> Result<SqlValue, SqlError> {
    let (mut bytes, layout) = encode(value, source)?;
    let (width, fixed) = match target {
        SqlType::Binary(n) => (usize::from(*n), true),
        SqlType::VarBinary(Some(n)) => (usize::from(*n), false),
        _ => return Ok(SqlValue::Binary(bytes)),
    };
    if bytes.len() > width {
        match layout {
            Layout::Number => drop(bytes.drain(..bytes.len() - width)),
            Layout::Decimal | Layout::Text => bytes.truncate(width),
            Layout::Whole => return Err(SqlError::new(8152, 16, 17, "String or binary data would be truncated.")),
        }
    } else if fixed {
        let missing = width - bytes.len();
        match layout {
            Layout::Number | Layout::Decimal => drop(bytes.splice(..0, std::iter::repeat_n(0, missing))),
            Layout::Text | Layout::Whole => bytes.resize(width, 0),
        }
    }
    Ok(SqlValue::Binary(bytes))
}

/// The value of a decimal in its own scale.
pub(crate) fn decimal(bytes: &[u8]) -> Option<SqlDecimal> {
    let [precision, scale, 0, sign @ 0..=1, mantissa @ ..] = bytes else { return None };
    if !(1..=38).contains(precision) || scale > precision || mantissa.is_empty() || mantissa.len() > 16 {
        return None;
    }
    let mut wide = [0; 16];
    wide[..mantissa.len()].copy_from_slice(mantissa);
    let value = i128::try_from(u128::from_le_bytes(wide)).ok().filter(|v| *v < 10_i128.pow(u32::from(*precision)))?;
    Some(SqlDecimal { unscaled: if *sign == 1 { value } else { -value }, scale: *scale })
}

fn read_date(bytes: &[u8]) -> Option<NaiveDate> {
    // A binary(n) value can have zeros behind the date.
    let [a, b, c, rest @ ..] = bytes else { return None };
    let (a, b, c) = (*a, *b, *c);
    if rest.iter().any(|byte| *byte != 0) {
        return None;
    }
    day_zero().checked_add_signed(Duration::days(i64::from(u32::from_le_bytes([a, b, c, 0]))))
        .filter(|d| *d <= NaiveDate::from_ymd_opt(9999, 12, 31).unwrap_or_default())
}

/// The time and the bytes behind it.
fn read_time(bytes: &[u8]) -> Option<(NaiveTime, &[u8])> {
    let (scale @ 0..=7, rest) = bytes.split_first()? else { return None };
    let (units, rest) = rest.split_at_checked(time_width(*scale))?;
    let mut wide = [0; 8];
    wide[..units.len()].copy_from_slice(units);
    let units = u64::from_le_bytes(wide) * 10_u64.pow(u32::from(7 - scale));
    let seconds = u32::try_from(units / 10_000_000).ok()?;
    let nanos = u32::try_from(units % 10_000_000).ok()? * 100;
    Some((NaiveTime::from_num_seconds_from_midnight_opt(seconds, nanos)?, rest))
}

fn read_temporal(bytes: &[u8], target: &SqlType) -> Option<SqlValue> {
    if *target == SqlType::Date {
        return read_date(bytes).map(|d| SqlValue::DateTime2(d.and_time(NaiveTime::MIN)));
    }
    // CAST(0x AS binary) has only zeros, which is the first instant.
    if bytes.len() > 10 && bytes.iter().all(|byte| *byte == 0) {
        let first = NaiveDate::from_ymd_opt(1, 1, 1)?.and_time(NaiveTime::MIN);
        return Some(match target {
            SqlType::Time(_) => SqlValue::DateTime2(legacy_epoch().and_time(NaiveTime::MIN)),
            SqlType::DateTimeOffset(_) => SqlValue::DateTimeOffset { dt: first, offset_minutes: 0 },
            _ => SqlValue::DateTime2(first),
        });
    }
    let (time, rest) = read_time(bytes)?;
    match (target, rest) {
        (SqlType::Time(_), []) => Some(SqlValue::DateTime2(legacy_epoch().and_time(time))),
        (SqlType::DateTime2(_), date) => Some(SqlValue::DateTime2(read_date(date)?.and_time(time))),
        (SqlType::DateTimeOffset(_), [date @ .., low, high]) => {
            let offset_minutes = i16::from_le_bytes([*low, *high]);
            let utc = read_date(date)?.and_time(time);
            let dt = utc.checked_add_signed(Duration::minutes(i64::from(offset_minutes)))?;
            (offset_minutes.abs() <= 840).then_some(SqlValue::DateTimeOffset { dt, offset_minutes })
        }
        _ => None,
    }
}

fn read_legacy(bytes: &[u8], target: &SqlType) -> Option<NaiveDateTime> {
    // Only the last bytes count. A short value has zeros in front.
    let width = if *target == SqlType::DateTime { 8 } else { 4 };
    let tail = &bytes[bytes.len().saturating_sub(width)..];
    let mut wide = [0; 8];
    wide[8 - tail.len()..].copy_from_slice(tail);
    let [a, b, c, d, e, f, g, h] = wide;
    let (days, ms) = if *target == SqlType::DateTime {
        let ticks = i64::from(u32::from_be_bytes([e, f, g, h]));
        (i64::from(i32::from_be_bytes([a, b, c, d])), (ticks < TICKS_PER_DAY).then_some((ticks * 10 + 1) / 3)?)
    } else {
        let minutes = i64::from(u16::from_be_bytes([g, h]));
        (i64::from(u16::from_be_bytes([e, f])), (minutes < 1440).then_some(minutes * 60_000)?)
    };
    if !(-53_690..=2_958_463).contains(&days) {
        return None;
    }
    legacy_epoch().and_time(NaiveTime::MIN).checked_add_signed(Duration::days(days) + Duration::milliseconds(ms))
}

/// Read a value of a type that is not numeric.
pub(crate) fn from_binary(bytes: &[u8], target: &SqlType) -> Result<SqlValue, SqlError> {
    match target {
        SqlType::UniqueIdentifier => {
            let mut wide = [0; 16];
            let used = bytes.len().min(16);
            wide[..used].copy_from_slice(&bytes[..used]);
            Ok(SqlValue::Guid(guid_from_bytes_le(wide)))
        }
        SqlType::DateTime | SqlType::SmallDateTime => read_legacy(bytes, target).map(SqlValue::DateTime2)
            .ok_or_else(|| SqlError::new(210, 16, 1, "Conversion failed when converting datetime from binary/varbinary string.")),
        _ => read_temporal(bytes, target).ok_or_else(|| SqlError::new(
            241, 16, 1, "Conversion failed when converting date and/or time from character string.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(value: &SqlValue, source: &SqlType, target: &SqlType) -> String {
        let SqlValue::Binary(bytes) = to_binary(value, source, target).unwrap() else { panic!("not binary") };
        bytes.iter().map(|b| format!("{b:02X}")).collect()
    }

    #[test]
    fn numbers_use_the_layout_of_the_source_type() {
        let any = SqlType::VarBinary(None);
        assert_eq!(hex(&SqlValue::BigInt(70_000), &SqlType::Int, &SqlType::VarBinary(Some(2))), "1170");
        assert_eq!(hex(&SqlValue::BigInt(1), &SqlType::Int, &SqlType::Binary(6)), "000000000001");
        let d = |unscaled| SqlValue::Decimal(SqlDecimal { unscaled, scale: 1 });
        let ty = SqlType::Decimal { precision: 2, scale: 1 };
        assert_eq!(hex(&d(15), &ty, &any), "020100010F000000");
        assert_eq!(hex(&d(-15), &ty, &SqlType::Binary(10)), "0000020100000F000000");
        assert_eq!(hex(&d(15), &ty, &SqlType::VarBinary(Some(4))), "02010001");
    }

    #[test]
    fn temporal_values_round_trip() {
        let dt = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap().and_hms_milli_opt(12, 34, 56, 700).unwrap();
        for (ty, value, bytes) in [
            (SqlType::DateTime2(7), SqlValue::DateTime2(dt), "07C0E7EF766945460B"),
            (SqlType::DateTimeOffset(7), SqlValue::DateTimeOffset { dt, offset_minutes: 180 }, "07C0AFA2515045460BB400"),
            (SqlType::DateTime, SqlValue::DateTime2(dt), "0000B0EA00CF5A12"),
        ] {
            assert_eq!(hex(&value, &ty, &SqlType::VarBinary(None)), bytes);
            let SqlValue::Binary(raw) = to_binary(&value, &ty, &SqlType::VarBinary(None)).unwrap() else { panic!() };
            assert_eq!(from_binary(&raw, &ty).unwrap(), value);
        }
        assert_eq!(from_binary(&[1], &SqlType::DateTime2(7)).unwrap_err().number, 241);
        assert_eq!(from_binary(&[0x7F, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0], &SqlType::DateTime).unwrap_err().number, 210);
    }
}
