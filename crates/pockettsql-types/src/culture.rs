//! Cultures, and the numbers and dates that PARSE and TRY_PARSE read in them.
use std::sync::LazyLock;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime};

use crate::version::SqlServerVersion;

enum Name {
    Day(u32),
    Month(u32),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Order {
    Mdy,
    Dmy,
    Ymd,
}

/// How a culture writes numbers and dates. `cultures.tsv` holds the output of
/// SQL Server 2022, and `@2025` rows hold what 2025 writes differently.
/// Currency and percent patterns have `n` in place of the number.
#[derive(Debug)]
pub struct Culture {
    name: &'static str,
    pub months: Vec<&'static str>,
    pub months_genitive: Vec<&'static str>,
    pub short_months: Vec<&'static str>,
    pub short_months_genitive: Vec<&'static str>,
    pub days: Vec<&'static str>,
    pub short_days: Vec<&'static str>,
    pub am: &'static str,
    pub pm: &'static str,
    pub era: &'static str,
    pub short_date: &'static str,
    pub long_date: &'static str,
    pub short_time: &'static str,
    pub long_time: &'static str,
    pub month_day: &'static str,
    pub year_month: &'static str,
    pub date_separator: &'static str,
    pub time_separator: &'static str,
    pub decimal: &'static str,
    pub group: &'static str,
    pub group_sizes: Vec<usize>,
    currency: &'static str,
    pub currency_decimal: &'static str,
    pub currency_group: &'static str,
    pub currency_digits: i32,
    pub currency_positive: &'static str,
    pub currency_negative: &'static str,
    pub percent_positive: &'static str,
    pub percent_negative: &'static str,
}

static CULTURES: LazyLock<Vec<Culture>> =
    LazyLock::new(|| include_str!("cultures.tsv").lines().filter_map(Culture::read).collect());

impl Culture {
    fn read(line: &'static str) -> Option<Self> {
        let mut fields = line.split('\t');
        let names = |field: Option<&'static str>| field.map(|f| f.split('|').collect());
        Some(Self {
            name: fields.next()?,
            months: names(fields.next())?,
            months_genitive: names(fields.next())?,
            short_months: names(fields.next())?,
            short_months_genitive: names(fields.next())?,
            days: names(fields.next())?,
            short_days: names(fields.next())?,
            am: fields.next()?,
            pm: fields.next()?,
            era: fields.next()?,
            short_date: fields.next()?,
            long_date: fields.next()?,
            short_time: fields.next()?,
            long_time: fields.next()?,
            month_day: fields.next()?,
            year_month: fields.next()?,
            date_separator: fields.next()?,
            time_separator: fields.next()?,
            decimal: fields.next()?,
            group: fields.next()?,
            group_sizes: fields.next()?.split(';').filter_map(|n| n.parse().ok()).collect(),
            currency: fields.next()?,
            currency_decimal: fields.next()?,
            currency_group: fields.next()?,
            currency_digits: fields.next()?.parse().ok()?,
            currency_positive: fields.next()?,
            currency_negative: fields.next()?,
            percent_positive: fields.next()?,
            percent_negative: fields.next()?,
        })
    }

    pub fn named(name: &str, version: SqlServerVersion) -> Option<&'static Self> {
        let name = name.to_ascii_lowercase();
        let name = match name.as_str() {
            "en" => "en-us",
            "pt" => "pt-br",
            "sv" => "sv-se",
            "da" => "da-dk",
            "nb" | "no" => "nb-no",
            "uk" => "uk-ua",
            "cs" => "cs-cz",
            "el" => "el-gr",
            "sl" => "sl-si",
            "et" => "et-ee",
            "ja" => "ja-jp",
            "zh" => "zh-cn",
            "ko" => "ko-kr",
            name if name.len() == 2 => &format!("{name}-{name}"),
            name => name,
        };
        let newer = (version == SqlServerVersion::Sql2025).then(|| format!("{name}@2025"));
        let find = |name: &str| CULTURES.iter().find(|c| c.name == name);
        newer.and_then(|newer| find(&newer)).or_else(|| find(name)).filter(|_| !name.contains('@'))
    }

    fn order(&self) -> Order {
        match self.short_date.as_bytes().first() {
            Some(b'M') => Order::Mdy,
            Some(b'y') => Order::Ymd,
            _ => Order::Dmy,
        }
    }

