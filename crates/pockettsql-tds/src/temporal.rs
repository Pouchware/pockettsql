//! Scale determines both the time unit and the byte width of TDS temporal values.
use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use pockettsql_types::{SqlError, SqlType, SqlValue};

fn invalid() -> SqlError {
    SqlError::syntax("Invalid TDS temporal value or scale.", 1)
}

pub(crate) fn width(scale: u8) -> Result<u8, SqlError> {
    match scale {
        0..=2 => Ok(3),
        3..=4 => Ok(4),
        5..=7 => Ok(5),
        _ => Err(invalid()),
    }
}

fn check(dt: NaiveDateTime, offset: i16) -> Result<(), SqlError> {
    if !(-840..=840).contains(&offset)
        || !(1..=9999).contains(&dt.year())
        || !dt
            .checked_sub_signed(Duration::minutes(i64::from(offset)))
            .is_some_and(|utc| (1..=9999).contains(&utc.year()))
    {
        return Err(invalid());
    }
    Ok(())
}

pub(crate) fn legacy_type(width: u8) -> Result<SqlType, SqlError> {
    match width {
        4 => Ok(SqlType::SmallDateTime),
        8 => Ok(SqlType::DateTime),
        _ => Err(invalid()),
    }
}

fn epoch() -> NaiveDate {
    NaiveDate::from_ymd_opt(1900, 1, 1).unwrap()
}

fn decode_legacy(ty: &SqlType, bytes: &[u8]) -> Result<SqlValue, SqlError> {
    let (days, millis) = match (ty, bytes) {
        (SqlType::SmallDateTime, [a, b, c, d]) => {
            let minutes = u16::from_le_bytes([*c, *d]);
            if minutes >= 1440 {
                return Err(invalid());
            }
            (
                i64::from(u16::from_le_bytes([*a, *b])),
                i64::from(minutes) * 60_000,
            )
        }
        (SqlType::DateTime, [a, b, c, d, e, f, g, h]) => {
            let ticks = u32::from_le_bytes([*e, *f, *g, *h]);
            if ticks >= 86_400 * 300 {
                return Err(invalid());
            }
            (
                i64::from(i32::from_le_bytes([*a, *b, *c, *d])),
                (i64::from(ticks) * 1000 + 150) / 300,
            )
        }
        _ => return Err(invalid()),
    };
    let date = epoch()
        .checked_add_signed(Duration::days(days))
        .filter(|d| (1753..=9999).contains(&d.year()))
        .ok_or_else(invalid)?;
    Ok(SqlValue::DateTime2(
        date.and_time(NaiveTime::MIN) + Duration::milliseconds(millis),
    ))
}

fn encode_legacy(
    buf: &mut Vec<u8>,
    ty: &SqlType,
    dt: NaiveDateTime,
    variant: bool,
) -> Result<(), SqlError> {
    use pockettsql_types::temporal::{round_smalldatetime, round_sql_datetime};
    let small = *ty == SqlType::SmallDateTime;
    let rounded = if small {
        round_smalldatetime(dt)
    } else {
        round_sql_datetime(dt)
    }
    .map_err(|_| {
        SqlError::conversion_failed(
            &dt.to_string(),
            if small { "smalldatetime" } else { "datetime" },
        )
    })?;
    let days = (rounded.date() - epoch()).num_days();
    let secs = rounded.time().num_seconds_from_midnight();
    if small {
        let days = u16::try_from(days).map_err(|_| invalid())?;
        let minutes = u16::try_from(secs / 60).map_err(|_| invalid())?;
        if !variant {
            buf.push(4);
        }
        buf.extend_from_slice(&days.to_le_bytes());
        buf.extend_from_slice(&minutes.to_le_bytes());
    } else {
        let days = i32::try_from(days).map_err(|_| invalid())?;
        let ticks = secs * 300 + (rounded.nanosecond() / 1_000_000 * 300 + 500) / 1000;
        if !variant {
            buf.push(8);
        }
        buf.extend_from_slice(&days.to_le_bytes());
        buf.extend_from_slice(&ticks.to_le_bytes());
    }
    Ok(())
}

/// Interpretation of the date and time fields in a DATETIMEOFFSET payload.
#[derive(Clone, Copy)]
pub enum OffsetBasis {
    Utc,
    Local,
}

pub(crate) fn decode(ty: &SqlType, bytes: &[u8]) -> Result<SqlValue, SqlError> {
    decode_temporal_payload(ty, bytes, OffsetBasis::Utc)
}

