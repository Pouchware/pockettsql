//! The forms of text that a conversion to a date type takes, as recorded from
//! SQL Server 2022. The result has a form that `parse_datetime_any` knows.
use pockettsql_types::text::{HIJRI_MONTHS, from_hijri};

use super::datetime::{date_text_order, joined_hour};

pub(super) enum Refused {
    Unreadable,
    OutOfRange,
    /// Error 9807: the text has the form of another style.
    OtherStyle,
    /// Error 9809.
    UnknownStyle,
}

/// Text of a date split into its date, its time and its offset.
struct Parts<'a> {
    date: &'a str,
    time: String,
    zone: &'a str,
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn has_meridiem(text: &str) -> bool {
    text.len() > 2 && text.is_char_boundary(text.len() - 2)
        && matches!(text[text.len() - 2..].to_ascii_uppercase().as_str(), "AM" | "PM")
}

/// `2024-01-05T10:00:00`, which allows no spaces.
fn time_mark(text: &str) -> Option<usize> {
    let at = text.find(['T', 't'])?;
    let digit = |b: Option<&u8>| b.is_some_and(u8::is_ascii_digit);
    let bytes = text.as_bytes();
    (at > 0 && digit(bytes.get(at - 1)) && digit(bytes.get(at + 1)) && !text[..at].contains(char::is_alphabetic)).then_some(at)
}

fn split(text: &str) -> Parts<'_> {
    let local = match crate::tz::split_trailing_tz_offset(text) {
        Some((local, _)) => local,
        None => text.strip_suffix('Z').unwrap_or(text).trim_end(),
    };
    let zone = &text[local.len()..];
    let Some(colon) = local.find(':') else {
        // `11 AM` has no minutes.
        if has_meridiem(local) {
            let (clock, meridiem) = local.split_at(local.len() - 2);
            let clock = clock.trim_end();
            let hour = clock.len() - clock.bytes().rev().take_while(u8::is_ascii_digit).count();
            if hour < clock.len() {
                return Parts { date: &local[..hour], time: format!("{}:00 {meridiem}", &clock[hour..]), zone };
            }
        }
        return Parts { date: local, time: String::new(), zone };
    };
    let before = local[..colon].trim_end();
    let hour = before.len() - before.bytes().rev().take_while(u8::is_ascii_digit).count();
    Parts { date: &local[..hour], time: local[hour..].to_owned(), zone }
}

/// Spaces can stand around a colon and after the point.
fn close_up(time: &str) -> String {
    let mut out = String::with_capacity(time.len());
    let mut spaces = 0;
    for c in time.chars() {
        if c == ' ' {
            spaces += 1;
            continue;
        }
        if spaces > 0 && c != ':' && !out.ends_with([':', '.']) {
            out.extend(std::iter::repeat_n(' ', spaces));
        }
        spaces = 0;
        out.push(c);
    }
    out
}

/// The numbers of a date with the name of its month, in their order.
fn numbers(date: &str) -> Vec<&str> {
    date.split(|c: char| !c.is_ascii_digit()).filter(|n| !n.is_empty()).collect()
}

/// A comma stands only between the day or the month and the year at the end.
/// The older types take any comma, except one after a year of four digits.
fn check_commas(date: &str, legacy: bool) -> Result<(), Refused> {
    if legacy {
        let after_year = date.split(',').rev().skip(1)
            .any(|head| head.len() - head.bytes().rev().take_while(u8::is_ascii_digit).count() + 4 == head.len());
        return if after_year { Err(Refused::OutOfRange) } else { Ok(()) };
    }
    let Some((head, tail)) = date.split_once(',') else { return Ok(()) };
    let tail = tail.trim();
    let year = is_number(tail) && (tail.len() == 4 || numbers(head).iter().all(|n| n.len() != 4));
    if year { Ok(()) } else { Err(Refused::Unreadable) }
}

