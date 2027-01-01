use std::cell::Cell;
use crate::language::Language;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{LazyLock, OnceLock, RwLock};

use crate::code_page::CodePage;
use crate::sort_order::{Levels, Order, Places};

/// The rules of a collation for one kind of text.
#[derive(Debug, Clone, Copy)]
pub struct Collation {
    info: &'static CollationInfo,
    /// `None` compares the characters themselves.
    order: Option<(&'static Order, Levels)>,
    unicode: bool,
}

impl PartialEq for Collation {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.info, other.info) && self.unicode == other.unicode
    }
}

impl Eq for Collation {}

impl Default for Collation {
    fn default() -> Self {
        static RULES: LazyLock<Collation> = LazyLock::new(|| Collation::new(*DEFAULT_INFO, false));
        *RULES
    }
}

impl Collation {
    fn new(info: &'static CollationInfo, unicode: bool) -> Self {
        let has = |option: &str| info.has(option);
        let order = (!info.is_binary()).then(|| {
            let mut family = info.family;
            let sql = family.starts_with("SQL_");
            if sql && unicode {
                family = info.windows_family();
            }
            let options = if sql && !unicode { info.name } else { family };
            (Order::shared(options), Levels {
                accent: !has("AI"), case: has("CS"),
                kana: has("KS"), width: has("WS"),
            })
        });
        // Windows collations have one order for all text.
        Self { info, order, unicode: unicode && info.family.starts_with("SQL_") }
    }

    /// The rules of the current database.
    pub fn of_database() -> Self {
        other_database_collation().map_or_else(Self::default, |info| Self::known(info, false))
    }

    /// The rules that compare characters by their number.
    pub fn binary() -> Self {
        static RULES: LazyLock<Collation> =
            LazyLock::new(|| Collation::from_name("Latin1_General_BIN2").unwrap_or_default());
        *RULES
    }

    /// The case mapping of `i` in Turkish.
    pub fn turkish() -> Self {
        static RULES: LazyLock<Collation> =
            LazyLock::new(|| Collation::from_name("Turkish_CI_AS").unwrap_or_default());
        *RULES
    }

    /// The default rules, but a character is always one position.
    pub fn of_characters() -> Self {
        static RULES: LazyLock<Collation> =
            LazyLock::new(|| Collation::from_name("Latin1_General_100_CI_AS_SC").unwrap_or_default());
        *RULES
    }

    fn known(info: &'static CollationInfo, unicode: bool) -> Self {
        info.rules[usize::from(unicode)].get_or_init(|| Box::new(Self::new(info, unicode))).as_ref().to_owned()
    }

    pub fn utf8(self) -> bool {
        self.info.utf8
    }

    /// Width of `varchar` text in bytes.
    pub fn varchar_bytes(self, text: &str) -> usize {
        if self.info.utf8 || text.is_ascii() {
            text.len()
        } else {
            text.encode_utf16().count()
        }
    }

    /// The rules of a collation, or of its `nvarchar` text when the name has
    /// the prefix of `comparison_name`.
    pub fn from_name(raw: &str) -> Option<Self> {
        if raw == UNICODE_WORD {
            return Some(Self::known(*DEFAULT_INFO, true));
        }
        match raw.strip_prefix(UNICODE_PREFIX) {
            Some(name) => CollationInfo::find(name).map(|info| Self::known(info, true)),
            None => CollationInfo::find(raw).map(|info| Self::known(info, false)),
        }
    }

    /// The rules for the values of a type.
    pub fn for_type(self, ty: &crate::SqlType) -> Self {
        if is_national(ty) { Self::known(self.info, true) } else { self }
    }

    /// The same collation with the rules of `nvarchar` or of `varchar`.
    pub fn with_national(self, national: bool) -> Self {
        Self::known(self.info, national)
    }

    pub fn supplementary_characters(self) -> bool {
        self.info.utf8 || ["_SC", "_140_", "_160_"].iter().any(|part| self.info.name.contains(part))
    }

    pub fn compare(self, a: &str, b: &str) -> Ordering {
        let (a, b) = (trim_trailing_spaces(a), trim_trailing_spaces(b));
        if a == b {
            return Ordering::Equal;
        }
        match self.order {
            Some((order, levels)) => order.compare(a, b, levels),
            None => a.cmp(b),
        }
    }

