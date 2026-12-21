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

/// Canonical storage and literal spelling, preserving up to seven fractional digits.
/// The stored text of datetime2, datetime and smalldatetime. The form does not
/// depend on the scale, because SQLite compares and orders the text.
pub fn format_timestamp(dt: NaiveDateTime) -> String {
    let nanos = dt.and_utc().timestamp_subsec_nanos();
    if nanos.is_multiple_of(1_000_000) {
        dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
    } else {
        let frac7 = format!("{:07}", nanos / 100);
        let trimmed = frac7.trim_end_matches('0');
        format!("{}.{}", dt.format("%Y-%m-%d %H:%M:%S"), trimmed)
    }
}
