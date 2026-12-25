//! Conversion to numeric types, and from numbers to datetime, by source type.
//! The source type selects rounding, overflow checks and the error.

use chrono::{Duration, NaiveDate, NaiveDateTime, Timelike};

use crate::error::SqlError;
use crate::{SqlDecimal, SqlType, SqlValue};

const TICKS_PER_DAY: i64 = 25_920_000;

pub fn applies(source: &SqlType, target: &SqlType) -> bool {
    let legacy = |ty: &SqlType| matches!(ty, SqlType::DateTime | SqlType::SmallDateTime);
    let binary = |ty: &SqlType| matches!(ty, SqlType::Binary(_) | SqlType::VarBinary(_));
    if target.is_clr() {
        return is_text(source) || binary(source) || source == target;
    }
    if binary(target) {
        return source.is_clr() || source.is_numeric() || source.is_datetime() || *source == SqlType::UniqueIdentifier;
    }
    if binary(source) && (target.is_datetime() || *target == SqlType::UniqueIdentifier) {
        return true;
    }
    if target.is_numeric() {
        source.is_numeric() || legacy(source) || is_text(source)
            || matches!(source, SqlType::Binary(_) | SqlType::VarBinary(_))
    } else {
        legacy(target) && source.is_numeric()
    }
}

fn is_text(ty: &SqlType) -> bool {
    matches!(ty, SqlType::Char(_) | SqlType::VarChar(_) | SqlType::NChar(_) | SqlType::NVarChar(_))
}

fn is_money(ty: &SqlType) -> bool {
    matches!(ty, SqlType::Money | SqlType::SmallMoney)
}

/// Name of the source in messages. Fixed and variable widths share one name.
pub fn source_name(ty: &SqlType) -> &'static str {
    match ty {
        SqlType::Char(_) | SqlType::VarChar(_) => "varchar",
        SqlType::NChar(_) | SqlType::NVarChar(_) => "nvarchar",
        SqlType::Binary(_) | SqlType::VarBinary(_) => "varbinary",
        SqlType::Bit => "tinyint",
        SqlType::Decimal { .. } | SqlType::Numeric { .. } => "numeric",
        ty => ty.sql_server_name(),
    }
}

fn to_expression(target: &SqlType) -> SqlError {
    SqlError::new(8115, 16, 2, format!(
        "Arithmetic overflow error converting expression to data type {}.", target.sql_server_name()))
}

fn to_numeric(source: &SqlType, state: u8) -> SqlError {
    SqlError::new(8115, 16, state, format!(
        "Arithmetic overflow error converting {} to data type numeric.", source_name(source)))
}

fn value_overflow(target: &SqlType, state: u8, value: f64) -> SqlError {
    SqlError::new(232, 16, state, format!(
        "Arithmetic overflow error for type {}, value = {}.", target.sql_server_name(), printed_float(value)))
}