    pub fn text_len(self, input: &str) -> usize {
        let text = trim_trailing_spaces(input);
        if self.supplementary_characters() {
            text.chars().count()
        } else {
            text.encode_utf16().count()
        }
    }

    pub fn uses_turkish_casing(self) -> bool {
        self.order.is_some() && (["Turkish", "Azeri_Latin"].iter().any(|p| self.info.name.starts_with(p))
            || self.info.name.contains("_CP1254_"))
    }

    /// The rules of UPPER and LOWER as a number that a stored expression can
    /// keep: 1 for the Turkish i, and twice the generation of the letters.
    pub fn case_rules(self) -> u8 {
        // Versions 0 and 1 are 80 and 90, version 2 is 100 and version 3 is 140.
        let generation = self.info.version.saturating_sub(1).min(2);
        u8::from(self.uses_turkish_casing()) | generation << 1
    }

    /// Fold text without trimming. Pattern matching retains literal spaces.
    pub fn fold(self, s: &str) -> String {
        s.chars().map(|c| self.pattern_char(c)).collect()
    }

    // LIKE consumes one input character per literal or wildcard. Escape
    // handling and bracket syntax must be parsed before case folding.
    pub(crate) fn pattern_char(self, c: char) -> char {
        type Key = (usize, u8);
        type PlacesRef = &'static Places;
        static PLACES: LazyLock<RwLock<HashMap<Key, PlacesRef>>> = LazyLock::new(RwLock::default);
        let Some((order, levels)) = self.order else { return c };
        thread_local! {
            static LAST: Cell<Option<(Key, PlacesRef)>> = const { Cell::new(None) };
        }
        let key = (std::ptr::from_ref(order) as usize, levels.bits());
        let places = match LAST.get() {
            Some((last, places)) if last == key => places,
            _ => {
                let known = PLACES.read().ok().and_then(|places| places.get(&key).copied());
                let places = known.unwrap_or_else(|| {
                    let places: &'static Places = Box::leak(Box::new(order.places(levels)));
                    PLACES.write().map_or(places, |mut all| *all.entry(key).or_insert(places))
                });
                LAST.set(Some((key, places)));
                places
            }
        };
        places.get(c)
    }

    /// For each ASCII character the first one that a pattern takes as equal.
    pub(crate) fn ascii_classes(self) -> &'static [u8; 128] {
        type Classes = &'static [u8; 128];
        static CLASSES: LazyLock<RwLock<HashMap<(usize, u8), Classes>>> = LazyLock::new(RwLock::default);
        thread_local! {
            static LAST: Cell<Option<((usize, u8), Classes)>> = const { Cell::new(None) };
        }
        let key = self.order.map_or((0, 0), |(order, levels)| (std::ptr::from_ref(order) as usize, levels.bits()));
        if let Some((_, classes)) = LAST.get().filter(|(last, _)| *last == key) {
            return classes;
        }
        let known = CLASSES.read().ok().and_then(|all| all.get(&key).copied());
        let classes = known.unwrap_or_else(|| {
            let mut classes = [0; 128];
            for c in 0..128u8 {
                let same = |other: &u8| self.pattern_char(char::from(*other)) == self.pattern_char(char::from(c));
                classes[usize::from(c)] = (0..c).find(same).unwrap_or(c);
            }
            let classes: Classes = Box::leak(Box::new(classes));
            CLASSES.write().map_or(classes, |mut all| *all.entry(key).or_insert(classes))
        });
        LAST.set(Some((key, classes)));
        classes
    }

    /// The letters that a character stands for and equals, such as `ss` for `ß`.
    pub(crate) fn letters(self, c: char) -> Option<&'static [char]> {
        let (order, levels) = self.order.filter(|_| !c.is_ascii())?;
        order.letters(c, levels)
    }

    pub fn key(self, s: &str) -> String {
        let s = trim_trailing_spaces(s);
        match self.order {
            Some((order, levels)) => order.key(s, levels),
            None => s.to_owned(),
        }
    }

    pub fn name(&self) -> &'static str {
        self.info.name
    }
}