/// `16-Jan-2024` and `2024/Jan/16` with spaces. The older types take also
/// `16. Jan 2024`, but no point after a name.
fn without_signs(date: &str, legacy: bool) -> Result<String, Refused> {
    let point = date.match_indices('.').map(|(at, _)| date[..at].ends_with(|c: char| c.is_ascii_digit()));
    for after_number in point {
        match (legacy, after_number) {
            (true, true) => {}
            (true, false) => return Err(Refused::OutOfRange),
            (false, _) => return Err(Refused::Unreadable),
        }
    }
    let spaced = date.replace(['.', '-', '/'], " ");
    Ok(if spaced.split_whitespace().count() == 3 { spaced } else { date.to_owned() })
}

/// A numeric date has one kind of separator, and its year is not in the middle.
fn is_numeric_date(date: &str, order: &str) -> bool {
    let separators: Vec<char> = date.chars().filter(|c| matches!(c, '-' | '/' | '.')).collect();
    let parts = numbers(date);
    let ([a, b], [first, second, third]) = (&separators[..], &parts[..]) else { return true };
    let month = match order {
        "mdy" | "myd" => first,
        "dmy" => second,
        _ => "1",
    };
    let year_inside = matches!(order, "myd" | "dym");
    let short = first.len() < 4 && third.len() < 4;
    a == b && (second.len() != 4 || year_inside) && (!short || month.parse::<u32>().is_ok_and(|m| m <= 12))
}

/// The text with a date of the usual calendar, and the order of its parts.
fn hijri_text(parts: &Parts<'_>, legacy: bool, style: i64, only_time: bool) -> Result<String, Refused> {
    let refused = if legacy { Refused::OutOfRange } else { Refused::Unreadable };
    let date = parts.date.trim();
    let clock = format!("{} {}", parts.time, parts.zone.trim());
    if only_time {
        return Ok(clock.trim().to_owned());
    }
    let year = |n: &str| n.parse::<i32>().ok().map(|y| if n.len() == 4 { y } else if y <= 49 { 2000 + y } else { 1900 + y });
    let part = |n: &str| n.parse::<u32>().ok();
    let named = HIJRI_MONTHS.iter().enumerate().filter(|(_, name)| date.contains(*name)).max_by_key(|(_, name)| name.len());
    let read = if date.is_empty() {
        Some((Some(1900), Some(1), Some(1)))
    } else if is_number(date) && date.len() == 8 {
        Some((year(&date[..4]), part(&date[4..6]), part(&date[6..])))
    } else if let Some((at, _)) = named {
        let month = u32::try_from(at + 1).ok();
        match numbers(date)[..] {
            [y] if y.len() == 4 => Some((year(y), month, Some(1))),
            [y, d] if y.len() == 4 => Some((year(y), month, part(d))),
            [d, y] => Some((year(y), month, part(d))),
            _ => None,
        }
    } else {
        match date.split('/').collect::<Vec<_>>()[..] {
            [d, m, y] if is_number(d) && is_number(m) && is_number(y) && y.len() == 4 => {
                if style == 130 && !legacy {
                    return Err(Refused::OtherStyle);
                }
                Some((year(y), part(m), part(d)))
            }
            _ => None,
        }
    };
    let Some((Some(y), Some(m), Some(d))) = read else { return Err(Refused::Unreadable) };
    let found = from_hijri(y, m, d).ok_or(refused)?;
    Ok(format!("{} {clock}", found.format("%Y-%m-%d")).trim_end().to_owned())
}