/// Seventeen significant digits, then zeros, with six decimals.
fn printed_float(value: f64) -> String {
    let scientific = format!("{:.16e}", value.abs());
    let (digits, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent = exponent.parse::<usize>().unwrap_or(0);
    if exponent < 16 {
        return format!("{value:.6}");
    }
    let digits: String = digits.chars().filter(char::is_ascii_digit).collect();
    let sign = if value < 0.0 { "-" } else { "" };
    format!("{sign}{digits:0<width$}.000000", width = exponent + 1)
}

enum Number {
    Integer(i64),
    Exact(SqlDecimal),
    Approximate(f64),
}

/// Convert a non-null value. `round_abort` is `SET NUMERIC_ROUNDABORT`.
pub fn convert(value: &SqlValue, source: &SqlType, target: &SqlType, round_abort: bool) -> Result<SqlValue, SqlError> {
    if value.is_null() {
        return Ok(SqlValue::Null);
    }
    if target.is_clr() || source.is_clr() {
        return crate::hierarchy::convert(value, source, target);
    }
    if matches!(target, SqlType::Binary(_) | SqlType::VarBinary(_)) {
        return crate::binary::to_binary(value, source, target);
    }
    if let SqlValue::String(text) = value {
        return from_text(text, source, target, round_abort);
    }
    if let SqlValue::Binary(bytes) = value {
        if !target.is_numeric() {
            return crate::binary::from_binary(bytes, target);
        }
        if matches!(target, SqlType::Decimal { .. } | SqlType::Numeric { .. }) {
            let number = crate::binary::decimal(bytes).ok_or_else(|| unreadable(source, target))?;
            return to_decimal(&Number::Exact(number), source, target, round_abort);
        }
        return from_binary(bytes, source, target);
    }
    let number = match value {
        SqlValue::Decimal(d) => Number::Exact(*d),
        SqlValue::Float(f) => Number::Approximate(*f),
        SqlValue::Real(f) => Number::Approximate(f64::from(*f)),
        SqlValue::DateTime2(dt) => {
            let ticks = datetime_ticks(*dt);
            if target.is_integer() && *target != SqlType::Bit {
                let days = (ticks + TICKS_PER_DAY / 2).div_euclid(TICKS_PER_DAY);
                return target.checked_integer(days).map_err(|_| to_expression(target));
            }
            #[allow(clippy::cast_precision_loss)]
            let days = ticks as f64 / TICKS_PER_DAY as f64;
            Number::Approximate(days)
        }
        other => Number::Integer(other.as_i64()?.ok_or_else(|| to_expression(target))?),
    };
    match target {
        SqlType::Bit => Ok(SqlValue::Bit(match number {
            Number::Integer(i) => i != 0,
            Number::Exact(d) => d.unscaled != 0,
            Number::Approximate(f) => f != 0.0,
        })),
        ty if ty.is_integer() => to_integer(&number, source, target),
        SqlType::Decimal { .. } | SqlType::Numeric { .. } => to_decimal(&number, source, target, round_abort),
        SqlType::Money | SqlType::SmallMoney => to_money(&number, source, target),
        SqlType::Float => Ok(SqlValue::Float(approximate(&number))),
        SqlType::Real => {
            let wide = approximate(&number);
            #[allow(clippy::cast_possible_truncation)]
            let single = wide as f32;
            if single.is_finite() { Ok(SqlValue::Real(single)) } else { Err(value_overflow(target, 2, wide)) }
        }
        SqlType::DateTime | SqlType::SmallDateTime => to_datetime(&number, target),
        _ => Err(SqlError::internal("Unsupported numeric conversion.")),
    }
}

fn approximate(number: &Number) -> f64 {
    match number {
        #[allow(clippy::cast_precision_loss)]
        Number::Integer(i) => *i as f64,
        Number::Exact(d) => d.to_string().parse().unwrap_or(f64::INFINITY),
        Number::Approximate(f) => *f,
    }
}

fn to_integer(number: &Number, source: &SqlType, target: &SqlType) -> Result<SqlValue, SqlError> {
    match number {
        Number::Integer(i) => target.checked_integer(*i),
        Number::Approximate(f) => {
            let state = match target {
                SqlType::TinyInt => 1,
                SqlType::SmallInt => 2,
                _ => 3,
            };
            #[allow(clippy::cast_possible_truncation)]
            let whole = (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(f).then(|| f.trunc() as i64);
            whole.and_then(|i| target.checked_integer(i).ok()).ok_or_else(|| {
                if *target == SqlType::BigInt { to_expression(target) } else { value_overflow(target, state, *f) }
            })
        }
        Number::Exact(d) if is_money(source) => {
            let units = d.rescale(4)?.unscaled;
            let whole = (units + units.signum() * 5_000) / 10_000;
            let value = i64::try_from(whole).map_err(|_| to_expression(target))?;
            target.checked_integer(value).map_err(|_| match (source, target) {
                (SqlType::Money, SqlType::TinyInt) => value_overflow(target, 11, approximate(number)),
                (SqlType::Money, SqlType::SmallInt) => small_overflow(target, 7, units),
                (SqlType::SmallMoney, SqlType::SmallInt) => small_overflow(target, 5, whole),
                (SqlType::Money, SqlType::Int) => insufficient(target, 1),
                _ => to_expression(target),
            })
        }
        Number::Exact(d) => {
            let whole = d.unscaled / 10_i128.pow(u32::from(d.scale));
            i64::try_from(whole).ok().and_then(|i| target.checked_integer(i).ok()).ok_or_else(|| to_expression(target))
        }
    }
}

fn small_overflow(target: &SqlType, state: u8, value: impl std::fmt::Display) -> SqlError {
    SqlError::new(220, 16, state, format!(
        "Arithmetic overflow error for data type {}, value = {value}.", target.sql_server_name()))
}

fn insufficient(target: &SqlType, state: u8) -> SqlError {
    SqlError::new(237, 16, state, format!(
        "There is insufficient result space to convert a money value to {}.", target.sql_server_name()))
}

/// Round the binary value itself, not its shortest decimal spelling.
fn exact_digits(value: f64, scale: u8) -> Option<SqlDecimal> {
    let text = format!("{:.*}", usize::from(scale) + 30, value.abs());
    let (whole, fraction) = text.split_once('.')?;
    let (kept, dropped) = fraction.split_at(usize::from(scale));
    let up = dropped.as_bytes().first().is_some_and(|d| *d >= b'5');
    let magnitude = format!("{whole}{kept}").parse::<i128>().ok()?.checked_add(i128::from(up))?;
    Some(SqlDecimal { unscaled: if value < 0.0 { -magnitude } else { magnitude }, scale })
}

fn to_decimal(number: &Number, source: &SqlType, target: &SqlType, round_abort: bool) -> Result<SqlValue, SqlError> {
    let state = if matches!(source, SqlType::Float | SqlType::Real) { 6 } else { 8 };
    let overflow = || to_numeric(source, state);
    let (_, scale) = target.precision_and_scale();
    let scale = u8::try_from(scale).map_err(|_| overflow())?;
    let exact = match number {
        Number::Integer(i) => SqlDecimal::from_i64(*i),
        Number::Exact(d) => *d,
        Number::Approximate(f) => exact_digits(*f, scale).ok_or_else(overflow)?,
    };
    checked(exact, target, round_abort, overflow)
}

fn checked(
    exact: SqlDecimal, target: &SqlType, round_abort: bool, overflow: impl Fn() -> SqlError,
) -> Result<SqlValue, SqlError> {
    let out = target.checked_decimal(exact).map_err(|_| overflow())?;
    if round_abort && out.scale < exact.scale
        && out.rescale(exact.scale).map_or(true, |d| d.unscaled != exact.unscaled)
    {
        return Err(SqlError::new(8115, 16, 8, "Arithmetic overflow error converting expression to data type numeric."));
    }
    Ok(SqlValue::Decimal(out))
}

fn to_money(number: &Number, source: &SqlType, target: &SqlType) -> Result<SqlValue, SqlError> {
    let small = *target == SqlType::SmallMoney;
    let (exact, error): (Option<SqlDecimal>, SqlError) = match number {
        Number::Integer(i) if small && *source != SqlType::BigInt =>
            (Some(SqlDecimal::from_i64(*i)), small_overflow(target, 3, i)),
        Number::Integer(i) => (Some(SqlDecimal::from_i64(*i)), to_expression(target)),
        Number::Exact(d) if is_money(source) => (Some(*d), insufficient(target, 3)),
        Number::Exact(d) => (Some(*d), SqlError::new(8115, 16, 4, format!(
            "Arithmetic overflow error converting numeric to data type {}.", target.sql_server_name()))),
        Number::Approximate(f) if matches!(source, SqlType::Float | SqlType::Real) =>
            (SqlDecimal::parse(&f.to_string()).ok(), value_overflow(target, 2, *f)),
        Number::Approximate(f) => (exact_digits(*f, 4), to_expression(target)),
    };
    exact.and_then(|d| target.checked_decimal(d).ok()).map(SqlValue::Decimal).ok_or(error)
}

fn epoch() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(1900, 1, 1).and_then(|d| d.and_hms_opt(0, 0, 0)).unwrap_or_default()
}

/// Ticks of 1/300 second since 1900-01-01.
pub(crate) fn datetime_ticks(value: NaiveDateTime) -> i64 {
    let ms = (value - epoch()).num_milliseconds();
    (ms * 3 + 5).div_euclid(10)
}

/// The instant of a datetime rounded to the seven digits of datetime2.
pub fn datetime_instant(value: NaiveDateTime) -> NaiveDateTime {
    let units = (datetime_tick(value).nanosecond() + 50) / 100;
    value.with_nanosecond(units * 100).unwrap_or(value)
}

/// A datetime counts ticks of 1/300 second. Its three printed digits round.
pub fn datetime_tick(value: NaiveDateTime) -> NaiveDateTime {
    let ticks = (u64::from(value.nanosecond() / 1_000_000) * 3 + 5) / 10;
    value.with_nanosecond(u32::try_from(ticks * 10_000_000 / 3).unwrap_or(0)).unwrap_or(value)
}

fn to_datetime(number: &Number, target: &SqlType) -> Result<SqlValue, SqlError> {
    let overflow = || to_expression(target);
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let ticks = match number {
        Number::Integer(i) => i.checked_mul(TICKS_PER_DAY).ok_or_else(overflow)?,
        number => {
            let ticks = (approximate(number) * TICKS_PER_DAY as f64).round();
            if ticks.abs() > 1e15 {
                return Err(overflow());
            }
            ticks as i64
        }
    };
    let ms = ticks.checked_mul(10).ok_or_else(overflow)?;
    let ms = (ms + 1).div_euclid(3);
    let value = Duration::try_milliseconds(ms).and_then(|d| epoch().checked_add_signed(d)).ok_or_else(overflow)?;
    let rounded = if *target == SqlType::DateTime {
        crate::temporal::round_sql_datetime(value)
    } else {
        crate::temporal::round_smalldatetime(value)
    };
    rounded.map(SqlValue::DateTime2).map_err(|_| overflow())
}

/// The sum or difference of two values of type `target`, which counts ticks
/// of 1/300 second or minutes.
pub fn legacy_sum(a: NaiveDateTime, b: NaiveDateTime, subtract: bool, target: &SqlType) -> Result<NaiveDateTime, SqlError> {
    let (a, b) = (datetime_ticks(a), datetime_ticks(b));
    let ms = ((if subtract { a - b } else { a + b }) * 10 + 1).div_euclid(3);
    let value = Duration::try_milliseconds(ms).and_then(|d| epoch().checked_add_signed(d)).ok_or_else(|| to_expression(target))?;
    if *target == SqlType::DateTime {
        crate::temporal::round_sql_datetime(value)
    } else {
        crate::temporal::round_smalldatetime(value)
    }.map_err(|_| to_expression(target))
}

fn from_binary(bytes: &[u8], source: &SqlType, target: &SqlType) -> Result<SqlValue, SqlError> {
    let mut padded = [0u8; 8];
    let take = bytes.len().min(8);
    padded[8 - take..].copy_from_slice(&bytes[bytes.len() - take..]);
    let bits = i64::from_be_bytes(padded);
    // The low bits of the target width count. Short inputs zero-extend.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    match target {
        SqlType::Bit => Ok(SqlValue::Bit(bits as u8 != 0)),
        SqlType::TinyInt => Ok(SqlValue::TinyInt(bits as u8)),
        SqlType::SmallInt => Ok(SqlValue::SmallInt(bits as i16)),
        SqlType::Int => Ok(SqlValue::Int(bits as i32)),
        SqlType::BigInt => Ok(SqlValue::BigInt(bits)),
        SqlType::Money => Ok(SqlValue::Decimal(SqlDecimal { unscaled: i128::from(bits), scale: 4 })),
        SqlType::SmallMoney => Ok(SqlValue::Decimal(SqlDecimal { unscaled: i128::from(bits as i32), scale: 4 })),
        _ => Err(unreadable(source, target)),
    }
}