/// The letters of the server for UPPER or LOWER. One letter always gives one
/// letter, and older collations know fewer of them. Each line of the file has
/// the function, the collation version and runs of letters: the first letter,
/// the count, the step and the distance to the other case.
fn letter_cases(upper: bool, generation: usize) -> &'static HashMap<char, char> {
    static TABLES: LazyLock<Vec<HashMap<char, char>>> = LazyLock::new(|| {
        include_str!("letter_cases.tsv").lines().map(|line| {
            let runs = line.rsplit('\t').next().unwrap_or_default();
            runs.split(' ').filter_map(|run| {
                let mut fields = run.split(',');
                let first = u32::from_str_radix(fields.next()?, 16).ok()?;
                let count: u32 = fields.next()?.parse().ok()?;
                let step: u32 = fields.next()?.parse().ok()?;
                let distance: i32 = fields.next()?.parse().ok()?;
                Some((0..count).filter_map(move |i| {
                    let letter = first + i * step;
                    Some((char::from_u32(letter)?, char::from_u32(letter.checked_add_signed(distance)?)?))
                }))
            }).flatten().collect()
        }).collect()
    });
    &TABLES[if upper { generation } else { 3 + generation }]
}

/// Convert the letters by the rules of `Collation::case_rules`. This preserves
/// spaces and applies even for case-sensitive comparisons. Comparison keys and
/// accent folding are separate operations.
pub fn map_case(rules: u8, text: &str, upper: bool) -> String {
    let turkish = rules & 1 == 1;
    if text.is_ascii() {
        if !turkish {
            return if upper { text.to_ascii_uppercase() } else { text.to_ascii_lowercase() };
        }
        return text.chars().map(|c| match (upper, c) {
            (true, 'i') => 'İ',
            (false, 'I') => 'ı',
            (true, 'a'..='z') => c.to_ascii_uppercase(),
            (false, 'A'..='Z') => c.to_ascii_lowercase(),
            _ => c,
        }).collect();
    }
    let table = letter_cases(upper, usize::from(rules >> 1).min(2));
    text.chars().map(|c| match (upper, c) {
        (true, 'i') if turkish => 'İ',
        (false, 'I') if turkish => 'ı',
        (true, 'a'..='z') => c.to_ascii_uppercase(),
        (false, 'A'..='Z') => c.to_ascii_lowercase(),
        _ if c.is_ascii() => c,
        _ => table.get(&c).copied().unwrap_or(c),
    }).collect()
}

/// The name of the order of `nvarchar` text in the default collation.
pub const UNICODE_WORD: &str = "TSQL_UNICODE_WORD_CI_AS";
const UNICODE_PREFIX: &str = "TSQL_UNICODE_";

fn is_national(ty: &crate::SqlType) -> bool {
    matches!(ty, crate::SqlType::NChar(_) | crate::SqlType::NVarChar(_))
}

/// SQL collations have another order for `nvarchar` than for `varchar`.
pub fn comparison_name<'a>(name: &'a str, ty: &crate::SqlType) -> &'a str {
    if !is_national(ty) || !name.starts_with("SQL_") {
        name
    } else if name == DEFAULT_COLLATION {
        UNICODE_WORD
    } else {
        CollationInfo::find(name).map_or(name, |info| info.unicode_name)
    }
}

/// The collation of a column whose storage has the name of `comparison_name`.
pub fn declared_name(stored: &str) -> Option<&'static str> {
    if stored == UNICODE_WORD { return Some(DEFAULT_COLLATION) }
    canonical_collation_name(stored.strip_prefix(UNICODE_PREFIX).unwrap_or(stored))
}

pub const DEFAULT_COLLATION: &str = "SQL_Latin1_General_CP1_CI_AS";

/// The properties of a collation of SQL Server.
#[derive(Debug)]
pub struct CollationInfo {
    /// The name as the server writes it.
    pub name: &'static str,
    /// The name without its options.
    family: &'static str,
    unicode_name: &'static str,
    /// The rules for `varchar` and for `nvarchar`.
    rules: [OnceLock<Box<Collation>>; 2],
    pub code_page: u16,
    pub utf8: bool,
    pub lcid: u32,
    pub version: u8,
    language: &'static str,
    sort_order: u8,
}

