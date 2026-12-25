//! Conversion of typed values to character data. SQL Server picks the format
//! from the source type and the style, so a canonical storage string cannot
//! stand in for the converted value.
use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike};

use crate::{SqlDecimal, SqlError, SqlType, SqlValue};

/// CAST and implicit conversions name no style. Their default differs from an
/// explicit style 0 for the types introduced with SQL Server 2008.
pub const NO_STYLE: i64 = i64::MIN;

impl SqlType {
    /// Types whose character form is not their canonical storage string.
    pub fn renders_as_text(&self) -> bool {
        self.is_numeric() || self.is_datetime() || self.is_clr() || *self == Self::UniqueIdentifier
    }
}

/// The form shared by FOR XML and FOR JSON: style 126, with `Z` for UTC.
pub fn serialized(value: &SqlValue, source: &SqlType) -> Result<String, SqlError> {
    let utc = matches!(value, SqlValue::DateTimeOffset { offset_minutes: 0, .. });
    convert(value, source, if utc { 127 } else { 126 }, &SqlType::NVarChar(None))
}

/// Convert `value` of type `source` to the character type `target`.
pub fn convert(value: &SqlValue, source: &SqlType, style: i64, target: &SqlType) -> Result<String, SqlError> {
    let unicode = matches!(target, SqlType::NChar(_) | SqlType::NVarChar(_) | SqlType::NText);
    if source.is_clr() {
        return crate::hierarchy::convert(value, source, target).map(|text| text.to_display_string());
    }
    let mut text = render(value, source, style, unicode)?;
    let (width, fixed) = match target {
        SqlType::Char(n) | SqlType::NChar(n) => (usize::from(*n), true),
        SqlType::VarChar(Some(n)) | SqlType::NVarChar(Some(n)) => (usize::from(*n), false),
        _ => return Ok(text),
    };
    let mut used = if unicode { text.encode_utf16().count() } else { text.chars().count() };
    if used > width {
        if !source.is_datetime() {
            text = overflow(value, source, unicode)?;
            used = text.len();
        } else {
            text = text.chars().take(width).collect();
        }
    }
    if fixed {
        let padding = " ".repeat(width.saturating_sub(used));
        // Money stands at the right end.
        let at = if matches!(source, SqlType::Money | SqlType::SmallMoney) { 0 } else { text.len() };
        text.insert_str(at, &padding);
    }
    Ok(text)
}

// Only the narrow integers have a marker for insufficient space. Every other
// type raises its own error instead of returning a shortened number.
fn overflow(value: &SqlValue, source: &SqlType, unicode: bool) -> Result<String, SqlError> {
    let name = if unicode { "nvarchar" } else { "varchar" };
    let expression = || SqlError::new(8115, 16, 2,
        format!("Arithmetic overflow error converting expression to data type {name}."));
    Err(match source {
        SqlType::Money | SqlType::SmallMoney => SqlError::new(
            if *source == SqlType::Money { 234 } else { 292 }, 16, 2,
            format!("There is insufficient result space to convert a {} value to {name}.", source.sql_server_name())),
        _ if unicode => expression(),
        SqlType::Bit | SqlType::TinyInt | SqlType::SmallInt | SqlType::Int => return Ok("*".into()),
        SqlType::Decimal { .. } | SqlType::Numeric { .. } => SqlError::new(8115, 16, 5,
            "Arithmetic overflow error converting numeric to data type varchar."),
        SqlType::Float | SqlType::Real => SqlError::new(232, 16, 2,
            format!("Arithmetic overflow error for type varchar, value = {:.6}.", float(value).unwrap_or(0.0))),
        SqlType::UniqueIdentifier => SqlError::new(8170, 16, 2,
            "Insufficient result space to convert uniqueidentifier value to char."),
        _ => expression(),
    })
}

fn float(value: &SqlValue) -> Option<f64> {
    match value {
        SqlValue::Float(f) => Some(*f),
        SqlValue::Real(f) => Some(f64::from(*f)),
        _ => None,
    }
}