/// Decode a temporal scalar without its length prefix. The scale in `ty`
/// describes the payload units, which can differ from the target column.
pub fn decode_temporal_payload(
    ty: &SqlType,
    bytes: &[u8],
    basis: OffsetBasis,
) -> Result<SqlValue, SqlError> {
    let (n, scale, suffix) = match *ty {
        SqlType::DateTime | SqlType::SmallDateTime => return decode_legacy(ty, bytes),
        SqlType::Date => (0, 0, 3),
        SqlType::Time(s) => (width(s)?, s, 0),
        SqlType::DateTime2(s) => (width(s)?, s, 3),
        SqlType::DateTimeOffset(s) => (width(s)?, s, 5),
        _ => return Err(invalid()),
    };
    if bytes.len() != usize::from(n + suffix) {
        return Err(invalid());
    }
    let (time, tail) = bytes.split_at(usize::from(n));
    let mut raw = [0; 8];
    raw[..time.len()].copy_from_slice(time);
    let ticks = u64::from_le_bytes(raw);
    let unit = 10u64.pow(scale.into());
    if ticks >= 86_400 * unit {
        return Err(invalid());
    }
    let t = NaiveTime::from_num_seconds_from_midnight_opt(
        (ticks / unit) as u32,
        ((ticks % unit) * (1_000_000_000 / unit)) as u32,
    )
    .ok_or_else(invalid)?;
    if suffix == 0 {
        return Ok(SqlValue::DateTime2(
            NaiveDate::from_ymd_opt(1900, 1, 1).unwrap().and_time(t),
        ));
    }
    let days = u32::from_le_bytes([tail[0], tail[1], tail[2], 0]);
    let date = NaiveDate::from_ymd_opt(1, 1, 1)
        .unwrap()
        .checked_add_days(chrono::Days::new(days.into()))
        .filter(|d| d.year() <= 9999)
        .ok_or_else(invalid)?;
    if n == 0 {
        return Ok(SqlValue::Date(date));
    }
    let dt = date.and_time(t);
    if suffix == 3 {
        return Ok(SqlValue::DateTime2(dt));
    }
    let offset_minutes = i16::from_le_bytes([tail[3], tail[4]]);
    let dt = match basis {
        OffsetBasis::Utc => dt
            .checked_add_signed(Duration::minutes(i64::from(offset_minutes)))
            .ok_or_else(invalid)?,
        OffsetBasis::Local => dt,
    };
    check(dt, offset_minutes)?;
    Ok(SqlValue::DateTimeOffset { dt, offset_minutes })
}