/// Each line has the name without its options, the code page, the LCID, the
/// version, the options and the language in descriptions. The options are a
/// generation of Windows collations, or the sort order for each option of an
/// SQL collation.
static FAMILIES: LazyLock<Vec<[&'static str; 6]>> = LazyLock::new(|| {
    include_str!("collations.tsv").lines().filter_map(|line| {
        let mut fields = line.split('\t');
        Some([fields.next()?, fields.next()?, fields.next()?, fields.next()?, fields.next()?, fields.next()?])
    }).collect()
});
static KNOWN: LazyLock<RwLock<HashMap<String, &'static CollationInfo>>> = LazyLock::new(RwLock::default);
pub const DEFAULT_WIRE: [u8; 5] = [0x09, 0x04, 0xd0, 0x00, 0x34];
static DEFAULT_INFO: LazyLock<&'static CollationInfo> = LazyLock::new(|| CollationInfo::read(DEFAULT_COLLATION).expect("server collation"));

thread_local! {
    /// The collation of the database whose request runs on this thread, when
    /// it is not the collation of the server.
    static DATABASE: Cell<Option<&'static CollationInfo>> = const { Cell::new(None) };
}

/// The collation of literals, variables and new columns.
pub fn database_collation() -> &'static CollationInfo {
    DATABASE.get().unwrap_or_else(CollationInfo::server)
}

/// The database collation, unless it is the one of the server.
pub fn other_database_collation() -> Option<&'static CollationInfo> {
    DATABASE.get()
}

/// Names of columns, tables, variables and so on.
pub trait Name {
    /// Equal without regard to case. A database with other rules refuses
    /// some of these names, see [`database_accepts`].
    fn same_name(&self, other: &str) -> bool;

    /// The key of the name in a map. Equal names have one key.
    fn name_key(&self) -> String;
}

impl Name for str {
    fn same_name(&self, other: &str) -> bool {
        self.eq_ignore_ascii_case(other)
            || !(self.is_ascii() && other.is_ascii()) && self.name_key() == other.name_key()
    }

    fn name_key(&self) -> String {
        if self.is_ascii() {
            return self.to_ascii_lowercase();
        }
        let turkish = Collation::of_database().uses_turkish_casing();
        self.chars().flat_map(|c| match c {
            'İ' | 'ı' if turkish => 'i'.to_lowercase(),
            _ => c.to_lowercase(),
        }).collect()
    }
}

/// A database compares names by its collation, so `ID` is not `id` in a
/// Turkish database.
pub fn database_accepts(stored: &str, written: &str) -> bool {
    stored == written || other_database_collation().is_none() || {
        let rules = Collation::of_database();
        rules.fold(stored) == rules.fold(written)
    }
}

/// The number of the code page of literals and variables.
pub fn database_code_page() -> u16 {
    DATABASE.get().map_or(1252, |collation| collation.code_page)
}

/// The code page of literals and variables. `None` keeps every character.
pub fn database_page() -> Option<&'static CodePage> {
    DATABASE.get().map_or_else(|| Some(CodePage::latin1()), CollationInfo::page)
}

/// A request moves between threads and can run requests in other databases.
/// The guard brings the outer database back.
#[must_use]
pub struct DatabaseCollation {
    collation: Option<&'static CollationInfo>,
    language: Option<&'static Language>,
    thread: std::marker::PhantomData<*const ()>,
}

impl DatabaseCollation {
    /// Dates have the names of `us_english` until [`Language::change`].
    pub fn enter(info: &'static CollationInfo) -> Self {
        let collation = DATABASE.get();
        Self::change(info);
        Self { collation, language: Language::replace(None), thread: std::marker::PhantomData }
    }

    /// `USE` changes the database of the request that runs.
    pub fn change(info: &'static CollationInfo) {
        DATABASE.set((info.name != DEFAULT_COLLATION).then_some(info));
    }
}

impl Drop for DatabaseCollation {
    fn drop(&mut self) {
        DATABASE.set(self.collation);
        Language::replace(self.language);
    }
}

/// The options of Windows collations: binary, or case, accent, kana and width,
/// then the ones that `generation` added.
fn windows_options(family: &str, options: &str, generation: &str) -> bool {
    if matches!(options, "BIN" | "BIN2") {
        return generation != "160";
    }
    if options == "BIN2_UTF8" {
        return family == "Latin1_General_100";
    }
    let Some(rest) = ["CI_AI", "CI_AS", "CS_AI", "CS_AS"].iter().find_map(|p| options.strip_prefix(p)) else {
        return false;
    };
    let rest = rest.strip_prefix("_KS").unwrap_or(rest);
    let rest = rest.strip_prefix("_WS").unwrap_or(rest);
    match generation {
        "100" => matches!(rest, "" | "_SC" | "_SC_UTF8"),
        "140" => matches!(rest, "" | "_VSS" | "_UTF8" | "_VSS_UTF8"),
        "160" => rest == "_SC_UTF8",
        _ => rest.is_empty(),
    }
}

