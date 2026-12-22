//! FORMAT: the standard and custom format strings of the .NET Framework,
//! which SQL Server uses. A format that .NET refuses gives `None`.
use chrono::{Datelike, NaiveDateTime, NaiveTime, Timelike};

use crate::culture::Culture;

/// A number as decimal digits: `0.d1d2d3… × 10^scale`.
#[derive(Clone, Debug)]
struct Digits {
    negative: bool,
    digits: Vec<u8>,
    scale: i32,
}

/// The number that FORMAT receives.
#[derive(Clone, Copy, Debug)]
pub enum Number<'a> {
    /// The value and the size of its type in bytes.
    Integer(i64, u8),
    /// An exact number in plain text, whose trailing zeros count.
    Decimal(&'a str),
    Double(f64),
    Single(f32),
}

impl Digits {
    fn parse(text: &str) -> Self {
        let (negative, text) = text.strip_prefix('-').map_or((false, text), |rest| (true, rest));
        let (text, exponent) = text.split_once(['e', 'E']).map_or((text, 0), |(m, e)| (m, e.parse().unwrap_or(0)));
        let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
        let all: Vec<u8> = whole.bytes().chain(fraction.bytes()).map(|b| b - b'0').collect();
        let leading = all.iter().take_while(|d| **d == 0).count();
        let mut out = Self {
            negative,
            digits: all[leading..].to_vec(),
            scale: i32::try_from(whole.len()).unwrap_or(0) - i32::try_from(leading).unwrap_or(0) + exponent,
        };
        out.trim();
        out
    }

    fn trim(&mut self) {
        while self.digits.last() == Some(&0) {
            self.digits.pop();
        }
        if self.digits.is_empty() {
            self.scale = 0;
        }
    }

    fn is_zero(&self) -> bool {
        self.digits.is_empty()
    }

    /// Keep `count` digits. A half rounds away from zero.
    fn round(&mut self, count: i32) {
        let Ok(count) = usize::try_from(count) else {
            self.digits.clear();
            self.scale = 0;
            self.negative = false;
            return;
        };
        if count < self.digits.len() {
            let up = self.digits[count] >= 5;
            self.digits.truncate(count);
            if up {
                while self.digits.last() == Some(&9) {
                    self.digits.pop();
                }
                if let Some(last) = self.digits.last_mut() {
                    *last += 1;
                } else {
                    self.digits.push(1);
                    self.scale += 1;
                }
            }
        }
        self.trim();
        if self.is_zero() {
            self.negative = false;
        }
    }

    fn digit(&self, index: i32) -> char {
        usize::try_from(index).ok().and_then(|i| self.digits.get(i)).map_or('0', |d| char::from(b'0' + d))
    }

    fn whole(&self) -> String {
        if self.scale <= 0 { "0".into() } else { (0..self.scale).map(|i| self.digit(i)).collect() }
    }

    fn fraction(&self, places: i32) -> String {
        (0..places).map(|i| self.digit(self.scale + i)).collect()
    }
}

fn double_digits(value: f64, count: usize) -> Digits {
    Digits::parse(&format!("{value:.*e}", count - 1))
}

fn single_digits(value: f32, count: usize) -> Digits {
    Digits::parse(&format!("{value:.*e}", count - 1))
}

/// Whether a separator follows the digit that has `after` digits behind it.
fn group_ends(sizes: &[usize], after: usize) -> bool {
    let mut end = 0;
    for (i, size) in sizes.iter().enumerate() {
        end += size;
        if after == end { return true; }
        if i + 1 == sizes.len() && after > end { return (after - end).is_multiple_of(*size); }
        if after < end { return false; }
    }
    false
}

fn grouped(digits: &str, separator: &str, sizes: &[usize]) -> String {
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        out.push(c);
        let after = digits.len() - i - 1;
        if after > 0 && group_ends(sizes, after) {
            out.push_str(separator);
        }
    }
    out
}