fn render(value: &SqlValue, source: &SqlType, style: i64, unicode: bool) -> Result<String, SqlError> {
    if let Some(f) = float(value) {
        return Ok(float_text(f, matches!(source, SqlType::Real), style));
    }
    if let (SqlType::Money | SqlType::SmallMoney, SqlValue::Decimal(d)) = (source, value) {
        return money_text(*d, style);
    }
    let (dt, offset) = match value {
        SqlValue::Date(d) if source.is_datetime() => (d.and_time(chrono::NaiveTime::MIN), None),
        SqlValue::DateTime2(dt) => (*dt, None),
        // TIME has no value variant of its own and is carried as text.
        SqlValue::String(s) if matches!(source, SqlType::Time(_)) => {
            let time = chrono::NaiveTime::parse_from_str(s.trim(), "%H:%M:%S%.f")
                .or_else(|_| chrono::NaiveTime::parse_from_str(s.trim(), "%H:%M"))
                .map_err(|_| SqlError::internal("Invalid time storage value."))?;
            (NaiveDate::default().and_time(time), None)
        }
        SqlValue::DateTimeOffset { dt, offset_minutes } => (*dt, Some(*offset_minutes)),
        _ => return Ok(value.to_display_string()),
    };
    temporal_text(dt, offset, source, style, unicode)
}

/// C `%g`-style output with the three-digit exponent used by SQL Server.
fn float_text(f: f64, single: bool, style: i64) -> String {
    let digits = match style {
        1 => 8,
        2 => 16,
        3 => 17,
        126 if single => 8,
        126 => 16,
        _ => 0,
    };
    if digits > 0 {
        return c_exponent(&rounded(f, digits));
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0" } else { "0" }.into();
    }
    let scientific = rounded(f, 6);
    let exponent: i32 = scientific.split_once('e').and_then(|(_, e)| e.parse().ok()).unwrap_or(0);
    let trim = |s: &str| if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_owned() } else { s.to_owned() };
    if (-4..6).contains(&exponent) {
        // Six digits identify this number, so its text has no other rounding.
        let decimals = usize::try_from(5 - exponent).unwrap_or(0);
        trim(&format!("{:.decimals$}", scientific.parse::<f64>().unwrap_or(f)))
    } else {
        let (mantissa, _) = scientific.split_once('e').unwrap_or((&scientific, ""));
        c_exponent(&format!("{}e{exponent}", trim(mantissa)))
    }
}

/// Scientific notation with a number of digits. The server takes 17 digits first
/// and then rounds half away from zero.
fn rounded(f: f64, digits: usize) -> String {
    let exact = format!("{f:.16e}");
    let Some((mantissa, exponent)) = exact.split_once('e').filter(|_| digits < 17) else { return exact };
    let (sign, mantissa) = mantissa.strip_prefix('-').map_or(("", mantissa), |m| ("-", m));
    let all: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let (kept, rest) = all.split_at(digits);
    let mut value: u64 = kept.parse().unwrap_or(0);
    let mut exponent: i32 = exponent.parse().unwrap_or(0);
    if rest.starts_with(['5', '6', '7', '8', '9']) {
        value += 1;
    }
    let mut text = format!("{value:0digits$}");
    if text.len() > digits {
        text.pop();
        exponent += 1;
    }
    let (first, others) = text.split_at(1);
    let point = if others.is_empty() { "" } else { "." };
    format!("{sign}{first}{point}{others}e{exponent}")
}

fn c_exponent(text: &str) -> String {
    let Some((mantissa, exponent)) = text.split_once('e') else { return text.to_owned() };
    let (sign, digits) = exponent.strip_prefix('-').map_or(('+', exponent), |d| ('-', d));
    format!("{mantissa}e{sign}{digits:0>3}")
}

fn money_text(value: SqlDecimal, style: i64) -> Result<String, SqlError> {
    if matches!(style, 2 | 126) {
        return Ok(value.rescale(4)?.to_string());
    }
    let mut text = value.rescale(2)?.to_string();
    // An amount that rounds to zero keeps its sign.
    if text == "0.00" && value.to_string().starts_with('-') {
        text.insert(0, '-');
    }
    if matches!(style, 0 | NO_STYLE) {
        return Ok(text);
    }
    let (sign, digits) = text.strip_prefix('-').map_or(("", text.as_str()), |d| ("-", d));
    let (whole, cents) = digits.split_once('.').unwrap_or((digits, "00"));
    let mut out = String::from(sign);
    for (i, ch) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    Ok(format!("{out}.{cents}"))
}

