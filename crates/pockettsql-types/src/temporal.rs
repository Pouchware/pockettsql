use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Timelike};

pub fn round_sql_datetime(dt: NaiveDateTime) -> Result<NaiveDateTime, &'static str> {
    if !(1753..=9999).contains(&dt.date().year()) {
        return Err(
            "TSQL_ERR_242_16_3:The conversion of a varchar data type to a datetime data type resulted in an out-of-range value.",
        );
    }
    let ns = dt.time().nanosecond() as u64;
    let ms = (ns + 500_000) / 1_000_000;
    let ticks = (ms * 300 + 500) / 1000;
    let base = dt
        .date()
        .and_hms_opt(dt.time().hour(), dt.time().minute(), dt.time().second())
        .unwrap_or(dt);
    let out = if ticks >= 300 {
        base.checked_add_signed(Duration::seconds(1)).ok_or(
            "TSQL_ERR_242_16_3:The conversion of a varchar data type to a datetime data type resulted in an out-of-range value.",
        )?
    } else {
        let rounded_ms = ((ticks * 1000 + 150) / 300) as u32;
        dt.date()
            .and_hms_milli_opt(
                dt.time().hour(),
                dt.time().minute(),
                dt.time().second(),
                rounded_ms,
            )
            .unwrap_or(base)
    };
    if !(1753..=9999).contains(&out.date().year()) {
        return Err(
            "TSQL_ERR_242_16_3:The conversion of a varchar data type to a datetime data type resulted in an out-of-range value.",
        );
    }
    Ok(out)
}

pub fn round_smalldatetime(dt: NaiveDateTime) -> Result<NaiveDateTime, &'static str> {
    let base = dt
        .date()
        .and_hms_opt(dt.time().hour(), dt.time().minute(), 0)
        .unwrap_or(dt);
    let sec = dt.time().second();
    let ms = dt.time().nanosecond() / 1_000_000;
    let out = if sec > 29 || (sec == 29 && ms >= 999) {
        base.checked_add_signed(Duration::minutes(1)).ok_or(
            "TSQL_ERR_242_16_3:The conversion of a varchar data type to a smalldatetime data type resulted in an out-of-range value.",
        )?
    } else {
        base
    };
    let min_dt = NaiveDate::from_ymd_opt(1900, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    let max_dt = NaiveDate::from_ymd_opt(2079, 6, 6)
        .unwrap()
        .and_hms_opt(23, 59, 0)
        .unwrap();
    if out < min_dt || out > max_dt {
        return Err(
            "TSQL_ERR_242_16_3:The conversion of a varchar data type to a smalldatetime data type resulted in an out-of-range value.",
        );
    }
    Ok(out)
}

fn push_digits(out: &mut String, value: u32, width: usize) {
    let mut digits = [b'0'; 9];
    let mut rest = value;
    for slot in digits[..width].iter_mut().rev() {
        *slot = b'0' + u8::try_from(rest % 10).unwrap_or(0);
        rest /= 10;
    }
    out.push_str(std::str::from_utf8(&digits[..width]).unwrap_or_default());
}

fn push_date(out: &mut String, date: NaiveDate) {
    match u32::try_from(date.year()) {
        Ok(year) if year <= 9999 => push_digits(out, year, 4),
        _ => out.push_str(&date.format("%Y").to_string()),
    }
    out.push('-');
    push_digits(out, date.month(), 2);
    out.push('-');
    push_digits(out, date.day(), 2);
}

fn push_seconds(out: &mut String, dt: NaiveDateTime) {
    push_date(out, dt.date());
    out.push(' ');
    push_digits(out, dt.hour(), 2);
    out.push(':');
    push_digits(out, dt.minute(), 2);
    out.push(':');
    push_digits(out, dt.second() + dt.nanosecond() / 1_000_000_000, 2);
}

/// `%Y-%m-%d`. The formatter of chrono reads its pattern for every value.
pub fn date_text(date: NaiveDate) -> String {
    let mut out = String::with_capacity(10);
    push_date(&mut out, date);
    out
}

/// `%Y-%m-%d %H:%M:%S`
pub fn seconds_text(dt: NaiveDateTime) -> String {
    let mut out = String::with_capacity(28);
    push_seconds(&mut out, dt);
    out
}