fn unreadable(source: &SqlType, target: &SqlType) -> SqlError {
    let target = if target.is_decimal() && !is_money(target) { "numeric" } else { target.sql_server_name() };
    SqlError::new(8114, 16, 5, format!("Error converting data type {} to {target}.", source_name(source)))
}

fn from_text(text: &str, source: &SqlType, target: &SqlType, round_abort: bool) -> Result<SqlValue, SqlError> {
    let unicode = matches!(source, SqlType::NChar(_) | SqlType::NVarChar(_));
    match target {
        SqlType::Bit => crate::value::text_to_bit(text).map(SqlValue::Bit).ok_or_else(|| SqlError::new(245, 16, 1, format!(
            "Conversion failed when converting the {} value '{text}' to data type bit.", source_name(source)))),
        ty if ty.is_integer() => ty.parse_integer_text_from(text, unicode).and_then(|i| ty.checked_integer(i)),
        SqlType::Money | SqlType::SmallMoney =>
            SqlDecimal::parse_money(text, *target == SqlType::SmallMoney).map(SqlValue::Decimal),
        SqlType::Decimal { .. } | SqlType::Numeric { .. } => decimal_text(text, source, target, round_abort),
        _ => match SqlValue::String(text.to_owned()).coerce_numeric(target) {
            Err(e) if e.number == 245 => Err(unreadable(source, target)),
            other => other,
        },
    }
}