fn temporal_text(
    dt: NaiveDateTime, offset: Option<i16>, source: &SqlType, style: i64, unicode: bool,
) -> Result<String, SqlError> {
    let legacy = matches!(source, SqlType::DateTime | SqlType::SmallDateTime);
    let style = match style {
        NO_STYLE if legacy => 0,
        NO_STYLE => 121,
        other => other,
    };
    // One entry is a date format, an optional separator and a time format.
    let unknown_style = || SqlError::new(281, 16, 1, format!(
        "{style} is not a valid style number when converting from {} to a character string.", source.sql_server_name()));
    let (date, separator, time) = match style {
        0 | 100 => ("%b %e %Y", " ", Time::Short),
        9 | 109 => ("%b %e %Y", " ", Time::Full12),
        1 => ("%m/%d/%y", "", Time::None),
        2 => ("%y.%m.%d", "", Time::None),
        3 => ("%d/%m/%y", "", Time::None),
        4 => ("%d.%m.%y", "", Time::None),
        5 => ("%d-%m-%y", "", Time::None),
        6 => ("%d %b %y", "", Time::None),
        7 => ("%b %d, %y", "", Time::None),
        8 | 24 | 108 => ("", "", Time::Seconds),
        10 => ("%m-%d-%y", "", Time::None),
        11 => ("%y/%m/%d", "", Time::None),
        12 => ("%y%m%d", "", Time::None),
        13 | 113 => ("%d %b %Y", " ", Time::Full24(':')),
        14 | 114 => ("", "", Time::Full24(':')),
        20 | 120 => ("%Y-%m-%d", " ", Time::Seconds),
        21 | 25 | 121 => ("%Y-%m-%d", " ", Time::Full24('.')),
        22 => ("%m/%d/%y", " ", Time::Seconds12),
        23 => ("%Y-%m-%d", "", Time::None),
        101 => ("%m/%d/%Y", "", Time::None),
        102 => ("%Y.%m.%d", "", Time::None),
        103 => ("%d/%m/%Y", "", Time::None),
        104 => ("%d.%m.%Y", "", Time::None),
        105 => ("%d-%m-%Y", "", Time::None),
        106 => ("%d %b %Y", "", Time::None),
        107 => ("%b %d, %Y", "", Time::None),
        110 => ("%m-%d-%Y", "", Time::None),
        111 => ("%Y/%m/%d", "", Time::None),
        112 => ("%Y%m%d", "", Time::None),
        126 | 127 => ("%Y-%m-%d", "T", Time::Iso),
        130 | 131 => ("hijri", " ", Time::Full12),
        _ => return Err(unknown_style()),
    };
    if *source == SqlType::Date && matches!(style, 14 | 114) {
        return Err(unknown_style());
    }
    let missing = || SqlError::new(8114, 16, 5, format!("Error converting data type {} to {}.",
        source.sql_server_name(), if unicode { "nvarchar" } else { "varchar" }));
    // Style 127 presents an offset value in UTC.
    let utc = style == 127 && offset.is_some();
    let dt = if utc { dt - chrono::Duration::minutes(i64::from(offset.unwrap_or(0))) } else { dt };
    let date_text = || -> Result<String, SqlError> {
        if date == "hijri" { return hijri(dt.date(), style == 130, unicode); }
        if !date.contains("%b") { return Ok(dt.format(date).to_string()); }
        let month = crate::language::Language::current().short_month(dt.month());
        let text = dt.format(&date.replace("%b", month)).to_string();
        Ok(match crate::collation::database_page() {
            Some(page) if !unicode => page.fit(&text).into_owned(),
            _ => text,
        })
    };
    match source {
        SqlType::Date if date.is_empty() => return Err(missing()),
        SqlType::Date => return date_text(),
        SqlType::Time(_) if time == Time::None => return Err(missing()),
        _ => {}
    }
    let scale = match source {
        SqlType::Time(s) | SqlType::DateTime2(s) | SqlType::DateTimeOffset(s) => Some(usize::from(*s)),
        _ => None,
    };
    let fraction = |mark: char| {
        let digits = scale.unwrap_or(3);
        if digits == 0 {
            return String::new();
        }
        let nanos = format!("{:09}", dt.nanosecond() % 1_000_000_000);
        // The newer types always separate their fraction with a period.
        format!("{}{}", if scale.is_some() { '.' } else { mark }, &nanos[..digits.min(9)])
    };
    let only_time = matches!(source, SqlType::Time(_));
    let hour12 = || {
        let hour = dt.hour12().1;
        if only_time && !matches!(style, 22 | 130 | 131) { hour.to_string() } else { format!("{hour:>2}") }
    };
    let half = if dt.hour() >= 12 { "PM" } else { "AM" };
    let time_text = match time {
        Time::None => return date_text(),
        Time::Short => format!("{}:{:02}{half}", hour12(), dt.minute()),
        Time::Full12 => format!("{}:{:02}:{:02}{}{half}", hour12(), dt.minute(), dt.second(), fraction(':')),
        Time::Seconds12 => format!("{}:{:02}:{:02} {half}", hour12(), dt.minute(), dt.second()),
        Time::Seconds => dt.format("%H:%M:%S").to_string(),
        Time::Full24(mark) => format!("{}{}", dt.format("%H:%M:%S"), fraction(mark)),
        Time::Iso => {
            let zero = dt.nanosecond().is_multiple_of(1_000_000_000);
            format!("{}{}", dt.format("%H:%M:%S"), if zero { String::new() } else { fraction('.') })
        }
    };
    let mut out = if only_time || date.is_empty() {
        time_text
    } else {
        format!("{}{separator}{time_text}", date_text()?)
    };
    if utc {
        out.push('Z');
    } else if let Some(minutes) = offset {
        let sign = if minutes < 0 { '-' } else { '+' };
        let gap = if style == 126 { "" } else { " " };
        out.push_str(&format!("{gap}{sign}{:02}:{:02}", minutes.abs() / 60, minutes.abs() % 60));
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq)]
enum Time {
    None,
    Short,
    Seconds,
    Seconds12,
    Full12,
    Full24(char),
    Iso,
}

