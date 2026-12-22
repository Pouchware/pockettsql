//! The languages of `SET LANGUAGE`. They decide the names of months and days
//! in converted dates and in the text that is read as a date.
use std::cell::Cell;
use std::sync::LazyLock;

/// A row of `sys.syslanguages`.
pub struct Language {
    pub id: i16,
    pub name: &'static str,
    months: Vec<&'static str>,
    short_months: Vec<&'static str>,
    /// Monday is the first.
    days: Vec<&'static str>,
}

/// Each line has the ID, the date order, the first day of the week, the name,
/// the alias, the months, the short months, the days and two locale numbers.
static LANGUAGES: LazyLock<Vec<Language>> = LazyLock::new(|| {
    include_str!("languages.tsv").lines().filter_map(|line| {
        let fields: Vec<&'static str> = line.split('\t').collect();
        let [id, _, _, name, _, months, short_months, days, ..] = fields[..] else { return None };
        let names = |list: &'static str| list.split(',').collect::<Vec<_>>();
        Some(Language {
            id: id.parse().ok()?, name,
            months: names(months), short_months: names(short_months), days: names(days),
        })
    }).collect()
});

thread_local! {
    /// The language of the request that runs on this thread, unless it is
    /// `us_english`. [`crate::collation::DatabaseCollation`] brings the outer
    /// language back.
    static CURRENT: Cell<Option<&'static Language>> = const { Cell::new(None) };
}

impl Language {
    pub fn find(name: &str) -> Option<&'static Self> {
        LANGUAGES.iter().find(|l| l.name == name)
    }

    pub fn current() -> &'static Self {
        CURRENT.get().unwrap_or_else(|| &LANGUAGES[0])
    }

    pub fn change(name: &str) {
        CURRENT.set(if name == "us_english" { None } else { Self::find(name) });
    }

    pub(crate) fn replace(other: Option<&'static Self>) -> Option<&'static Self> {
        CURRENT.replace(other)
    }

    /// `month` counts from 1.
    pub fn month(&self, month: u32) -> &'static str {
        self.months[month as usize - 1]
    }

    pub fn short_month(&self, month: u32) -> &'static str {
        self.short_months[month as usize - 1]
    }

    /// `day` counts from 0 for Monday.
    pub fn day(&self, day: u32) -> &'static str {
        self.days[day as usize]
    }

    /// The month, counted from 1, that a word in a date names.
    pub fn month_of(&self, word: &str) -> Option<u32> {
        let word = word.to_lowercase();
        let named = |list: &[&str]| list.iter().position(|name| name.to_lowercase() == word);
        let at = named(&self.months).or_else(|| named(&self.short_months))
            .or_else(|| (self.id == 0 && word == "sept").then_some(8))?;
        u32::try_from(at + 1).ok()
    }
}