/// Fixed-point text has no exponent. Digits beyond the scale only round.
fn decimal_text(text: &str, source: &SqlType, target: &SqlType, round_abort: bool) -> Result<SqlValue, SqlError> {
    let invalid = || unreadable(source, target);
    let trimmed = text.trim();
    let unsigned = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed).trim_start();
    let (whole, fraction) = unsigned.split_once('.').unwrap_or((unsigned, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if whole.len() + fraction.len() == 0 || !digits(whole) || !digits(fraction) {
        return Err(invalid());
    }
    let whole = whole.trim_start_matches('0');
    if whole.len() > 38 {
        return Err(to_numeric(source, 6));
    }
    // Keep one digit more than i128 needs for rounding at any scale.
    let fraction = &fraction[..fraction.len().min(38 - whole.len())];
    let magnitude = format!("0{whole}{fraction}").parse::<i128>().map_err(|_| to_numeric(source, 6))?;
    let scale = u8::try_from(fraction.len()).map_err(|_| invalid())?;
    let exact = SqlDecimal { unscaled: if trimmed.starts_with('-') { -magnitude } else { magnitude }, scale };
    checked(exact, target, round_abort, || to_numeric(source, 8))
}

/// Text shaped like a date fails with a range error instead of a syntax error.
pub fn looks_like_date(text: &str) -> bool {
    let text = text.trim();
    let (date, time) = text.split_once([' ', 'T']).unwrap_or((text, ""));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let parts: Vec<&str> = date.split(['-', '/', '.']).collect();
    let dated = match parts.as_slice() {
        [compact] => digits(compact) && matches!(compact.len(), 6 | 8),
        [a, b, c] => [a, b, c].iter().all(|p| digits(p) && p.len() <= 4),
        _ => false,
    };
    let end = time.len().saturating_sub(2);
    let time = match time.get(end..) {
        Some(m) if m.eq_ignore_ascii_case("AM") || m.eq_ignore_ascii_case("PM") => &time[..end],
        _ => time,
    };
    dated && time.bytes().all(|b| b.is_ascii_digit() || matches!(b, b':' | b'.' | b' '))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(value: SqlValue, source: SqlType, target: SqlType) -> Result<String, (i32, u8)> {
        convert(&value, &source, &target, false).map(|v| v.to_display_string()).map_err(|e| (e.number, e.state))
    }

    #[test]
    fn floats_round_their_binary_value() {
        let one = SqlType::Decimal { precision: 5, scale: 1 };
        assert_eq!(number(SqlValue::Float(1.15), SqlType::Float, one.clone()).unwrap(), "1.1");
        assert_eq!(number(SqlValue::Float(-2.25), SqlType::Float, one).unwrap(), "-2.3");
        assert_eq!(printed_float(1e39), "999999999999999940000000000000000000000.000000");
    }

    #[test]
    fn the_source_type_selects_the_error() {
        let money = |v: i128| SqlValue::Decimal(SqlDecimal { unscaled: v, scale: 4 });
        assert_eq!(number(money(15_000), SqlType::Money, SqlType::Int).unwrap(), "2");
        assert_eq!(number(money(10_000_000), SqlType::Money, SqlType::TinyInt), Err((232, 11)));
        assert_eq!(number(money(10_000_000), SqlType::SmallMoney, SqlType::TinyInt), Err((8115, 2)));
        assert_eq!(number(SqlValue::Float(1e10), SqlType::Float, SqlType::Int), Err((232, 3)));
        assert_eq!(number(SqlValue::String("1e2".into()), SqlType::VarChar(None),
            SqlType::Decimal { precision: 5, scale: 2 }), Err((8114, 5)));
    }

    #[test]
    fn datetimes_count_days_in_ticks() {
        let noon = NaiveDate::from_ymd_opt(1900, 1, 2).unwrap().and_hms_opt(12, 0, 0).unwrap();
        assert_eq!(number(SqlValue::DateTime2(noon), SqlType::DateTime, SqlType::Int).unwrap(), "2");
        let three = NaiveDate::from_ymd_opt(2024, 1, 1).unwrap().and_hms_milli_opt(0, 0, 0, 3).unwrap();
        assert_eq!(datetime_instant(three).nanosecond(), 3_333_300);
        let value = convert(&SqlValue::Float(45_418.123_456), &SqlType::Float, &SqlType::DateTime, false).unwrap();
        assert_eq!(value.to_display_string(), "2024-05-08 02:57:46.600");
    }
}
