use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Timelike, Weekday};
use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value, ValueRef};

use crate::functions::{parse_datetime_any, parse_datetime_with_dateformat};

#[derive(Debug, Clone, Copy)]
pub struct TimeZoneSpec {
    pub name: &'static str,
    pub base_offset_minutes: i16,
    pub current_utc_offset: &'static str,
    pub dst_rule: DstRule,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DstRule {
    None,
    Us,
    Eu,
    AusEastern,
}

pub const WINDOWS_TIME_ZONES: &[TimeZoneSpec] = &[
    TimeZoneSpec { name: "UTC", base_offset_minutes: 0, current_utc_offset: "+00:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Turkey Standard Time", base_offset_minutes: 180, current_utc_offset: "+03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "GMT Standard Time", base_offset_minutes: 0, current_utc_offset: "+00:00", dst_rule: DstRule::Eu },
    TimeZoneSpec { name: "W. Europe Standard Time", base_offset_minutes: 60, current_utc_offset: "+01:00", dst_rule: DstRule::Eu },
    TimeZoneSpec { name: "Central Europe Standard Time", base_offset_minutes: 60, current_utc_offset: "+01:00", dst_rule: DstRule::Eu },
    TimeZoneSpec { name: "Romance Standard Time", base_offset_minutes: 60, current_utc_offset: "+01:00", dst_rule: DstRule::Eu },
    TimeZoneSpec { name: "FLE Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::Eu },
    TimeZoneSpec { name: "GTB Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::Eu },
    TimeZoneSpec { name: "Eastern Standard Time", base_offset_minutes: -300, current_utc_offset: "-05:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Central Standard Time", base_offset_minutes: -360, current_utc_offset: "-06:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Mountain Standard Time", base_offset_minutes: -420, current_utc_offset: "-07:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Pacific Standard Time", base_offset_minutes: -480, current_utc_offset: "-08:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "E. South America Standard Time", base_offset_minutes: -180, current_utc_offset: "-03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Russian Standard Time", base_offset_minutes: 180, current_utc_offset: "+03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Arabian Standard Time", base_offset_minutes: 240, current_utc_offset: "+04:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "India Standard Time", base_offset_minutes: 330, current_utc_offset: "+05:30", dst_rule: DstRule::None },
    TimeZoneSpec { name: "China Standard Time", base_offset_minutes: 480, current_utc_offset: "+08:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Singapore Standard Time", base_offset_minutes: 480, current_utc_offset: "+08:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Tokyo Standard Time", base_offset_minutes: 540, current_utc_offset: "+09:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "AUS Eastern Standard Time", base_offset_minutes: 600, current_utc_offset: "+10:00", dst_rule: DstRule::AusEastern },
    TimeZoneSpec { name: "Central Asia Standard Time", base_offset_minutes: 360, current_utc_offset: "+06:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Iran Standard Time", base_offset_minutes: 210, current_utc_offset: "+03:30", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Middle East Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::Eu },
    TimeZoneSpec { name: "Azerbaijan Standard Time", base_offset_minutes: 240, current_utc_offset: "+04:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Caucasus Standard Time", base_offset_minutes: 240, current_utc_offset: "+04:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Georgian Standard Time", base_offset_minutes: 240, current_utc_offset: "+04:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "West Asia Standard Time", base_offset_minutes: 300, current_utc_offset: "+05:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "E. Europe Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::Eu },
    TimeZoneSpec { name: "Central European Standard Time", base_offset_minutes: 60, current_utc_offset: "+01:00", dst_rule: DstRule::Eu },
    TimeZoneSpec { name: "Arab Standard Time", base_offset_minutes: 180, current_utc_offset: "+03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Egypt Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Jordan Standard Time", base_offset_minutes: 180, current_utc_offset: "+03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Syria Standard Time", base_offset_minutes: 180, current_utc_offset: "+03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Pakistan Standard Time", base_offset_minutes: 300, current_utc_offset: "+05:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Israel Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::Eu },
    TimeZoneSpec { name: "South Africa Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "US Eastern Standard Time", base_offset_minutes: -300, current_utc_offset: "-05:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Afghanistan Standard Time", base_offset_minutes: 270, current_utc_offset: "+04:30", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Alaskan Standard Time", base_offset_minutes: -540, current_utc_offset: "-09:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Aleutian Standard Time", base_offset_minutes: -600, current_utc_offset: "-10:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Altai Standard Time", base_offset_minutes: 420, current_utc_offset: "+07:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Arabic Standard Time", base_offset_minutes: 180, current_utc_offset: "+03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Argentina Standard Time", base_offset_minutes: -180, current_utc_offset: "-03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Astrakhan Standard Time", base_offset_minutes: 240, current_utc_offset: "+04:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Atlantic Standard Time", base_offset_minutes: -240, current_utc_offset: "-04:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "AUS Central Standard Time", base_offset_minutes: 570, current_utc_offset: "+09:30", dst_rule: DstRule::None },
    TimeZoneSpec { name: "AUS Central W. Standard Time", base_offset_minutes: 525, current_utc_offset: "+08:45", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Azores Standard Time", base_offset_minutes: -60, current_utc_offset: "-01:00", dst_rule: DstRule::Eu },
    TimeZoneSpec { name: "Bahia Standard Time", base_offset_minutes: -180, current_utc_offset: "-03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Bangladesh Standard Time", base_offset_minutes: 360, current_utc_offset: "+06:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Belarus Standard Time", base_offset_minutes: 180, current_utc_offset: "+03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Bougainville Standard Time", base_offset_minutes: 660, current_utc_offset: "+11:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Canada Central Standard Time", base_offset_minutes: -360, current_utc_offset: "-06:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Cape Verde Standard Time", base_offset_minutes: -60, current_utc_offset: "-01:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Cen. Australia Standard Time", base_offset_minutes: 570, current_utc_offset: "+09:30", dst_rule: DstRule::AusEastern },
    TimeZoneSpec { name: "Central America Standard Time", base_offset_minutes: -360, current_utc_offset: "-06:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Central Brazilian Standard Time", base_offset_minutes: -240, current_utc_offset: "-04:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Central Pacific Standard Time", base_offset_minutes: 660, current_utc_offset: "+11:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Central Standard Time (Mexico)", base_offset_minutes: -360, current_utc_offset: "-06:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Chatham Islands Standard Time", base_offset_minutes: 765, current_utc_offset: "+12:45", dst_rule: DstRule::AusEastern },
    TimeZoneSpec { name: "Cuba Standard Time", base_offset_minutes: -300, current_utc_offset: "-05:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Dateline Standard Time", base_offset_minutes: -720, current_utc_offset: "-12:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "E. Africa Standard Time", base_offset_minutes: 180, current_utc_offset: "+03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "E. Australia Standard Time", base_offset_minutes: 600, current_utc_offset: "+10:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Easter Island Standard Time", base_offset_minutes: -360, current_utc_offset: "-06:00", dst_rule: DstRule::AusEastern },
    TimeZoneSpec { name: "Eastern Standard Time (Mexico)", base_offset_minutes: -300, current_utc_offset: "-05:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Ekaterinburg Standard Time", base_offset_minutes: 300, current_utc_offset: "+05:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Fiji Standard Time", base_offset_minutes: 720, current_utc_offset: "+12:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Greenland Standard Time", base_offset_minutes: -120, current_utc_offset: "-02:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Greenwich Standard Time", base_offset_minutes: 0, current_utc_offset: "+00:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Haiti Standard Time", base_offset_minutes: -300, current_utc_offset: "-05:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Hawaiian Standard Time", base_offset_minutes: -600, current_utc_offset: "-10:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Kaliningrad Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Kamchatka Standard Time", base_offset_minutes: 720, current_utc_offset: "+12:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Korea Standard Time", base_offset_minutes: 540, current_utc_offset: "+09:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Libya Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Line Islands Standard Time", base_offset_minutes: 840, current_utc_offset: "+14:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Lord Howe Standard Time", base_offset_minutes: 630, current_utc_offset: "+10:30", dst_rule: DstRule::AusEastern },
    TimeZoneSpec { name: "Magadan Standard Time", base_offset_minutes: 660, current_utc_offset: "+11:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Magallanes Standard Time", base_offset_minutes: -180, current_utc_offset: "-03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Marquesas Standard Time", base_offset_minutes: -570, current_utc_offset: "-09:30", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Mauritius Standard Time", base_offset_minutes: 240, current_utc_offset: "+04:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Mid-Atlantic Standard Time", base_offset_minutes: -120, current_utc_offset: "-02:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Montevideo Standard Time", base_offset_minutes: -180, current_utc_offset: "-03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Morocco Standard Time", base_offset_minutes: 60, current_utc_offset: "+01:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Mountain Standard Time (Mexico)", base_offset_minutes: -360, current_utc_offset: "-06:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Myanmar Standard Time", base_offset_minutes: 390, current_utc_offset: "+06:30", dst_rule: DstRule::None },
    TimeZoneSpec { name: "N. Central Asia Standard Time", base_offset_minutes: 420, current_utc_offset: "+07:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Namibia Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Nepal Standard Time", base_offset_minutes: 345, current_utc_offset: "+05:45", dst_rule: DstRule::None },
    TimeZoneSpec { name: "New Zealand Standard Time", base_offset_minutes: 720, current_utc_offset: "+12:00", dst_rule: DstRule::AusEastern },
    TimeZoneSpec { name: "Newfoundland Standard Time", base_offset_minutes: -210, current_utc_offset: "-03:30", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Norfolk Standard Time", base_offset_minutes: 660, current_utc_offset: "+11:00", dst_rule: DstRule::AusEastern },
    TimeZoneSpec { name: "North Asia East Standard Time", base_offset_minutes: 480, current_utc_offset: "+08:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "North Asia Standard Time", base_offset_minutes: 420, current_utc_offset: "+07:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "North Korea Standard Time", base_offset_minutes: 540, current_utc_offset: "+09:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Omsk Standard Time", base_offset_minutes: 360, current_utc_offset: "+06:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Pacific SA Standard Time", base_offset_minutes: -240, current_utc_offset: "-04:00", dst_rule: DstRule::AusEastern },
    TimeZoneSpec { name: "Pacific Standard Time (Mexico)", base_offset_minutes: -480, current_utc_offset: "-08:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Paraguay Standard Time", base_offset_minutes: -240, current_utc_offset: "-04:00", dst_rule: DstRule::AusEastern },
    TimeZoneSpec { name: "Qyzylorda Standard Time", base_offset_minutes: 300, current_utc_offset: "+05:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Russia Time Zone 3", base_offset_minutes: 240, current_utc_offset: "+04:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Russia Time Zone 10", base_offset_minutes: 660, current_utc_offset: "+11:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Russia Time Zone 11", base_offset_minutes: 720, current_utc_offset: "+12:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "SA Eastern Standard Time", base_offset_minutes: -180, current_utc_offset: "-03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "SA Pacific Standard Time", base_offset_minutes: -300, current_utc_offset: "-05:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "SA Western Standard Time", base_offset_minutes: -240, current_utc_offset: "-04:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Saint Pierre Standard Time", base_offset_minutes: -180, current_utc_offset: "-03:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Sakhalin Standard Time", base_offset_minutes: 660, current_utc_offset: "+11:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Samoa Standard Time", base_offset_minutes: 780, current_utc_offset: "+13:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Sao Tome Standard Time", base_offset_minutes: 0, current_utc_offset: "+00:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Saratov Standard Time", base_offset_minutes: 240, current_utc_offset: "+04:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "SE Asia Standard Time", base_offset_minutes: 420, current_utc_offset: "+07:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "South Sudan Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Sri Lanka Standard Time", base_offset_minutes: 330, current_utc_offset: "+05:30", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Sudan Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Taipei Standard Time", base_offset_minutes: 480, current_utc_offset: "+08:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Tasmania Standard Time", base_offset_minutes: 600, current_utc_offset: "+10:00", dst_rule: DstRule::AusEastern },
    TimeZoneSpec { name: "Tocantins Standard Time", base_offset_minutes: -180, current_utc_offset: "-03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Tomsk Standard Time", base_offset_minutes: 420, current_utc_offset: "+07:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Tonga Standard Time", base_offset_minutes: 780, current_utc_offset: "+13:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Transbaikal Standard Time", base_offset_minutes: 540, current_utc_offset: "+09:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Turks And Caicos Standard Time", base_offset_minutes: -300, current_utc_offset: "-05:00", dst_rule: DstRule::Us },
    TimeZoneSpec { name: "Ulaanbaatar Standard Time", base_offset_minutes: 480, current_utc_offset: "+08:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "US Mountain Standard Time", base_offset_minutes: -420, current_utc_offset: "-07:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "UTC+12", base_offset_minutes: 720, current_utc_offset: "+12:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "UTC+13", base_offset_minutes: 780, current_utc_offset: "+13:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "UTC-02", base_offset_minutes: -120, current_utc_offset: "-02:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "UTC-08", base_offset_minutes: -480, current_utc_offset: "-08:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "UTC-09", base_offset_minutes: -540, current_utc_offset: "-09:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "UTC-11", base_offset_minutes: -660, current_utc_offset: "-11:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Venezuela Standard Time", base_offset_minutes: -240, current_utc_offset: "-04:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Vladivostok Standard Time", base_offset_minutes: 600, current_utc_offset: "+10:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Volgograd Standard Time", base_offset_minutes: 180, current_utc_offset: "+03:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "W. Australia Standard Time", base_offset_minutes: 480, current_utc_offset: "+08:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "W. Central Africa Standard Time", base_offset_minutes: 60, current_utc_offset: "+01:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "W. Mongolia Standard Time", base_offset_minutes: 420, current_utc_offset: "+07:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "West Bank Standard Time", base_offset_minutes: 120, current_utc_offset: "+02:00", dst_rule: DstRule::Eu },
    TimeZoneSpec { name: "West Pacific Standard Time", base_offset_minutes: 600, current_utc_offset: "+10:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Yakutsk Standard Time", base_offset_minutes: 540, current_utc_offset: "+09:00", dst_rule: DstRule::None },
    TimeZoneSpec { name: "Yukon Standard Time", base_offset_minutes: -420, current_utc_offset: "-07:00", dst_rule: DstRule::None },
];

pub fn lookup_windows_tz(name: &str) -> Option<&'static TimeZoneSpec> {
    WINDOWS_TIME_ZONES
        .iter()
        .find(|tz| tz.name.eq_ignore_ascii_case(name))
}

fn nth_weekday_of_month(year: i32, month: u32, wd: Weekday, nth: i32) -> NaiveDate {
    if nth > 0 {
        let first = NaiveDate::from_ymd_opt(year, month, 1).unwrap();
        let diff = (wd.num_days_from_monday() as i32 - first.weekday().num_days_from_monday() as i32 + 7) % 7;
        first + Duration::days((diff + (nth - 1) * 7) as i64)
    } else {
        let next_m = if month == 12 {
            NaiveDate::from_ymd_opt(year + 1, 1, 1).unwrap()
        } else {
            NaiveDate::from_ymd_opt(year, month + 1, 1).unwrap()
        };
        let last = next_m - Duration::days(1);
        let diff = (last.weekday().num_days_from_monday() as i32 - wd.num_days_from_monday() as i32 + 7) % 7;
        last - Duration::days(diff as i64)
    }
}

pub fn effective_tz_offset_minutes(spec: &TimeZoneSpec, utc_dt: NaiveDateTime) -> i16 {
    let year = utc_dt.year();
    let in_dst = match spec.dst_rule {
        DstRule::None => false,
        DstRule::Us => {
            // 2nd Sunday of March 02:00 local -> 1st Sunday of November 02:00 local
            let start = nth_weekday_of_month(year, 3, Weekday::Sun, 2)
                .and_hms_opt(2, 0, 0)
                .unwrap()
                - Duration::minutes(spec.base_offset_minutes as i64);
            let end = nth_weekday_of_month(year, 11, Weekday::Sun, 1)
                .and_hms_opt(2, 0, 0)
                .unwrap()
                - Duration::minutes((spec.base_offset_minutes + 60) as i64);
            utc_dt >= start && utc_dt < end
        }
        DstRule::Eu => {
            // Last Sunday of March 01:00 UTC -> Last Sunday of October 01:00 UTC
            let start = nth_weekday_of_month(year, 3, Weekday::Sun, -1)
                .and_hms_opt(1, 0, 0)
                .unwrap();
            let end = nth_weekday_of_month(year, 10, Weekday::Sun, -1)
                .and_hms_opt(1, 0, 0)
                .unwrap();
            utc_dt >= start && utc_dt < end
        }
        DstRule::AusEastern => {
            // 1st Sunday of October 02:00 -> 1st Sunday of April 03:00
            let apr_end = nth_weekday_of_month(year, 4, Weekday::Sun, 1)
                .and_hms_opt(3, 0, 0)
                .unwrap()
                - Duration::minutes((spec.base_offset_minutes + 60) as i64);
            let oct_start = nth_weekday_of_month(year, 10, Weekday::Sun, 1)
                .and_hms_opt(2, 0, 0)
                .unwrap()
                - Duration::minutes(spec.base_offset_minutes as i64);
            utc_dt < apr_end || utc_dt >= oct_start
        }
    };
    spec.base_offset_minutes + if in_dst { 60 } else { 0 }
}

pub fn parse_offset_spec(raw: &str) -> Option<i16> {
    let t = raw.trim();
    if t.eq_ignore_ascii_case("Z") {
        return Some(0);
    }
    if let Ok(mins) = t.parse::<i16>() {
        return Some(mins.clamp(-840, 840));
    }
    let (sign, rest) = if let Some(r) = t.strip_prefix('+') {
        (1i16, r)
    } else {
        let r = t.strip_prefix('-')?;
        (-1i16, r)
    };
    let mut parts = rest.split(':');
    let hh: i16 = parts.next()?.trim().parse().ok()?;
    let mm: i16 = parts.next()?.trim().parse().ok()?;
    if hh > 14 || mm >= 60 {
        return None;
    }
    Some(sign * (hh * 60 + mm))
}

/// `2024-01-05+02:00` needs no time, but both digits of the hour.
pub(crate) fn is_iso_date(text: &str) -> bool {
    text.len() == 10 && text.bytes().enumerate().all(|(at, b)| if matches!(at, 4 | 7) { b == b'-' } else { b.is_ascii_digit() })
}

pub fn split_trailing_tz_offset(raw: &str) -> Option<(&str, i16)> {
    let t = raw.trim();
    let bytes = t.as_bytes();
    let len = bytes.len();
    let start_scan = len.saturating_sub(6);
    for pos in (start_scan..len).rev() {
        let sign = match bytes[pos] {
            b'+' => 1i16,
            b'-' => -1i16,
            _ => continue,
        };
        if pos == 0 || !t.is_char_boundary(pos) {
            return None;
        }
        let prefix = t[..pos].trim_end();
        if prefix.is_empty() || (!bytes[pos - 1].is_ascii_whitespace() && !prefix.contains(':') && !(is_iso_date(prefix) && len - pos == 6)) {
            return None;
        }
        let tail = &t[pos + 1..];
        let (hh_s, mm_s) = tail.split_once(':')?;
        if hh_s.is_empty()
            || hh_s.len() > 2
            || mm_s.is_empty()
            || mm_s.len() > 2
            || !hh_s.bytes().all(|b| b.is_ascii_digit())
            || !mm_s.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let hh: i16 = hh_s.parse().ok()?;
        let mm: i16 = mm_s.parse().ok()?;
        if hh > 14 || mm >= 60 || (hh == 14 && mm > 0) {
            return None;
        }
        return Some((prefix, sign * (hh * 60 + mm)));
    }
    None
}

pub fn parse_datetimeoffset_any(raw: &str) -> Option<(NaiveDateTime, i16)> {
    let t = raw.trim();
    if let Some(stripped) = t.strip_suffix('Z').or_else(|| t.strip_suffix('z')) {
        let dt = parse_datetime_with_dateformat(stripped.trim(), "mdy")?;
        return Some((dt, 0));
    }
    if let Some((prefix, off)) = split_trailing_tz_offset(t) {
        let dt = parse_datetime_with_dateformat(prefix, "mdy")?;
        return Some((dt, off));
    }
    let dt = parse_datetime_with_dateformat(t, "mdy")?;
    Some((dt, 0))
}

pub fn round_dt_to_scale(dt: NaiveDateTime, scale: u32) -> NaiveDateTime {
    let s = scale.min(7);
    let ns = dt.time().nanosecond() as u64;
    let base = dt
        .date()
        .and_hms_opt(dt.time().hour(), dt.time().minute(), dt.time().second())
        .unwrap_or(dt);
    if s == 0 {
        return if ns >= 500_000_000 {
            base.checked_add_signed(Duration::seconds(1))
                .filter(|n| n.date().year() <= 9999)
                .unwrap_or(base)
        } else {
            base
        };
    }
    let step_ns = 10_u64.pow(9 - s);
    let max_ticks = 10_u64.pow(s);
    let ticks = (ns + step_ns / 2) / step_ns;
    if ticks >= max_ticks {
        if let Some(next) = base
            .checked_add_signed(Duration::seconds(1))
            .filter(|n| n.date().year() <= 9999)
        {
            return next;
        }
        let clamped_ns = ((max_ticks - 1) * step_ns) as u32;
        dt.date()
            .and_hms_nano_opt(dt.time().hour(), dt.time().minute(), dt.time().second(), clamped_ns)
            .unwrap_or(base)
    } else {
        let new_ns = (ticks * step_ns) as u32;
        dt.date()
            .and_hms_nano_opt(dt.time().hour(), dt.time().minute(), dt.time().second(), new_ns)
            .unwrap_or(dt)
    }
}

pub fn format_subsec_fraction(dt: NaiveDateTime, scale: u32) -> (NaiveDateTime, String) {
    let s = scale.min(7);
    let rounded = round_dt_to_scale(dt, s);
    if s == 0 {
        return (rounded, String::new());
    }
    let step_ns = 10_u64.pow(9 - s);
    let ticks = (rounded.time().nanosecond() as u64) / step_ns;
    (rounded, format!(".{:0width$}", ticks, width = s as usize))
}

/// Three digits are the usual form. More of them appear only if they say more.
pub fn format_datetimeoffset(dt: NaiveDateTime, offset_minutes: i16) -> String {
    let format = if dt.nanosecond().is_multiple_of(1_000_000) { "%Y-%m-%d %H:%M:%S%.3f" } else { "%Y-%m-%d %H:%M:%S%.9f" };
    let sign = if offset_minutes >= 0 { '+' } else { '-' };
    let abs = offset_minutes.abs();
    format!(
        "{} {}{:02}:{:02}",
        dt.format(format),
        sign,
        abs / 60,
        abs % 60
    )
}

pub fn format_datetimeoffset_with_scale(
    dt: NaiveDateTime,
    offset_minutes: i16,
    scale: u32,
) -> String {
    let (rounded, frac) = format_subsec_fraction(dt, scale);
    let sign = if offset_minutes >= 0 { '+' } else { '-' };
    let abs = offset_minutes.abs();
    format!(
        "{}{} {}{:02}:{:02}",
        rounded.format("%Y-%m-%d %H:%M:%S"),
        frac,
        sign,
        abs / 60,
        abs % 60
    )
}

fn value_str(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Blob(_) => String::new(),
    }
}

/// The offset that SWITCHOFFSET and TODATETIMEOFFSET take: minutes, or text such
/// as `+05:30`. The state of an error is one higher for minutes.
fn given_offset(raw: ValueRef<'_>, function: &str, state: u8) -> rusqlite::Result<i16> {
    let offset = match raw {
        ValueRef::Integer(minutes) => i16::try_from(minutes).ok().filter(|m| (-840..=840).contains(m)),
        other => {
            let text = value_str(other);
            let text = text.trim_end();
            if text.len() == 6 && text.starts_with(['+', '-']) { parse_offset_spec(text).filter(|m| (-840..=840).contains(m)) } else { None }
        }
    };
    offset.ok_or_else(|| crate::functions::tsql_udf_err(9812, 16, state + u8::from(matches!(raw, ValueRef::Integer(_))),
        format!("The timezone provided to builtin function {function} is invalid.")))
}

fn check_range(times: [NaiveDateTime; 2], raw: ValueRef<'_>, function: &str, state: u8) -> rusqlite::Result<()> {
    if times.iter().all(|dt| (1..=9999).contains(&dt.year())) {
        return Ok(());
    }
    Err(crate::functions::tsql_udf_err(9813, 16, state + u8::from(matches!(raw, ValueRef::Integer(_))), format!(
        "The timezone provided to builtin function {function} would cause the datetimeoffset to overflow the range of valid date range in either UTC or local time.")))
}

pub fn register_timezone_udfs(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "tsql_at_time_zone",
        3,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let v_raw = ctx.get_raw(0);
            let tz_raw = ctx.get_raw(1);
            if matches!(v_raw, ValueRef::Null) || matches!(tz_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let s = value_str(v_raw);
            let tz_name = value_str(tz_raw);
            let is_dto = ctx.get::<i64>(2).unwrap_or(0) != 0;

            let spec = lookup_windows_tz(&tz_name).ok_or_else(|| {
                crate::functions::tsql_udf_err(9820, 16, 1,
                    format!("The time zone parameter '{tz_name}' provided to AT TIME ZONE clause is invalid."))
            })?;

            if is_dto {
                let (local_dt, src_off) = parse_datetimeoffset_any(&s).ok_or_else(|| {
                    rusqlite::Error::UserFunctionError(format!("Invalid datetimeoffset '{s}'").into())
                })?;
                let utc_dt = local_dt - Duration::minutes(src_off as i64);
                let tgt_off = effective_tz_offset_minutes(spec, utc_dt);
                let tgt_local = utc_dt + Duration::minutes(tgt_off as i64);
                Ok(Value::Text(format_datetimeoffset(tgt_local, tgt_off)))
            } else {
                let wall_dt = parse_datetime_any(&s).ok_or_else(|| {
                    rusqlite::Error::UserFunctionError(format!("Invalid datetime '{s}'").into())
                })?;
                let base = spec.base_offset_minutes;
                // A time that occurs twice is the first one. A time that the
                // clock skips moves on to the summer time.
                let (local, off) = [base + 60, base].into_iter()
                    .find(|off| effective_tz_offset_minutes(spec, wall_dt - Duration::minutes((*off).into())) == *off)
                    .map_or((wall_dt + Duration::minutes(60), base + 60), |off| (wall_dt, off));
                Ok(Value::Text(format_datetimeoffset(local, off)))
            }
        },
    )?;

    conn.create_scalar_function(
        "tsql_switchoffset",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let v_raw = ctx.get_raw(0);
            let off_raw = ctx.get_raw(1);
            if matches!(v_raw, ValueRef::Null) || matches!(off_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let s = value_str(v_raw);
            let (local_dt, src_off) = parse_datetimeoffset_any(&s).ok_or_else(|| {
                rusqlite::Error::UserFunctionError(format!("Invalid datetimeoffset '{s}'").into())
            })?;
            let new_off = given_offset(off_raw, "switchoffset", 0)?;
            let utc_dt = local_dt - Duration::minutes(src_off as i64);
            let new_local = utc_dt + Duration::minutes(new_off as i64);
            check_range([utc_dt, new_local], off_raw, "switchoffset", 0)?;
            Ok(Value::Text(format_datetimeoffset_with_scale(new_local, new_off, 7)))
        },
    )?;

    conn.create_scalar_function(
        "tsql_todatetimeoffset",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let v_raw = ctx.get_raw(0);
            let off_raw = ctx.get_raw(1);
            if matches!(v_raw, ValueRef::Null) || matches!(off_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let s = value_str(v_raw);
            let (dt, _) = parse_datetimeoffset_any(&s).ok_or_else(|| {
                rusqlite::Error::UserFunctionError(format!("Invalid datetime '{s}'").into())
            })?;
            let off = given_offset(off_raw, "todatetimeoffset", 2)?;
            check_range([dt, dt - Duration::minutes(off.into())], off_raw, "todatetimeoffset", 2)?;
            Ok(Value::Text(format_datetimeoffset_with_scale(dt, off, 7)))
        },
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_datetimeoffset_any_handles_multibyte_utf8_safely() {
        assert!(parse_datetimeoffset_any("محرم 2000").is_none());
        assert!(parse_datetimeoffset_any("2020-05-10 12:34:56 +03:00").is_some());
    }
}