pub(crate) fn encode(
    buf: &mut Vec<u8>,
    ty: &SqlType,
    dt: NaiveDateTime,
    offset: i16,
    variant: bool,
) -> Result<(), SqlError> {
    let (scale, suffix) = match *ty {
        SqlType::Time(s) => (s, 0),
        SqlType::DateTime2(s) => (s, 3),
        SqlType::DateTimeOffset(s) => (s, 5),
        SqlType::DateTime | SqlType::SmallDateTime => return encode_legacy(buf, ty, dt, variant),
        _ => return Err(invalid()),
    };
    let n = width(scale)?;
    let units = 10u64.pow(scale.into());
    let quantum = 1_000_000_000 / units;
    let mut ticks = u64::from(dt.time().num_seconds_from_midnight()) * units
        + (u64::from(dt.nanosecond()) + quantum / 2) / quantum;
    let mut date = dt.date();
    if ticks >= 86_400 * units {
        ticks = 0;
        if suffix != 0 {
            date = date.succ_opt().ok_or_else(invalid)?;
        }
    }
    if suffix != 0 {
        let rounded =
            date.and_hms_opt(0, 0, 0).unwrap() + Duration::seconds((ticks / units) as i64);
        check(rounded, offset)?;
        if suffix == 5 {
            let utc = rounded
                .checked_sub_signed(Duration::minutes(i64::from(offset)))
                .ok_or_else(invalid)?;
            date = utc.date();
            ticks = u64::from(utc.time().num_seconds_from_midnight()) * units + ticks % units;
        }
    }
    if !variant {
        buf.push(n + suffix);
    }
    buf.extend_from_slice(&ticks.to_le_bytes()[..usize::from(n)]);
    if suffix != 0 {
        let days = date.num_days_from_ce() - 1;
        buf.extend_from_slice(&days.to_le_bytes()[..3]);
    }
    if suffix == 5 {
        buf.extend_from_slice(&offset.to_le_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::{parse_tds_type_info, read_tds_type_value};
    use crate::tokens::{write_type_info, write_type_value};

    #[test]
    fn legacy_wire_units_survive_fixed_and_nullable_rpc() {
        for (id, ty, bytes, expected) in [
            (
                0x3D,
                SqlType::DateTime,
                vec![255, 255, 255, 255, 2, 0, 0, 0],
                NaiveDate::from_ymd_opt(1899, 12, 31)
                    .unwrap()
                    .and_hms_milli_opt(0, 0, 0, 7)
                    .unwrap(),
            ),
            (
                0x3A,
                SqlType::SmallDateTime,
                vec![255, 255, 159, 5],
                NaiveDate::from_ymd_opt(2079, 6, 6)
                    .unwrap()
                    .and_hms_opt(23, 59, 0)
                    .unwrap(),
            ),
        ] {
            let fixed = parse_tds_type_info(&[id], &mut 0).unwrap();
            let value = SqlValue::DateTime2(expected);
            assert_eq!(read_tds_type_value(&bytes, &mut 0, &fixed).unwrap(), value);
            let mut info = vec![];
            write_type_info(&mut info, &ty);
            let wire = parse_tds_type_info(&info, &mut 0).unwrap();
            assert_eq!(wire.sql_type, ty);
            let mut row = vec![];
            write_type_value(&mut row, &ty, &value).unwrap();
            assert_eq!(&row[1..], bytes);
            assert_eq!(read_tds_type_value(&row, &mut 0, &wire).unwrap(), value);
            assert!(read_tds_type_value(&[1, 0], &mut 0, &wire).is_err());
        }
        assert!(decode(&SqlType::DateTime, &[0, 0, 0, 128, 0, 0, 0, 0]).is_err());
        assert!(decode(&SqlType::SmallDateTime, &[0, 0, 160, 5]).is_err());
    }

    #[test]
    fn scaled_temporal_rows_and_rpc_agree() {
        for scale in 0..=7 {
            let n = [3, 3, 3, 4, 4, 5, 5, 5][usize::from(scale)];
            for (ty, suffix) in [
                (SqlType::Time(scale), 0),
                (SqlType::DateTime2(scale), 3),
                (SqlType::DateTimeOffset(scale), 5),
            ] {
                let mut info = vec![];
                write_type_info(&mut info, &ty);
                let wire = parse_tds_type_info(&info, &mut 0).unwrap();
                assert_eq!(wire.sql_type, ty);
                let dt = NaiveDate::from_ymd_opt(2024, 2, 29)
                    .unwrap()
                    .and_hms_nano_opt(23, 59, 59, 999_999_999)
                    .unwrap();
                let mut buf = vec![];
                let value = if suffix == 5 {
                    SqlValue::DateTimeOffset {
                        dt,
                        offset_minutes: 345,
                    }
                } else {
                    SqlValue::DateTime2(dt)
                };
                write_type_value(&mut buf, &ty, &value).unwrap();
                assert_eq!(buf[0], n + suffix);
                let next = NaiveDate::from_ymd_opt(2024, 3, 1)
                    .unwrap()
                    .and_time(NaiveTime::MIN);
                let expected = match suffix {
                    0 => SqlValue::DateTime2(
                        NaiveDate::from_ymd_opt(1900, 1, 1)
                            .unwrap()
                            .and_time(NaiveTime::MIN),
                    ),
                    3 => SqlValue::DateTime2(next),
                    _ => SqlValue::DateTimeOffset {
                        dt: next,
                        offset_minutes: 345,
                    },
                };
                assert_eq!(read_tds_type_value(&buf, &mut 0, &wire).unwrap(), expected);
                buf[0] -= 1;
                assert!(read_tds_type_value(&buf, &mut 0, &wire).is_err());
            }
        }
    }

    #[test]
    fn reject_invalid_scales_ticks_dates_and_offsets() {
        assert!(parse_tds_type_info(&[0x2a, 8], &mut 0).is_err());
        assert!(decode(&SqlType::Time(0), &86_400u32.to_le_bytes()[..3]).is_err());
        assert!(decode(&SqlType::Date, &[255; 3]).is_err());
        let mut raw = [0u8; 8];
        raw[6..].copy_from_slice(&(-1i16).to_le_bytes());
        assert!(decode(&SqlType::DateTimeOffset(0), &raw).is_err());
        raw[6..].copy_from_slice(&841i16.to_le_bytes());
        assert!(decode(&SqlType::DateTimeOffset(0), &raw).is_err());
    }
}