    /// The culture that SET LANGUAGE selects.
    pub fn of_language(language: &str) -> &'static str {
        match language.to_lowercase().as_str() {
            "british" => "en-GB",
            "deutsch" => "de-DE",
            "français" => "fr-FR",
            "español" => "es-ES",
            "italiano" => "it-IT",
            "nederlands" => "nl-NL",
            "português" => "pt-PT",
            "português (brasil)" => "pt-BR",
            "türkçe" => "tr-TR",
            "svenska" => "sv-SE",
            "dansk" => "da-DK",
            "norsk" | "norsk (bokmål)" => "nb-NO",
            "русский" => "ru-RU",
            "polski" => "pl-PL",
            "čeština" => "cs-CZ",
            "日本語" => "ja-JP",
            "简体中文" => "zh-CN",
            "繁體中文" => "zh-TW",
            "한국어" => "ko-KR",
            "suomi" => "fi-FI",
            "magyar" => "hu-HU",
            "română" => "ro-RO",
            "hrvatski" => "hr-HR",
            "slovenčina" => "sk-SK",
            "slovenski" => "sl-SI",
            "ελληνικά" => "el-GR",
            "български" => "bg-BG",
            "eesti" => "et-EE",
            "latviešu" => "lv-LV",
            "lietuvių" => "lt-LT",
            _ => "en-US",
        }
    }

    /// The number in plain form: a sign, digits, a point and an exponent.
    /// Only `money` takes a currency symbol and parentheses, and only an
    /// approximate type takes an exponent, but it takes no group separator.
    pub fn number(&self, text: &str, approximate: bool, money: bool) -> Option<String> {
        let mut rest = text.trim();
        let mut negative = false;
        if money {
            if let Some(inner) = rest.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
                (rest, negative) = (inner.trim(), true);
            }
            if let Some(at) = rest.find(self.currency) {
                let (before, after) = (&rest[..at], &rest[at + self.currency.len()..]);
                let sign = |s: &str| matches!(s.trim(), "" | "-" | "+");
                return if sign(before) {
                    self.plain(&format!("{}{}", before.trim(), after.trim()), negative, false, true)
                } else if after.trim().is_empty() {
                    self.plain(before.trim(), negative, false, true)
                } else {
                    None
                };
            }
        }
        self.plain(rest, negative, approximate, money)
            .or_else(|| money.then(|| self.plain(rest, negative, false, false)).flatten())
    }

    fn plain(&self, text: &str, mut negative: bool, approximate: bool, money: bool) -> Option<String> {
        let mut rest = text;
        if let Some(tail) = rest.strip_prefix(['-', '+']) {
            negative ^= rest.starts_with('-');
            rest = tail.trim_start();
        } else if !approximate && let Some(head) = rest.strip_suffix(['-', '+']) {
            negative ^= rest.ends_with('-');
            rest = head.trim_end();
        }
        let (mantissa, exponent) = match rest.find(['e', 'E']) {
            Some(at) if approximate => (&rest[..at], Some(rest[at + 1..].parse::<i32>().ok()?)),
            _ => (rest, None),
        };
        let (decimal, group) = if money { (self.currency_decimal, self.currency_group) } else { (self.decimal, self.group) };
        let blank = |c: char| matches!(c, ' ' | '\u{a0}' | '\u{202f}');
        let mut out = String::from(if negative { "-" } else { "" });
        let (mut digits, mut point) = (0, false);
        for c in mantissa.chars() {
            match c {
                '0'..='9' => {
                    out.push(c);
                    digits += 1;
                }
                _ if decimal.starts_with(c) && !point => {
                    if digits == 0 { out.push('0'); }
                    out.push('.');
                    point = true;
                }
                _ if !approximate && !point && digits > 0 && (group.starts_with(c) || group.starts_with(blank) && blank(c)) => {}
                _ => return None,
            }
        }
        if digits == 0 {
            return None;
        }
        if let Some(exponent) = exponent {
            out.push_str(&format!("e{exponent}"));
        }
        Some(out)
    }

    /// Whether `1/2` means January 2.
    fn month_first(&self) -> bool {
        self.month_day.starts_with('M')
    }

    /// Words around the parts of a date, such as `de` or `年`.
    fn filler(&self, word: &str) -> bool {
        [self.short_date, self.long_date, self.month_day, self.year_month].iter().any(|pattern| {
            pattern.split('\'').skip(1).step_by(2).any(|quoted| quoted.trim_end_matches('.') == word)
        })
    }

    /// `月` in a culture that writes its months as `3月`.
    fn month_suffix(&self, word: &str) -> bool {
        self.months.first().and_then(|name| name.strip_prefix('1')) == Some(word)
    }

    fn name_index(names: &[&str], word: &str) -> Option<u32> {
        let found = |test: &dyn Fn(&str) -> bool| names.iter().position(|name| test(&name.to_lowercase())).and_then(|i| u32::try_from(i).ok());
        found(&|name| name.trim_end_matches('.') == word)
    }

    /// The day of the week or the month that `word` names. A short name that
    /// means both is the day.
    fn name(&self, word: &str) -> Option<Name> {
        let day = |names| Self::name_index(names, word).map(Name::Day);
        let month = |names| Self::name_index(names, word).map(Name::Month);
        month(&self.months).or_else(|| month(&self.months_genitive)).or_else(|| day(&self.days))
            .or_else(|| day(&self.short_days)).or_else(|| month(&self.short_months))
            .or_else(|| month(&self.short_months_genitive))
    }

    /// A date, a time or both, with the offset in minutes if the text has one.
    /// Missing parts come from `today`. Two digits mean a year up to `last_year`.
    pub fn date(&self, text: &str, today: NaiveDate, last_year: u32) -> Option<(NaiveDateTime, Option<i32>)> {
        let lower = text.trim().replace('İ', "i").to_lowercase();
        let chars: Vec<char> = lower.chars().collect();
        let (mut i, mut numbers, mut month, mut weekday) = (0, Vec::<(u32, usize)>::new(), None, None);
        let (mut time, mut afternoon, mut offset) = (None::<(u32, u32, u32, u32)>, None, None);
        let digits = |i: &mut usize| {
            let from = *i;
            while chars.get(*i).is_some_and(char::is_ascii_digit) { *i += 1; }
            chars[from..*i].iter().collect::<String>()
        };
        while i < chars.len() {
            let c = chars[i];
            if c.is_ascii_digit() {
                let run = digits(&mut i);
                if chars.get(i) == Some(&':') && time.is_none() {
                    let mut parts = [run.parse::<u32>().ok()?, 0, 0];
                    let mut nanos = 0;
                    let mut at = 1;
                    while at < 3 && chars.get(i) == Some(&':') {
                        i += 1;
                        parts[at] = digits(&mut i).parse().ok()?;
                        at += 1;
                    }
                    if at == 3 && chars.get(i) == Some(&'.') {
                        i += 1;
                        let fraction = digits(&mut i);
                        if fraction.is_empty() || fraction.len() > 7 { return None; }
                        nanos = format!("{fraction:0<9}").parse().ok()?;
                    }
                    time = Some((parts[0], parts[1], parts[2], nanos));
                } else {
                    if run.len() > 4 { return None; }
                    numbers.push((run.parse().ok()?, run.len()));
                }
            } else if matches!(c, '+' | '-') && time.is_some() && offset.is_none() {
                i += 1;
                let hours: i32 = digits(&mut i).parse().ok()?;
                let mut minutes = 0;
                if chars.get(i) == Some(&':') {
                    i += 1;
                    minutes = digits(&mut i).parse().ok()?;
                }
                let total = hours * 60 + minutes;
                if total > 14 * 60 || minutes > 59 { return None; }
                offset = Some(if c == '-' { -total } else { total });
            } else if c.is_alphabetic() {
                let from = i;
                while chars.get(i).is_some_and(|c| c.is_alphabetic()) { i += 1; }
                // Portuguese writes `segunda-feira`.
                if chars[i..].starts_with(&['-', 'f', 'e', 'i', 'r', 'a']) { i += 6; }
                let word: String = chars[from..i].iter().collect();
                match word.as_str() {
                    "am" | "pm" if time.is_some() && afternoon.is_none() => afternoon = Some(word == "pm"),
                    "t" if !numbers.is_empty() && time.is_none() => {}
                    "z" if time.is_some() && offset.is_none() => offset = Some(0),
                    // `月` and `日` belong to a date, and also mean Monday and
                    // Sunday. The year comes before a month such as `3月`.
                    _ if self.filler(&word) => {}
                    _ if self.month_suffix(&word) && numbers.first().is_some_and(|n| n.1 > 2) => {}
                    _ => match self.name(&word) {
                        Some(Name::Month(index)) if month.is_none() => month = Some(index + 1),
                        Some(Name::Day(index)) if weekday.is_none() => weekday = Some(index),
                        _ => return None,
                    },
                }
            } else if matches!(c, ' ' | '\u{a0}' | ',' | '/' | '-' | '.') {
                i += 1;
            } else {
                return None;
            }
        }
        let date = self.calendar_date(&numbers, month, today, last_year, time.is_some())?;
        if weekday.is_some_and(|day| day != date.weekday().num_days_from_monday()) {
            return None;
        }
        let (mut hour, minute, second, nanos) = time.unwrap_or_default();
        if let Some(afternoon) = afternoon {
            if hour > 12 { return None; }
            hour = hour % 12 + if afternoon { 12 } else { 0 };
        }
        Some((date.and_time(NaiveTime::from_hms_nano_opt(hour, minute, second, nanos)?), offset))
    }

    fn calendar_date(&self, numbers: &[(u32, usize)], month: Option<u32>, today: NaiveDate, last_year: u32, has_time: bool) -> Option<NaiveDate> {
        let year = |(value, width): (u32, usize)| match width {
            1 | 2 => Some(if value + 2000 <= last_year { 2000 + value } else { 1900 + value }),
            4 => Some(value),
            _ => None,
        };
        let long = |n: &(u32, usize)| n.1 > 2;
        let make = |y: u32, m: u32, d: u32| NaiveDate::from_ymd_opt(i32::try_from(y).ok()?, m, d);
        let this_year = u32::try_from(today.year()).ok()?;
        match (month, numbers) {
            (None, []) if has_time => Some(today),
            (Some(m), [n]) if long(n) => make(year(*n)?, m, 1),
            (Some(m), [day]) => make(this_year, m, day.0),
            (Some(m), [y, day]) if long(y) => make(year(*y)?, m, day.0),
            (Some(m), [day, y]) => make(year(*y)?, m, day.0),
            (None, [y, m]) if long(y) => make(year(*y)?, m.0, 1),
            (None, [m, y]) if long(y) => make(year(*y)?, m.0, 1),
            (None, [a, b]) => if self.month_first() { make(this_year, a.0, b.0) } else { make(this_year, b.0, a.0) },
            (None, [y, m, d]) if long(y) => make(year(*y)?, m.0, d.0),
            (None, [a, b, c]) => match self.order() {
                Order::Mdy => make(year(*c)?, a.0, b.0),
                Order::Dmy => make(year(*c)?, b.0, a.0),
                Order::Ymd if long(c) => make(year(*c)?, a.0, b.0),
                Order::Ymd => make(year(*a)?, b.0, c.0),
            },
            _ => None,
        }
    }
}