/// `%Y-%m-%d %H:%M:%S%.3f`
pub fn milliseconds_text(dt: NaiveDateTime) -> String {
    let mut out = String::with_capacity(23);
    push_seconds(&mut out, dt);
    out.push('.');
    push_digits(&mut out, dt.nanosecond() % 1_000_000_000 / 1_000_000, 3);
    out
}

/// Read `yyyy-mm-dd` and `yyyy-mm-dd hh:mm:ss[.fffffffff]`, the forms that
/// tables store. The flag says whether it is only a date.
pub fn read_stored(text: &[u8]) -> Option<(NaiveDateTime, bool)> {
    fn number(digits: &[u8]) -> Option<u32> {
        digits.iter().try_fold(0u32, |n, b| b.is_ascii_digit().then(|| n * 10 + u32::from(b - b'0')))
    }
    let (date, time) = text.split_at_checked(10)?;
    let [y1, y2, y3, y4, b'-', m1, m2, b'-', d1, d2] = *date else { return None };
    let year = number(&[y1, y2, y3, y4]).filter(|year| *year > 0)?;
    let date = NaiveDate::from_ymd_opt(i32::try_from(year).ok()?, number(&[m1, m2])?, number(&[d1, d2])?)?;
    if time.is_empty() {
        return Some((date.and_time(chrono::NaiveTime::MIN), true));
    }
    let (clock, fraction) = time.split_at_checked(9)?;
    let [b' ', h1, h2, b':', n1, n2, b':', s1, s2] = *clock else { return None };
    let nanos = match fraction {
        [] => 0,
        [b'.', digits @ ..] if (1..=9).contains(&digits.len()) =>
            number(digits)? * 10u32.pow(9 - u32::try_from(digits.len()).ok()?),
        _ => return None,
    };
    // Second 60 is no leap second here, so chrono refuses it.
    Some((date.and_hms_nano_opt(number(&[h1, h2])?, number(&[n1, n2])?, number(&[s1, s2])?, nanos)?, false))
}

/// Canonical storage and literal spelling, preserving up to seven fractional digits.
/// The stored text of datetime2, datetime and smalldatetime. The form does not
/// depend on the scale, because SQLite compares and orders the text.
pub fn format_timestamp(dt: NaiveDateTime) -> String {
    let nanos = dt.and_utc().timestamp_subsec_nanos();
    if nanos.is_multiple_of(1_000_000) {
        milliseconds_text(dt)
    } else {
        let frac7 = format!("{:07}", nanos / 100);
        let trimmed = frac7.trim_end_matches('0');
        format!("{}.{}", seconds_text(dt), trimmed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_texts_are_those_of_chrono() {
        let mut state = 7u64;
        let mut next = |limit: u64| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % limit
        };
        let check = |dt: NaiveDateTime| {
            assert_eq!(date_text(dt.date()), dt.format("%Y-%m-%d").to_string());
            assert_eq!(seconds_text(dt), dt.format("%Y-%m-%d %H:%M:%S").to_string());
            assert_eq!(milliseconds_text(dt), dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string());
            if (1..=9999).contains(&dt.year()) && dt.nanosecond() < 1_000_000_000 {
                assert_eq!(read_stored(dt.format("%Y-%m-%d %H:%M:%S%.9f").to_string().as_bytes()), Some((dt, false)));
                assert_eq!(read_stored(date_text(dt.date()).as_bytes()), Some((dt.date().and_time(chrono::NaiveTime::MIN), true)));
            }
        };
        for _ in 0..20_000 {
            let date = NaiveDate::from_num_days_from_ce_opt(next(3_700_000) as i32 - 10_000).unwrap();
            check(date.and_hms_nano_opt(next(24) as u32, next(60) as u32, next(60) as u32, next(1_000_000_000) as u32).unwrap());
        }
        check(NaiveDate::from_ymd_opt(2016, 12, 31).unwrap().and_hms_nano_opt(23, 59, 59, 1_500_000_000).unwrap());
    }

    #[test]
    fn only_the_stored_forms_are_read() {
        for text in ["", "2024-1-01", "2024/01/01", "0000-01-01", "2024-02-30", "2024-01-01T00:00:00", "2024-01-01 00:00", "2024-01-01 00:00:60",
            "2024-01-01 24:00:00", "2024-01-01 00:00:00.", "2024-01-01 00:00:00.0000000000", "2024-01-01 00:00:00 +05:00", "2024-01-01 ", "2024-01-0\u{e9}"] {
            assert_eq!(read_stored(text.as_bytes()), None, "{text}");
        }
    }
}