impl Number<'_> {
    /// The digits that .NET reads when the format asks for `wanted` of them.
    fn digits(self, wanted: usize) -> Digits {
        match self {
            Self::Integer(n, _) => Digits::parse(&n.to_string()),
            Self::Decimal(text) => Digits::parse(text),
            Self::Double(f) => double_digits(f, if wanted > 15 { 17 } else { 15 }),
            Self::Single(f) => single_digits(f, if wanted > 7 { 9 } else { 7 }),
        }
    }

    pub fn format(self, format: &str, culture: &Culture) -> Option<String> {
        let format = if format.is_empty() { "G" } else { format };
        let mut chars = format.chars();
        let kind = chars.next()?;
        let rest = chars.as_str();
        if kind.is_ascii_alphabetic() && rest.len() <= 2 && rest.bytes().all(|b| b.is_ascii_digit()) {
            return self.standard(kind, rest.parse::<i32>().ok(), culture);
        }
        Some(custom(&self.digits(0), format, culture, matches!(self, Self::Decimal(_))))
    }

    fn standard(self, kind: char, precision: Option<i32>, culture: &Culture) -> Option<String> {
        let sign = |negative: bool| if negative { "-" } else { "" };
        let places = precision.unwrap_or(2);
        let fixed = |number: &Digits, places: i32, separator: &str, group: Option<&str>| {
            let whole = number.whole();
            let mut out = group.map_or_else(|| whole.clone(), |g| grouped(&whole, g, &culture.group_sizes));
            if places > 0 {
                out.push_str(separator);
                out.push_str(&number.fraction(places));
            }
            out
        };
        match kind.to_ascii_uppercase() {
            'D' => {
                let Self::Integer(n, _) = self else { return None };
                let width = usize::try_from(precision.unwrap_or(0)).ok()?;
                Some(format!("{}{:0>width$}", sign(n < 0), n.unsigned_abs()))
            }
            'X' => {
                let Self::Integer(n, bytes) = self else { return None };
                let width = usize::try_from(precision.unwrap_or(0)).ok()?;
                let bits = if bytes >= 8 { n.cast_unsigned() } else { n.cast_unsigned() & ((1 << (u32::from(bytes) * 8)) - 1) };
                Some(if kind == 'X' { format!("{bits:0width$X}") } else { format!("{bits:0width$x}") })
            }
            'F' | 'N' => {
                let mut number = self.digits(0);
                number.round(number.scale + places);
                let group = (kind.eq_ignore_ascii_case(&'N')).then_some(culture.group);
                Some(format!("{}{}", sign(number.negative), fixed(&number, places, culture.decimal, group)))
            }
            'C' => {
                let places = precision.unwrap_or(culture.currency_digits);
                let mut number = self.digits(0);
                number.round(number.scale + places);
                let pattern = if number.negative { culture.currency_negative } else { culture.currency_positive };
                Some(pattern.replacen('n', &fixed(&number, places, culture.currency_decimal, Some(culture.currency_group)), 1))
            }
            'P' => {
                let mut number = self.digits(0);
                if !number.is_zero() { number.scale += 2; }
                number.round(number.scale + places);
                let pattern = if number.negative { culture.percent_negative } else { culture.percent_positive };
                Some(pattern.replacen('n', &fixed(&number, places, culture.decimal, Some(culture.group)), 1))
            }
            'E' => {
                let places = precision.unwrap_or(6);
                let mut number = self.digits(usize::try_from(places + 1).ok()?);
                number.round(places + 1);
                Some(scientific(&number, places, kind, 3, culture))
            }
            'G' => {
                if let (Self::Decimal(text), None) = (self, precision) {
                    return Some(text.replacen('.', culture.decimal, 1));
                }
                let precision = precision.filter(|p| *p > 0);
                let digits = precision.unwrap_or(match self {
                    Self::Double(_) => 15,
                    Self::Single(_) => 7,
                    _ => 38,
                });
                Some(general(self.digits(usize::try_from(digits).ok()?), digits, kind, culture))
            }
            'R' => {
                match self {
                    Self::Double(f) => {
                        let short = format!("{f:.14e}").parse() == Ok(f);
                        let count = if short { 15 } else { 17 };
                        Some(general(double_digits(f, count), i32::try_from(count).ok()?, 'E', culture))
                    }
                    Self::Single(f) => {
                        let short = format!("{f:.6e}").parse() == Ok(f);
                        let count = if short { 7 } else { 9 };
                        Some(general(single_digits(f, count), i32::try_from(count).ok()?, 'E', culture))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

fn scientific(number: &Digits, places: i32, letter: char, width: usize, culture: &Culture) -> String {
    let mut out = String::from(if number.negative { "-" } else { "" });
    out.push(number.digit(0));
    if places > 0 {
        out.push_str(culture.decimal);
        out.extend((1..=places).map(|i| number.digit(i)));
    }
    let exponent = if number.is_zero() { 0 } else { number.scale - 1 };
    out.push(letter);
    out.push(if exponent < 0 { '-' } else { '+' });
    out.push_str(&format!("{:0width$}", exponent.abs()));
    out
}

fn general(mut number: Digits, precision: i32, letter: char, culture: &Culture) -> String {
    number.round(precision);
    let count = i32::try_from(number.digits.len()).unwrap_or(0);
    if number.scale > precision || number.scale < -3 {
        let letter = if letter.is_ascii_uppercase() { 'E' } else { 'e' };
        return scientific(&number, count - 1, letter, 2, culture);
    }
    let mut out = String::from(if number.negative { "-" } else { "" });
    out.push_str(&number.whole());
    if count > number.scale {
        out.push_str(culture.decimal);
        out.push_str(&number.fraction(count - number.scale));
    }
    out
}

/// The start of a section: 0 positive, 1 negative, 2 zero.
fn section_start(format: &[char], section: usize) -> usize {
    if section == 0 { return 0; }
    let (mut i, mut left) = (0, section);
    while let Some(c) = format.get(i) {
        i += 1;
        match c {
            '\'' | '"' => {
                while format.get(i).is_some_and(|x| x != c) { i += 1; }
                i += 1;
            }
            '\\' => i += 1,
            ';' => {
                left -= 1;
                if left == 0 {
                    return if format.get(i).is_some_and(|c| *c != ';') { i } else { 0 };
                }
            }
            _ => {}
        }
    }
    0
}

/// What the first pass over a section finds.
#[derive(Default)]
struct Layout {
    count: i32,
    point: i32,
    first: i32,
    last: i32,
    scientific: bool,
    groups: bool,
    shift: i32,
}

fn exponent_follows(format: &[char], at: usize) -> bool {
    format.get(at) == Some(&'0') || matches!(format.get(at), Some('+' | '-')) && format.get(at + 1) == Some(&'0')
}

fn layout(format: &[char], start: usize) -> Layout {
    let (mut count, mut point, mut first, mut last) = (0, None, None, 0);
    let (mut comma, mut commas, mut groups, mut shift, mut scientific) = (None, 0, false, 0, false);
    let mut i = start;
    while let Some(&c) = format.get(i) {
        i += 1;
        match c {
            ';' => break,
            '#' => count += 1,
            '0' => {
                first.get_or_insert(count);
                count += 1;
                last = count;
            }
            '.' => { point.get_or_insert(count); }
            ',' if count > 0 && point.is_none() => {
                if comma == Some(count) {
                    commas += 1;
                    continue;
                }
                groups |= comma.is_some();
                comma = Some(count);
                commas = 1;
            }
            '%' => shift += 2,
            '‰' => shift += 3,
            '\'' | '"' => {
                while format.get(i).is_some_and(|x| *x != c) { i += 1; }
                i += 1;
            }
            '\\' => i += 1,
            'E' | 'e' if exponent_follows(format, i) => {
                i += 1;
                while format.get(i) == Some(&'0') { i += 1; }
                scientific = true;
            }
            _ => {}
        }
    }
    let point = point.unwrap_or(count);
    if let Some(at) = comma {
        if at == point { shift -= commas * 3 } else { groups = true }
    }
    let first = first.filter(|f| *f < point).map_or(0, |f| point - f);
    Layout { count, point, first, last: if last > point { point - last } else { 0 }, scientific, groups, shift }
}

/// `exact` marks `decimal` and `money`, where the server reads everything
/// after a quoted text as plain text.
fn custom(number: &Digits, format: &str, culture: &Culture, exact: bool) -> String {
    let format: Vec<char> = format.chars().collect();
    let mut section = if number.is_zero() { 2 } else { usize::from(number.negative) };
    let mut start = section_start(&format, section);
    let (mut value, mut plan);
    loop {
        plan = layout(&format, start);
        value = number.clone();
        if value.is_zero() { break; }
        value.scale += plan.shift;
        value.round(if plan.scientific { plan.count } else { value.scale + plan.count - plan.point });
        if value.is_zero() && section != 2 {
            section = 2;
            let zero = section_start(&format, 2);
            if zero != start {
                start = zero;
                continue;
            }
        }
        break;
    }
    write_section(&value, &format, start, &plan, culture, exact)
}

fn write_section(value: &Digits, format: &[char], start: usize, plan: &Layout, culture: &Culture, exact: bool) -> String {
    let (mut position, mut adjust) = if plan.scientific {
        (plan.point, 0)
    } else {
        (value.scale.max(plan.point), value.scale - plan.point)
    };
    let mut out = String::new();
    if value.negative && start == 0 && !value.is_zero() {
        out.push('-');
    }
    let separate = |out: &mut String, position: i32| {
        if plan.groups && position > 1 && usize::try_from(position - 1).is_ok_and(|after| group_ends(&culture.group_sizes, after)) {
            out.push_str(culture.group);
        }
    };
    let (mut next, mut point_written, mut verbatim) = (0, false, false);
    let mut take = || {
        let digit = usize::try_from(next).ok().and_then(|i: usize| value.digits.get(i)).map(|d| char::from(b'0' + d));
        if digit.is_some() { next += 1; }
        digit
    };
    let mut left = value.digits.len();
    let mut i = start;
    while let Some(&c) = format.get(i) {
        i += 1;
        if verbatim && !matches!(c, '\'' | '"' | '\\') {
            out.push(c);
            continue;
        }
        if c == ';' { break; }
        if adjust > 0 && matches!(c, '#' | '0' | '.') {
            while adjust > 0 {
                let digit = take();
                left -= usize::from(digit.is_some());
                out.push(digit.unwrap_or('0'));
                separate(&mut out, position);
                position -= 1;
                adjust -= 1;
            }
        }
        match c {
            '#' | '0' => {
                let digit = if adjust < 0 {
                    adjust += 1;
                    (position <= plan.first).then_some('0')
                } else {
                    let digit = take();
                    left -= usize::from(digit.is_some());
                    digit.or_else(|| (position > plan.last).then_some('0'))
                };
                if let Some(digit) = digit {
                    out.push(digit);
                    separate(&mut out, position);
                }
                position -= 1;
            }
            '.' => {
                if position == 0 && !point_written && (plan.last < 0 || (plan.point < plan.count && left > 0)) {
                    out.push_str(culture.decimal);
                    point_written = true;
                }
            }
            ',' => {}
            '\'' | '"' => {
                while let Some(x) = format.get(i).filter(|x| **x != c) {
                    out.push(*x);
                    i += 1;
                }
                i += 1;
                verbatim |= exact;
            }
            '\\' => {
                if let Some(x) = format.get(i) { out.push(*x); }
                i += 1;
            }
            'E' | 'e' if plan.scientific && exponent_follows(format, i) => {
                let sign = format[i];
                if sign != '0' { i += 1; }
                let from = i;
                while format.get(i) == Some(&'0') { i += 1; }
                let width = (i - from).min(10);
                let exponent = if value.is_zero() { 0 } else { value.scale - plan.point };
                out.push(c);
                if exponent < 0 { out.push('-') } else if sign == '+' { out.push('+') }
                out.push_str(&format!("{:0width$}", exponent.abs()));
            }
            _ => out.push(c),
        }
    }
    out
}

/// The run of equal letters that starts at `at`.
fn run(format: &[char], at: usize) -> usize {
    format[at..].iter().take_while(|c| **c == format[at]).count()
}

/// Copy quoted text from `at`, the opening quote. Return the next position.
fn quoted(format: &[char], at: usize, out: &mut String) -> Option<usize> {
    let mut i = at + 1;
    loop {
        match format.get(i)? {
            c if *c == format[at] => return Some(i + 1),
            '\\' => {
                out.push(*format.get(i + 1)?);
                i += 2;
            }
            c => {
                out.push(*c);
                i += 1;
            }
        }
    }
}

fn zone(offset: i32, letters: usize) -> String {
    let sign = if offset < 0 { '-' } else { '+' };
    let (hours, minutes) = (offset.abs() / 60, offset.abs() % 60);
    match letters {
        1 => format!("{sign}{hours}"),
        2 => format!("{sign}{hours:02}"),
        _ => format!("{sign}{hours:02}:{minutes:02}"),
    }
}

fn ticks(time: NaiveTime) -> u32 {
    time.nanosecond() / 100
}

/// A date and time. `offset` is present for `datetimeoffset`, in minutes.
pub fn date(value: NaiveDateTime, offset: Option<i32>, format: &str, culture: &Culture) -> Option<String> {
    let utc = || value - chrono::Duration::minutes(offset.unwrap_or(0).into());
    if format.is_empty() {
        let shown = date(value, offset, "G", culture)?;
        return Some(offset.map_or_else(|| shown.clone(), |minutes| format!("{shown} {}", zone(minutes, 3))));
    }
    let mut letters = format.chars();
    if let (Some(letter), None) = (letters.next(), letters.next()) {
        let (day, long) = (culture.short_date, culture.long_date);
        let (time, long_time) = (culture.short_time, culture.long_time);
        let pattern = match letter {
            'd' => day.to_owned(),
            'D' => long.to_owned(),
            't' => time.to_owned(),
            'T' => long_time.to_owned(),
            'f' => format!("{long} {time}"),
            'F' => format!("{long} {long_time}"),
            'g' => format!("{day} {time}"),
            'G' => format!("{day} {long_time}"),
            'M' | 'm' => culture.month_day.to_owned(),
            'Y' | 'y' => culture.year_month.to_owned(),
            'U' if offset.is_none() => format!("{long} {long_time}"),
            's' => return Some(value.format("%Y-%m-%dT%H:%M:%S").to_string()),
            'u' => return Some(utc().format("%Y-%m-%d %H:%M:%SZ").to_string()),
            'R' | 'r' => return Some(utc().format("%a, %d %b %Y %H:%M:%S GMT").to_string()),
            'O' | 'o' => {
                let zone = offset.map_or_else(String::new, |minutes| zone(minutes, 3));
                return Some(format!("{}.{:07}{zone}", value.format("%Y-%m-%dT%H:%M:%S"), ticks(value.time())));
            }
            _ => return None,
        };
        return custom_date(value, offset, &pattern, culture);
    }
    custom_date(value, offset, format, culture)
}

fn custom_date(value: NaiveDateTime, offset: Option<i32>, format: &str, culture: &Culture) -> Option<String> {
    let format: Vec<char> = format.chars().collect();
    let mut out = String::new();
    // A month beside a day takes the genitive form.
    let genitive = {
        let (mut i, mut found) = (0, false);
        while i < format.len() {
            match format[i] {
                '\'' | '"' => i = quoted(&format, i, &mut String::new())?,
                '\\' => i += 2,
                'd' => {
                    let n = run(&format, i);
                    found |= n <= 2;
                    i += n;
                }
                _ => i += 1,
            }
        }
        found
    };
    let time = value.time();
    let weekday = usize::try_from(value.weekday().num_days_from_monday()).ok()?;
    let month = usize::try_from(value.month0()).ok()?;
    let mut i = 0;
    while i < format.len() {
        let c = format[i];
        let n = run(&format, i);
        let number = |value: u32, width: usize| format!("{value:0width$}");
        let mut used = n;
        match c {
            'g' => out.push_str(culture.era),
            'h' => out.push_str(&number((time.hour() + 11) % 12 + 1, n.min(2))),
            'H' => out.push_str(&number(time.hour(), n.min(2))),
            'm' => out.push_str(&number(time.minute(), n.min(2))),
            's' => out.push_str(&number(time.second(), n.min(2))),
            'f' | 'F' => {
                if n > 7 { return None; }
                let digits = &format!("{:07}", ticks(time))[..n];
                if c == 'f' {
                    out.push_str(digits);
                } else {
                    let digits = digits.trim_end_matches('0');
                    if digits.is_empty() && out.ends_with('.') { out.pop(); }
                    out.push_str(digits);
                }
            }
            't' => {
                let name = if time.hour() < 12 { culture.am } else { culture.pm };
                if n == 1 { out.extend(name.chars().next()) } else { out.push_str(name) }
            }
            'd' => match n {
                1 | 2 => out.push_str(&number(value.day(), n)),
                3 => out.push_str(culture.short_days[weekday]),
                _ => out.push_str(culture.days[weekday]),
            },
            'M' => match n {
                1 | 2 => out.push_str(&number(value.month(), n)),
                3 => out.push_str(if genitive { culture.short_months_genitive[month] } else { culture.short_months[month] }),
                _ => out.push_str(if genitive { culture.months_genitive[month] } else { culture.months[month] }),
            },
            'y' => {
                let year = value.year().unsigned_abs();
                out.push_str(&if n <= 2 { number(year % 100, n) } else { number(year, n) });
            }
            'z' => out.push_str(&zone(offset.unwrap_or(0), n)),
            'K' => {
                used = 1;
                if let Some(minutes) = offset { out.push_str(&zone(minutes, 3)); }
            }
            ':' | '/' => {
                used = 1;
                out.push_str(if c == ':' { culture.time_separator } else { culture.date_separator });
            }
            '\'' | '"' => used = quoted(&format, i, &mut out)? - i,
            '%' => {
                let next = format.get(i + 1).filter(|c| **c != '%')?;
                out.push_str(&custom_date_part(value, offset, *next, culture)?);
                used = 2;
            }
            '\\' => {
                out.push(*format.get(i + 1)?);
                used = 2;
            }
            _ => {
                used = 1;
                out.push(c);
            }
        }
        i += used;
    }
    Some(out)
}

/// One letter after `%`.
fn custom_date_part(value: NaiveDateTime, offset: Option<i32>, letter: char, culture: &Culture) -> Option<String> {
    custom_date(value, offset, &letter.to_string(), culture)
}

/// A `time` value, which .NET holds as a `TimeSpan`.
pub fn time(value: NaiveTime, format: &str, culture: &Culture) -> Option<String> {
    let fraction = ticks(value);
    let mut letters = format.chars();
    let single = match (letters.next(), letters.next()) {
        (None, _) => Some('c'),
        (letter, None) => letter,
        _ => None,
    };
    if let Some(letter) = single {
        return Some(match letter {
            'c' | 't' | 'T' if fraction == 0 => value.format("%H:%M:%S").to_string(),
            'c' | 't' | 'T' => format!("{}.{fraction:07}", value.format("%H:%M:%S")),
            'g' => {
                let shown = format!("{}:{:02}:{:02}", value.hour(), value.minute(), value.second());
                let digits = format!("{fraction:07}");
                let digits = digits.trim_end_matches('0');
                if digits.is_empty() { shown } else { format!("{shown}{}{digits}", culture.decimal) }
            }
            'G' => format!("0:{}{}{fraction:07}", value.format("%H:%M:%S"), culture.decimal),
            _ => return None,
        });
    }
    let format: Vec<char> = format.chars().collect();
    let (mut out, mut i) = (String::new(), 0);
    while i < format.len() {
        let c = if format[i] == '%' {
            i += 1;
            *format.get(i).filter(|c| **c != '%')?
        } else {
            format[i]
        };
        let n = run(&format, i);
        let mut used = n;
        let mut pair = |value: u32| (n <= 2).then(|| out.push_str(&format!("{value:0n$}")));
        match c {
            'h' => pair(value.hour())?,
            'm' => pair(value.minute())?,
            's' => pair(value.second())?,
            'd' if n <= 8 => out.push_str(&format!("{:0n$}", 0)),
            'f' | 'F' if n <= 7 => {
                let digits = &format!("{fraction:07}")[..n];
                out.push_str(if c == 'f' { digits } else { digits.trim_end_matches('0') });
            }
            '\'' | '"' => used = quoted(&format, i, &mut out)? - i,
            '\\' => {
                out.push(*format.get(i + 1)?);
                used = 2;
            }
            _ => return None,
        }
        i += used;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn culture(name: &str) -> &'static Culture {
        Culture::named(name, crate::version::SqlServerVersion::Sql2022).unwrap()
    }

    fn number(value: Number<'_>, format: &str, culture: &str) -> Option<String> {
        value.format(format, self::culture(culture))
    }

    #[test]
    fn numbers_match_the_measured_server_output() {
        let decimal = |text, format| number(Number::Decimal(text), format, "en-US").unwrap_or_else(|| "NULL".into());
        for (format, wide, negative, small) in [
            ("N0", "1,234,568", "-1,235", "0"), ("C", "$1,234,567.89", "($1,234.50)", "$0.13"),
            ("P1", "123,456,789.1%", "-123,450.0%", "12.6%"), ("E2", "1.23E+006", "-1.23E+003", "1.26E-001"),
            ("#", "1234568", "-1235", ""), ("0.###", "1234567.891", "-1234.5", "0.126"),
            ("#,##0;(#,##0);zero", "1,234,568", "(1,235)", "zero"), ("(000) 000-0000", "(000) 123-4568", "-(000) 000-1235", "(000) 000-0000"),
            ("0,", "1235", "-1", "0"), ("#,##0,,M", "1M", "0M", "0M"), ("0.0e+0", "1.2e+6", "-1.2e+3", "1.3e-1"),
            ("0.00E-00", "1.23E06", "-1.23E03", "1.26E-01"), ("%0", "%123456789", "-%123450", "%13"), ("R", "NULL", "NULL", "NULL"),
            ("\"x\"0", "x0", "-x0", "x0"), ("0 \"TL\"", "1234568 TL", "-1235 TL", "0 TL"), ("#0#", "1234568", "-1235", "00"),
            ("N100", "N11234568", "-N11235", "N100"), ("0.000,", "1234567.891", "-1234.500", "0.126"),
        ] {
            assert_eq!([decimal("1234567.891", format), decimal("-1234.500", format), decimal("0.126", format)],
                [wide, negative, small], "{format}");
        }
        assert_eq!(decimal("2.50", "G"), "2.50");
        assert_eq!(number(Number::Double(1e20), "G", "en-US").as_deref(), Some("1E+20"));
        assert_eq!(number(Number::Double(1.0 / 3.0), "R", "en-US").as_deref(), Some("0.33333333333333331"));
        assert_eq!(number(Number::Single(16_777_216.0), "N0", "en-US").as_deref(), Some("16,777,220"));
        assert_eq!(number(Number::Integer(-1, 2), "X2", "en-US").as_deref(), Some("FFFF"));
        assert_eq!(number(Number::Integer(1_234_567, 4), "N", "en-IN").as_deref(), Some("12,34,567.00"));
        assert_eq!(number(Number::Decimal("-1234.5"), "C", "tr-TR").as_deref(), Some("-₺1.234,50"));
        assert_eq!(number(Number::Decimal("-1234.5"), "C", "ja-JP").as_deref(), Some("-¥1,235"));
    }

    #[test]
    fn dates_and_times_match_the_measured_server_output() {
        let value = NaiveDate::from_ymd_opt(2024, 3, 5).unwrap().and_hms_nano_opt(14, 7, 9, 123_456_700).unwrap();
        let show = |format: &str, culture: &str| date(value, None, format, self::culture(culture));
        for (format, culture, expected) in [
            ("d", "en-US", "3/5/2024"), ("D", "en-US", "Tuesday, March 5, 2024"), ("G", "en-US", "3/5/2024 2:07:09 PM"),
            ("D", "de-DE", "Dienstag, 5. März 2024"), ("d", "tr-TR", "5.03.2024"), ("Y", "ru-RU", "Март 2024"),
            ("M", "ru-RU", "5 марта"), ("o", "en-US", "2024-03-05T14:07:09.1234567"), ("H:m:s", "en-US", "14:7:9"),
            ("h:mm t", "en-US", "2:07 P"), ("FFF", "en-US", "123"), ("'q'yyyy", "en-US", "q2024"), ("%d", "en-US", "5"),
            ("yyyyy", "en-US", "02024"), ("HH:mm", "fi-FI", "14.07"), ("gg", "en-US", "A.D."), ("abc", "en-US", "abc"),
        ] {
            assert_eq!(show(format, culture).as_deref(), Some(expected), "{format} {culture}");
        }
        for format in ["H", "K", "%", "d%", "\\", "yyyy'", "ffffffff"] {
            assert_eq!(show(format, "en-US"), None, "{format}");
        }
        assert_eq!(date(value, Some(180), "yyyy zzz", culture("en-US")).as_deref(), Some("2024 +03:00"));
        let show = |format: &str| time(NaiveTime::from_hms_nano_opt(4, 7, 9, 120_000_000).unwrap(), format, culture("en-US"));
        assert_eq!(show("G").as_deref(), Some("0:04:07:09.1200000"));
        assert_eq!(show("h\\:mm").as_deref(), Some("4:07"));
        assert_eq!(show("hh:mm"), None);
        assert_eq!(show("s"), None);
    }
}