pub const HIJRI_MONTHS: [&str; 12] = [
    "محرم", "صفر", "ربيع الاول", "ربيع الثاني", "جمادى الاولى", "جمادى الثانية",
    "رجب", "شعبان", "رمضان", "شوال", "ذو القعدة", "ذو الحجة",
];

/// The days of the tabular Islamic calendar before this year.
fn days_before_hijri_year(year: i64) -> i64 {
    (year - 1) * 354 + (11 * (year - 1) + 15).div_euclid(30)
}

/// The date of a day in the calendar of styles 130 and 131.
pub fn from_hijri(year: i32, month: u32, day: u32) -> Option<NaiveDate> {
    let year = i64::from(year);
    let leap = days_before_hijri_year(year + 1) - days_before_hijri_year(year) == 355;
    let length = if month % 2 == 1 || month == 12 && leap { 30 } else { 29 };
    if year < 1 || !(1..=12).contains(&month) || !(1..=length).contains(&day) {
        return None;
    }
    let days = days_before_hijri_year(year) + i64::from((month - 1) * 29 + month / 2) + i64::from(day) - 1;
    NaiveDate::from_num_days_from_ce_opt(i32::try_from(days + 227_014).ok()?)
}

/// Tabular Islamic calendar used by styles 130 and 131.
fn hijri(date: NaiveDate, named: bool, unicode: bool) -> Result<String, SqlError> {
    // Days since 1 Muharram of year 1, 18 July 622 in the Gregorian calendar.
    let days = i64::from(date.num_days_from_ce()) - 227_014;
    if days < 0 {
        return Err(SqlError::new(9814, 16, 0, "The date provided is before the start of the Hijri calendar which in Microsoft's 'Kuwaiti Algorithm' is July 15th, 622 C.E. (Julian calendar) or July 18th, 622 C.E (proleptic Gregorian calendar)."));
    }
    let before_year = days_before_hijri_year;
    let mut year = days * 30 / 10_631 + 1;
    while before_year(year) > days { year -= 1; }
    while before_year(year + 1) <= days { year += 1; }
    let mut day = days - before_year(year);
    let mut month = 0_usize;
    while month < 11 {
        let length = if month.is_multiple_of(2) { 30 } else { 29 };
        if day < length { break; }
        day -= length;
        month += 1;
    }
    let day = day + 1;
    if !named {
        return Ok(format!("{day:>2}/{:02}/{year}", month + 1));
    }
    let name: String = if unicode {
        HIJRI_MONTHS[month].into()
    } else {
        HIJRI_MONTHS[month].chars().map(|c| if c == ' ' { ' ' } else { '?' }).collect()
    };
    Ok(format!("{day:>2} {name} {year}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> SqlValue {
        SqlValue::DateTime2(NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f").unwrap())
    }

    // Expected values were read from SQL Server 2022.
    #[test]
    fn styles_follow_the_source_type() {
        let wide = SqlType::VarChar(Some(50));
        let t = |v: &SqlValue, ty: SqlType, style| convert(v, &ty, style, &wide);
        let d = at("2024-02-09T03:05:07.347");
        for (style, text) in [
            (NO_STYLE, "Feb  9 2024  3:05AM"), (121, "2024-02-09 03:05:07.347"),
            (109, "Feb  9 2024  3:05:07:347AM"), (131, "30/07/1445  3:05:07:347AM"),
            (130, "30 ??? 1445  3:05:07:347AM"),
        ] {
            assert_eq!(t(&d, SqlType::DateTime, style).unwrap(), text);
        }
        let d = at("2024-02-09T13:45:12.3456789");
        assert_eq!(t(&d, SqlType::DateTime2(7), NO_STYLE).unwrap(), "2024-02-09 13:45:12.3456789");
        assert_eq!(t(&d, SqlType::DateTime2(7), 0).unwrap(), "Feb  9 2024  1:45PM");
        assert_eq!(t(&d, SqlType::Time(7), 9).unwrap(), "1:45:12.3456789PM");
        assert_eq!(t(&d, SqlType::Time(7), 22).unwrap(), " 1:45:12 PM");
        assert_eq!(t(&d, SqlType::Time(7), 1).unwrap_err().number, 8114);
        assert_eq!(t(&d, SqlType::Date, 8).unwrap_err().number, 8114);
        assert_eq!(t(&d, SqlType::DateTime, 99).unwrap_err().number, 281);
        let o = SqlValue::DateTimeOffset {
            dt: NaiveDate::from_ymd_opt(2024, 2, 9).unwrap().and_hms_milli_opt(13, 45, 12, 345).unwrap(),
            offset_minutes: 120,
        };
        for (style, text) in [(0, "Feb  9 2024  1:45PM +02:00"), (8, "13:45:12 +02:00"),
            (126, "2024-02-09T13:45:12.345+02:00"), (127, "2024-02-09T11:45:12.345Z"), (101, "02/09/2024")] {
            assert_eq!(t(&o, SqlType::DateTimeOffset(3), style).unwrap(), text);
        }
        for (f, styles) in [
            (1234567.89, ["1.23457e+006", "1.2345679e+006", "1.234567890000000e+006", "1.2345678899999999e+006"]),
            (0.1, ["0.1", "1.0000000e-001", "1.000000000000000e-001", "1.0000000000000001e-001"]),
            (0.00001, ["1e-005", "1.0000000e-005", "1.000000000000000e-005", "1.0000000000000001e-005"]),
            (999_999.5, ["1e+006", "9.9999950e+005", "9.999995000000000e+005", "9.9999950000000000e+005"]),
        ] {
            for (style, text) in (0..).zip(styles) {
                assert_eq!(t(&SqlValue::Float(f), SqlType::Float, style).unwrap(), text);
            }
        }
        let m = SqlValue::Decimal(SqlDecimal::parse("1234.5678").unwrap());
        for (style, text) in [(NO_STYLE, "1234.57"), (1, "1,234.57"), (2, "1234.5678")] {
            assert_eq!(t(&m, SqlType::Money, style).unwrap(), text);
        }
    }

    #[test]
    fn insufficient_width_depends_on_both_types() {
        let one = |v, ty: SqlType, target| convert(&v, &ty, NO_STYLE, &target).map_err(|e| (e.number, e.state));
        assert_eq!(one(SqlValue::Int(12), SqlType::Int, SqlType::Char(3)), Ok("12 ".into()));
        assert_eq!(one(SqlValue::Int(-123), SqlType::Int, SqlType::VarChar(Some(1))), Ok("*".into()));
        assert_eq!(one(SqlValue::Int(12), SqlType::Int, SqlType::NVarChar(Some(1))), Err((8115, 2)));
        assert_eq!(one(SqlValue::BigInt(12), SqlType::BigInt, SqlType::VarChar(Some(1))), Err((8115, 2)));
        assert_eq!(one(SqlValue::Float(12.34), SqlType::Float, SqlType::VarChar(Some(1))), Err((232, 2)));
        assert_eq!(one(at("2024-02-09T00:00:00"), SqlType::DateTime, SqlType::VarChar(Some(8))), Ok("Feb  9 2".into()));
    }

    #[test]
    fn a_hijri_date_converts_both_ways() {
        let first: NaiveDate = "1900-01-01".parse().unwrap();
        for date in first.iter_days().step_by(17).take(4000) {
            let text = hijri(date, false, false).unwrap();
            let [day, month, year] = text.split('/').collect::<Vec<_>>()[..] else { panic!("{text}") };
            let back = from_hijri(year.parse().unwrap(), month.parse().unwrap(), day.trim().parse().unwrap());
            assert_eq!(back, Some(date), "{text}");
        }
        assert_eq!(from_hijri(2024, 12, 30), None);
    }

    #[test]
    fn hijri_months_match_the_server_calendar() {
        for (date, text) in [("2023-07-19", " 2/01/1445"), ("2023-10-19", " 5/04/1445"), ("2024-02-09", "30/07/1445"),
            ("2024-07-19", "13/01/1446"), ("1900-01-01", "29/08/1317"), ("1753-01-01", "26/02/1166")] {
            assert_eq!(hijri(date.parse().unwrap(), false, false).unwrap(), text, "{date}");
        }
        assert_eq!(hijri("0001-01-01".parse().unwrap(), false, false).unwrap_err().number, 9814);
    }
}