impl PartialEq for CollationInfo {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for CollationInfo {}

impl CollationInfo {
    /// The Windows collation that orders the `nvarchar` text of an SQL collation.
    fn windows_family(&self) -> &'static str {
        let lcid = self.lcid.to_string();
        FAMILIES.iter().find(|[family, _, other, version, ..]| {
            !family.starts_with("SQL_") && *version == "0" && *other == lcid
        }).map_or("Latin1_General", |[family, ..]| family)
    }

    /// The collation of the server, of master and of tempdb.
    pub fn server() -> &'static Self {
        *DEFAULT_INFO
    }

    pub fn find(raw: &str) -> Option<&'static Self> {
        if raw == DEFAULT_COLLATION {
            return Some(*DEFAULT_INFO);
        }
        let key = raw.trim().trim_matches(|c| matches!(c, '[' | ']' | '"')).to_ascii_uppercase();
        let key = match key.as_str() {
            "DATABASE_DEFAULT" | "CATALOG_DEFAULT" | "DEFAULT" => return Some(database_collation()),
            // Names in schemas of earlier versions and of other servers.
            "LATIN1_GENERAL_100_CI_AS_UTF8" => "LATIN1_GENERAL_100_CI_AS_SC_UTF8".to_owned(),
            "LATIN1_GENERAL_100_CI_AI_UTF8" => "LATIN1_GENERAL_100_CI_AI_SC_UTF8".to_owned(),
            "SQL_LATIN1_GENERAL_CP1_BIN" | "C" | "POSIX" => "LATIN1_GENERAL_BIN2".to_owned(),
            "SQL_LATIN1_GENERAL_CP1_BIN2" | "BIN" | "BIN2" => "LATIN1_GENERAL_100_BIN2".to_owned(),
            _ => key,
        };
        if let Some(info) = KNOWN.read().ok()?.get(&key) {
            return Some(info);
        }
        let info = Self::read(&key)?;
        KNOWN.write().ok()?.insert(key, info);
        Some(info)
    }

    fn read(name: &str) -> Option<&'static Self> {
        FAMILIES.iter().find_map(|[family, code_page, lcid, version, kind, language]| {
            let start = name.get(..family.len())?;
            let options = name[family.len()..].strip_prefix('_')?.to_ascii_uppercase();
            if !start.eq_ignore_ascii_case(family) {
                return None;
            }
            let sort_order = if family.starts_with("SQL_") {
                kind.split(' ').find_map(|pair| pair.strip_prefix(options.as_str())?.strip_prefix('='))?.parse().ok()?
            } else if windows_options(family, &options, kind) {
                0
            } else {
                return None;
            };
            let utf8 = options.ends_with("UTF8");
            let info = Self {
                name: Box::leak(format!("{family}_{options}").into_boxed_str()),
                family,
                unicode_name: Box::leak(format!("{UNICODE_PREFIX}{family}_{options}").into_boxed_str()),
                rules: Default::default(),
                code_page: if utf8 { 65001 } else { code_page.parse().ok()? },
                utf8,
                lcid: lcid.parse().ok()?,
                version: version.parse().ok()?,
                language,
                sort_order,
            };
            Some(&*Box::leak(Box::new(info)))
        })
    }

    fn has(&self, option: &str) -> bool {
        self.name.split('_').any(|part| part == option)
    }

    pub fn is_binary(&self) -> bool {
        self.has("BIN") || self.has("BIN2")
    }

    /// Two sort orders share the number of another one for clients.
    pub fn sort_id(&self) -> u8 {
        match self.sort_order {
            219 => 211,
            218 if self.name.starts_with("SQL_EBCDIC277_2") => 212,
            order => order,
        }
    }

    /// Every collation of the server, in its order.
    pub fn all(version: crate::SqlServerVersion) -> Vec<&'static Self> {
        let sets = |family: &str, kind: &str| -> Vec<String> {
            let mut sets: Vec<String> = ["BIN", "BIN2", "BIN2_UTF8"].map(String::from).into();
            for base in ["CI_AI", "CI_AS", "CS_AI", "CS_AS"] {
                for width in ["", "_KS", "_WS", "_KS_WS"] {
                    for last in ["", "_SC", "_SC_UTF8", "_VSS", "_UTF8", "_VSS_UTF8"] {
                        sets.push(format!("{base}{width}{last}"));
                    }
                }
            }
            sets.retain(|set| windows_options(family, set, kind));
            sets
        };
        let mut names = Vec::new();
        for [family, .., kind, _] in FAMILIES.iter() {
            if *kind == "160" && !matches!(version, crate::SqlServerVersion::Sql2025 | crate::SqlServerVersion::AzureSql) {
                continue;
            }
            if family.starts_with("SQL_") {
                names.extend(kind.split(' ').filter_map(|pair| Some(format!("{family}_{}", pair.split_once('=')?.0))));
            } else {
                names.extend(sets(family, kind).into_iter().map(|set| format!("{family}_{set}")));
            }
        }
        names.sort_by_key(|name| name.to_ascii_uppercase().replace('_', " "));
        names.iter().filter_map(|name| Self::find(name)).collect()
    }

    /// The text of `sys.fn_helpcollations`.
    pub fn description(&self) -> String {
        let mut text = format!("{}, ", self.language);
        if self.has("BIN2") {
            text.push_str("binary code point comparison sort");
        } else if self.has("BIN") {
            text.push_str("binary sort");
        } else {
            let sensitive = |on: bool| if on { "sensitive" } else { "insensitive" };
            text.push_str(&format!("case-{}, accent-{}, kanatype-{}, width-{}",
                sensitive(!self.has("CI")), sensitive(!self.has("AI")), sensitive(self.has("KS")), sensitive(self.has("WS"))));
            if self.has("SC") || self.version == 3 {
                text.push_str(", supplementary characters");
            }
            if self.version == 3 {
                text.push_str(&format!(", variation selector {}", sensitive(self.has("VSS"))));
            }
        }
        if self.utf8 {
            text.push_str(", UTF8");
        }
        if self.name.starts_with("SQL_") {
            text.push_str(&format!(" for Unicode Data, SQL Server Sort Order {} on Code Page {} for non-Unicode Data",
                self.sort_order, self.code_page));
        }
        text
    }

    /// COLLATIONPROPERTY with `ComparisonStyle`.
    pub fn comparison_style(&self) -> i32 {
        if self.is_binary() {
            return 0;
        }
        i32::from(self.has("CI")) | i32::from(self.has("AI")) << 1
            | i32::from(!self.has("KS")) << 16 | i32::from(!self.has("WS")) << 17
    }

    /// The five bytes of a TDS type description.
    pub fn wire(&self) -> [u8; 5] {
        let flag = |on: bool, bit: u32| u32::from(on) << bit;
        let text = !self.is_binary();
        let value = self.lcid & 0xf_ffff
            | flag(self.has("CI"), 20) | flag(self.has("AI"), 21)
            | flag(text && !self.has("KS"), 22) | flag(text && !self.has("WS"), 23)
            | flag(self.has("BIN"), 24) | flag(self.has("BIN2"), 25)
            | flag(self.utf8, 26) | u32::from(self.version) << 28;
        let [a, b, c, d] = value.to_le_bytes();
        [a, b, c, d, self.sort_id()]
    }

    /// The code page of text from a client, `None` for UTF-8.
    pub fn sent_page(bytes: &[u8]) -> Option<&'static CodePage> {
        let &[a, b, c, d, sort_id] = bytes else { return Some(CodePage::latin1()) };
        if d & 4 != 0 {
            return None;
        }
        let lcid = u32::from_le_bytes([a, b, c, 0]) & 0xf_ffff;
        if lcid == 1033 && matches!(sort_id, 0 | 52) {
            return Some(CodePage::latin1());
        }
        let sort = format!("={sort_id}");
        let page = FAMILIES.iter().find_map(|[family, code_page, id, _, kind, _]| {
            let same = if sort_id == 0 {
                !family.starts_with("SQL_")
            } else {
                kind.split(' ').any(|pair| pair.ends_with(&sort))
            };
            (same && id.parse() == Ok(lcid)).then(|| code_page.parse().ok()).flatten()
        });
        Some(page.and_then(CodePage::find).unwrap_or_else(CodePage::latin1))
    }

    /// The collation and the code page of text for a client. Double-byte pages
    /// have no table here, so their text goes out in the default code page.
    pub fn transport(&self) -> ([u8; 5], Option<&'static CodePage>) {
        match self.page() {
            None if !self.utf8 => (DEFAULT_WIRE, Some(CodePage::latin1())),
            page => (self.wire(), page),
        }
    }

    /// `None` for UTF-8 and double-byte pages, which keep every character.
    pub fn page(&self) -> Option<&'static CodePage> {
        CodePage::find(self.code_page)
    }
}