/// The value at UTC, for a type without an offset.
pub fn at_utc(value: NaiveDateTime, offset: Option<i32>) -> Option<NaiveDateTime> {
    value.checked_sub_signed(Duration::minutes(i64::from(offset.unwrap_or(0))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(culture: &str, text: &str) -> Option<String> {
        let today = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        Culture::named(culture, SqlServerVersion::Sql2022).unwrap().date(text, today, 2029).map(|(value, _)| value.to_string())
    }

    #[test]
    fn the_culture_decides_the_order_of_day_and_month() {
        assert_eq!(date("en-US", "01/02/2024").as_deref(), Some("2024-01-02 00:00:00"));
        assert_eq!(date("en-GB", "01/02/2024").as_deref(), Some("2024-02-01 00:00:00"));
        assert_eq!(date("en-GB", "2024/05/16").as_deref(), Some("2024-05-16 00:00:00"));
        assert_eq!(date("tr-TR", "13 Aralık 2010").as_deref(), Some("2010-12-13 00:00:00"));
        assert_eq!(date("en-US", "1/1/30").as_deref(), Some("1930-01-01 00:00:00"));
        assert_eq!(date("en-US", "16 May 2024 3:04:05.678 pm").as_deref(), Some("2024-05-16 15:04:05.678"));
        for text in ["", "10", "20240516", "31/12/2024", "24:00", "Monday, 16 May 2024", "16 Foo 2024"] {
            assert_eq!(date("en-US", text), None, "{text}");
        }
    }

    #[test]
    fn numbers_follow_the_separators_of_the_culture() {
        let number = |culture: &str, text: &str, approximate, money| Culture::named(culture, SqlServerVersion::Sql2022).unwrap().number(text, approximate, money);
        assert_eq!(number("de-DE", "1.234,56", false, false).as_deref(), Some("1234.56"));
        assert_eq!(number("fr-FR", "1 234,5", false, false).as_deref(), Some("1234.5"));
        assert_eq!(number("en-US", "5-", false, false).as_deref(), Some("-5"));
        assert_eq!(number("de-DE", "5 €", false, true).as_deref(), Some("5"));
        assert_eq!(number("en-US", "(5)", false, true).as_deref(), Some("-5"));
        assert_eq!(number("en-US", "1e3", true, false).as_deref(), Some("1e3"));
        for (text, approximate, money) in [("1,234.5", true, false), ("1e3", false, false), ("$5", false, false), ("(5)", false, false), ("€5", false, true), ("", false, false), ("NaN", true, false)] {
            assert_eq!(number("en-US", text, approximate, money), None, "{text}");
        }
    }
}