/// Text that a conversion to a date type takes, in a form without variants, and
/// the order of the parts of its date.
pub(super) fn canonical<'a>(
    raw: &str, legacy: bool, only_time: bool, style: i64, dateformat: &'a str,
) -> Result<(String, &'a str), Refused> {
    let hijri = matches!(style, 130 | 131);
    let ordered = |text: String, style| match date_text_order(&text, legacy, style, dateformat) {
        Some(order) => Ok((text, order)),
        None => Err(Refused::Unreadable),
    };
    if !legacy && !matches!(style, 0..=14 | 20..=25 | 100..=114 | 120 | 121 | 126 | 127 | 130 | 131) {
        return Err(Refused::UnknownStyle);
    }
    if raw.trim().is_empty() {
        let text = if hijri && !legacy && !only_time { "2464-12-29" } else { "" };
        return Ok((text.to_owned(), if text.is_empty() { dateformat } else { "ymd" }));
    }
    let text = raw.trim_matches(' ');
    if let Some(at) = time_mark(text) {
        let zone = text[at..].find(['+', '-']).map(|sign| &text[at + sign..]);
        let digits = text[at..].split_once('.').map_or(0, |(_, f)| f.bytes().take_while(u8::is_ascii_digit).count());
        if text[..at].contains(' ') || !legacy && (digits > 9 || zone.is_some_and(|z| z.len() != 6)) {
            return Err(Refused::Unreadable);
        }
        // Leading spaces matter here.
        return ordered(raw.trim_end_matches(' ').to_owned(), style);
    }
    if joined_hour(text) {
        return Err(Refused::Unreadable);
    }
    let mut parts = split(text);
    // The older types also take the time first.
    if legacy && parts.date.is_empty() && let Some((clock, date)) = parts.time.split_once(' ')
        && crate::tz::is_iso_date(date.trim()) && parts.zone.is_empty()
    {
        return canonical(&format!("{} {clock}", date.trim()), legacy, only_time, style, dateformat);
    }
    let named = parts.date.contains(char::is_alphabetic);
    let spaced;
    if named {
        check_commas(parts.date, legacy)?;
        if parts.date.contains(['.', '-', '/']) {
            spaced = without_signs(parts.date, legacy)?;
            parts.date = &spaced;
        }
    }
    let date = parts.date.trim();
    if is_number(date) && !matches!(date.len(), 4 | 6 | 8) {
        return Err(Refused::Unreadable);
    }
    // The older types take the sign for one more separator of the date.
    if legacy && (parts.zone.trim_start().starts_with('-') || date.ends_with('-')) {
        return Err(Refused::OutOfRange);
    }
    if !legacy {
        parts.time = close_up(&parts.time);
        let fraction = parts.time.split_once('.').map_or(0, |(_, f)| f.bytes().take_while(u8::is_ascii_digit).count());
        let without_seconds = parts.time.contains('.') && parts.time.matches(':').count() == 1;
        let lone_zone = parts.time.is_empty() && parts.zone.starts_with(' ');
        if fraction > 9 || without_seconds || lone_zone {
            return Err(Refused::Unreadable);
        }
    }
    if hijri {
        return ordered(hijri_text(&parts, legacy, style, only_time)?, 0).map(|(text, _)| (text, "ymd"));
    }
    if legacy {
        let read = if named { format!("{date} {}{}", parts.time, parts.zone) } else { raw.to_owned() };
        return ordered(read, style);
    }
    // A month and two digits are a month and a year.
    let numbers = numbers(date);
    let date = match numbers[..] {
        [year] if named && !parts.time.is_empty() && year.len() == 2 && !date.contains(',') => {
            let century = if year <= "49" { "20" } else { "19" };
            date.replacen(year, &format!(" {century}{year} "), 1).trim().to_owned()
        }
        _ => date.to_owned(),
    };
    let text = [date.as_str(), &parts.time, parts.zone.trim()].iter().filter(|p| !p.is_empty()).copied().collect::<Vec<_>>();
    // `2024-01-05Z` has no space, and `2024-01-05 Z` is refused.
    let text = if parts.time.is_empty() { text.concat() } else { text.join(" ") };
    let (text, order) = ordered(text, style)?;
    if !named && !is_numeric_date(&date, order) {
        return Err(Refused::Unreadable);
    }
    Ok((text, order))
}

/// Text that an assignment to a date type takes, in a form without variants.
pub fn date_text(raw: &str, legacy: bool, only_time: bool) -> Option<String> {
    canonical(raw, legacy, only_time, 0, "mdy").ok().map(|(text, _)| text)
}