/// The server's spelling of a collation name.
pub fn canonical_collation_name(raw: &str) -> Option<&'static str> {
    CollationInfo::find(raw).map(|info| info.name)
}

/// ANSI / SQL Server string comparison trims trailing ASCII spaces (`'abc' == 'abc   '`).
pub fn trim_trailing_spaces(s: &str) -> &str {
    s.trim_end_matches(' ')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compare(name: &str, a: &str, b: &str) -> Ordering {
        Collation::from_name(name).unwrap().compare(a, b)
    }

    fn sorted(name: &str, words: &str) -> String {
        let rules = Collation::from_name(name).unwrap();
        let mut words: Vec<&str> = words.split(' ').collect();
        words.sort_by(|a, b| rules.compare(a, b));
        for pair in words.windows(2) {
            assert_eq!(rules.compare(pair[0], pair[1]), rules.key(pair[0]).cmp(&rules.key(pair[1])), "{pair:?}");
        }
        words.join(" ")
    }

    #[test]
    fn letters_have_the_order_of_the_server() {
        assert_eq!(sorted("Turkish_CI_AS", "zil şal sel ünal ulu örs on ince ılık hız dağ çay cam"),
            "cam çay dağ hız ılık ince on örs sel şal ulu ünal zil");
        assert_eq!(sorted("SQL_Latin1_General_CP1_CI_AS", "zil sel çay cam cb straßf strasse straße aet æs aes"),
            "aes æs aet cam çay cb sel strasse straße straßf zil");
        assert_eq!(sorted("Latin1_General_CS_AS", "ac Áb áb AB A-b Ab aB a-b ab aa"), "aa ab a-b aB Ab A-b AB áb Áb ac");
        assert_eq!(sorted("SQL_Latin1_General_CP1_CS_AS", "ac áb Áb ab aB Ab AB aa a-b A-b"),
            "A-b a-b aa AB Ab aB ab Áb áb ac");
        assert_eq!(sorted("Czech_CI_AS", "i ch cha hz h cz cH"), "cH cz h hz ch cha i");
        assert_eq!(sorted("Danish_Norwegian_CI_AS", "aab åb aa å øa z az aA"), "aA az z øa å aa åb aab");
        assert_eq!(sorted("Estonian_CI_AS", "z t u s"), "s z t u");
    }

    #[test]
    fn ci_as_trailing_spaces_and_unicode() {
        let compare = |a, b| compare(DEFAULT_COLLATION, a, b);
        assert_eq!(compare("ilyas", "ILYAS   "), Ordering::Equal);
        assert_ne!(compare("İlyas", "ilyas"), Ordering::Equal);
        assert_eq!(compare("ÜBER", "über  "), Ordering::Equal);
        assert_eq!(compare("abc", "abd"), Ordering::Less);
        assert_eq!(compare("  abc", "abc  "), Ordering::Less);
    }

    #[test]
    fn letters_stand_for_others_and_marks_join_them() {
        for (a, b, equal) in [("straße", "STRASSE", true), ("æ", "ae", true), ("e\u{301}", "é", true), ("é", "e", false),
            ("ａ", "a", true), ("あ", "ア", true), ("a\u{ad}b", "ab", false)] {
            assert_eq!(compare("Latin1_General_CI_AS", a, b).is_eq(), equal, "{a} {b}");
        }
        assert!(compare("Latin1_General_CI_AI", "é", "E").is_eq());
        assert!(compare("Latin1_General_CS_AI", "é", "E").is_ne());
        assert!(compare("Latin1_General_CI_AS_KS", "あ", "ア").is_ne());
        assert!(compare("Latin1_General_CI_AS_WS", "ａ", "a").is_ne());
    }

    #[test]
    fn collations_have_the_names_and_wire_form_of_the_server() {
        let wire = |name: &str| CollationInfo::find(name).map(|info| (info.name, info.code_page, info.wire()));
        assert_eq!(wire("sql_latin1_general_cp1_ci_as"), Some((DEFAULT_COLLATION, 1252, [0x09, 0x04, 0xd0, 0x00, 0x34])));
        assert_eq!(wire("TURKISH_CI_AS"), Some(("Turkish_CI_AS", 1254, [0x1f, 0x04, 0xd0, 0x00, 0x00])));
        assert_eq!(wire("Turkish_100_CI_AS_SC_UTF8"), Some(("Turkish_100_CI_AS_SC_UTF8", 65001, [0x1f, 0x04, 0xd0, 0x24, 0x00])));
        assert_eq!(wire("German_PhoneBook_CI_AI"), Some(("German_PhoneBook_CI_AI", 1252, [0x07, 0x04, 0xf1, 0x00, 0x00])));
        assert_eq!(wire("Latin1_General_100_BIN2_UTF8"), Some(("Latin1_General_100_BIN2_UTF8", 65001, [0x09, 0x04, 0x00, 0x26, 0x00])));
        for name in ["Turkish", "Turkish_CI", "Turkish_CI_AS_SC", "Klingon_CI_AS", "", "Latin1_General_CI_AS_WS_KS"] {
            assert_eq!(canonical_collation_name(name), None, "{name}");
        }
    }

    #[test]
    fn turkish_cs_and_bin2_collations() {
        assert!(compare("Turkish_CI_AS", "İSTANBUL", "istanbul  ").is_eq());
        assert!(compare("Turkish_CI_AS", "ISPARTA", "ısparta").is_eq());
        assert!(compare("Turkish_CI_AS", "I", "i").is_ne());
        assert!(compare("Latin1_General_CS_AS", "abc   ", "abc").is_eq());
        assert!(compare("Latin1_General_CS_AS", "Abc", "abc").is_ne());
        assert!(compare("Latin1_General_BIN2", "abc ", "abc").is_eq());
        assert!(compare("Latin1_General_BIN2", "Abc", "abc").is_ne());
    }

    #[test]
    fn fold_places_and_map_case_preserve_collation_semantics() {
        let default = Collation::default();
        assert_eq!(default.fold("Hello World"), default.fold("HELLO WORLD"));
        assert_ne!(default.fold("é"), default.fold("e"));
        assert_eq!(default.pattern_char('😀'), '😀');

        let ci_ai = Collation::from_name("Latin1_General_CI_AI").unwrap();
        assert_eq!(ci_ai.fold("Café"), ci_ai.fold("CAFE"));

        let tr = Collation::turkish();
        assert_eq!(tr.fold("İSTANBUL"), tr.fold("istanbul"));
        assert_eq!(tr.fold("ISPARTA"), tr.fold("ısparta"));
        assert_ne!(tr.fold("I"), tr.fold("i"));

        // map_case ASCII fast-path and Turkish/non-ASCII paths
        assert_eq!(map_case(default.case_rules(), "abcXYZ123", true), "ABCXYZ123");
        assert_eq!(map_case(default.case_rules(), "abcXYZ123", false), "abcxyz123");
        assert_eq!(map_case(tr.case_rules(), "istanbul", true), "İSTANBUL");
        assert_eq!(map_case(tr.case_rules(), "ISPARTA", false), "ısparta");
        assert_eq!(map_case(default.case_rules(), "café", true), "CAFÉ");
        assert_eq!(map_case(default.case_rules(), "CAFÉ", false), "café");
    }

    #[test]
    fn unicode_word_order_agrees_with_owned_planner_keys() {
        let words = ["", " ", "1", "10", "'1", "-10", "1-0", "0", "--1", "a", "a b", "A  ", "é", "e\u{301}", "ß", "ss", "Ab",
            "ab", "a-b", "a'b", "ab-", "a--b", "\0", "İ", "İ-1", "a😀b", "a.b", "a_b", "a+b"];
        for name in [UNICODE_WORD, "Latin1_General_CS_AS", "Hungarian_CI_AI", DEFAULT_COLLATION] {
            let rules = Collation::from_name(name).unwrap();
            for a in words {
                for b in words {
                    assert_eq!(rules.compare(a, b), rules.key(a).cmp(&rules.key(b)), "{name}: {a:?}, {b:?}");
                }
            }
        }
    }
}
