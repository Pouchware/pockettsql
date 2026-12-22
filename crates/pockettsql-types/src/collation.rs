use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};

use crate::code_page::CodePage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Collation {
    #[default]
    SqlLatin1GeneralCp1CiAs,
    UnicodeWordCiAs,
    SqlLatin1GeneralCp1CiAi,
    SqlLatin1GeneralCp1CsAs,
    Latin1General100CiAs,
    Latin1General100CiAsSc,
    Latin1General100CiAsUtf8,
    Latin1GeneralBin2,
    TurkishCiAs,
    TurkishCiAsUtf8,
    TurkishCsAs,
}

impl Collation {
    /// The rules of the current database.
    pub fn of_database() -> Self {
        other_database_collation().and_then(|info| Self::from_name(info.name)).unwrap_or_default()
    }

    /// Width of `varchar` text in bytes.
    pub fn varchar_bytes(self, text: &str) -> usize {
        if matches!(self, Self::Latin1General100CiAsUtf8 | Self::TurkishCiAsUtf8) || text.is_ascii() {
            text.len()
        } else {
            text.encode_utf16().count()
        }
    }

    /// The comparison rules of a collation. Languages without their own rules
    /// here compare like Latin1.
    pub fn from_name(raw: &str) -> Option<Self> {
        let info = CollationInfo::find(raw)?;
        let name = info.name;
        let has = |part: &str| name.contains(part);
        let turkish = ["Turkish", "Azeri_Latin"].iter().any(|p| name.starts_with(p)) || has("_CP1254_");
        Some(if has("_BIN") {
            Self::Latin1GeneralBin2
        } else if has("_CS_") {
            if turkish { Self::TurkishCsAs } else { Self::SqlLatin1GeneralCp1CsAs }
        } else if has("_CI_AI") {
            Self::SqlLatin1GeneralCp1CiAi
        } else if turkish {
            if info.utf8 { Self::TurkishCiAsUtf8 } else { Self::TurkishCiAs }
        } else if info.utf8 {
            Self::Latin1General100CiAsUtf8
        } else if has("_SC") || has("_140_") || has("_160_") {
            Self::Latin1General100CiAsSc
        } else if name == DEFAULT_COLLATION {
            Self::SqlLatin1GeneralCp1CiAs
        } else {
            Self::Latin1General100CiAs
        })
    }

    pub fn supplementary_characters(self) -> bool {
        matches!(self, Self::Latin1General100CiAsSc | Self::Latin1General100CiAsUtf8 | Self::TurkishCiAsUtf8)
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
        matches!(self, Self::TurkishCiAs | Self::TurkishCiAsUtf8 | Self::TurkishCsAs)
    }

    /// Case conversion preserves spaces and applies even for case-sensitive
    /// comparisons. Comparison keys and accent folding are separate operations.
    pub fn map_case(self, text: &str, upper: bool) -> String {
        if !self.uses_turkish_casing() {
            return if upper { text.to_uppercase() } else { text.to_lowercase() };
        }
        let mut result = String::with_capacity(text.len());
        for c in text.chars() {
            match (upper, c) {
                (true, 'i') => result.push('İ'),
                (true, 'ı') => result.push('I'),
                (false, 'I') => result.push('ı'),
                (false, 'İ') => result.push('i'),
                (true, _) => result.extend(c.to_uppercase()),
                (false, _) => result.extend(c.to_lowercase()),
            }
        }
        result
    }

    /// Fold text without trimming. Pattern matching retains literal spaces.
    pub fn fold(self, s: &str) -> String {
        match self {
            Self::UnicodeWordCiAs | Self::SqlLatin1GeneralCp1CiAs | Self::Latin1General100CiAs
            | Self::Latin1General100CiAsSc | Self::Latin1General100CiAsUtf8 if s.is_ascii() =>
                s.to_ascii_lowercase(),
            Self::UnicodeWordCiAs | Self::SqlLatin1GeneralCp1CiAs | Self::Latin1General100CiAs
            | Self::Latin1General100CiAsSc | Self::Latin1General100CiAsUtf8 =>
                s.chars().flat_map(char::to_lowercase).collect(),
            Self::SqlLatin1GeneralCp1CiAi => accent_insensitive_chars(s).collect(),
            Self::TurkishCiAs | Self::TurkishCiAsUtf8 => s.chars().map(turkish_lower).collect(),
            _ => s.to_owned(),
        }
    }

    // LIKE consumes one input character per literal or wildcard. Escape
    // handling and bracket syntax must be parsed before case folding.
    pub(crate) fn pattern_char(self, c: char) -> char {
        match self {
            Self::TurkishCiAs | Self::TurkishCiAsUtf8 => turkish_lower(c),
            Self::SqlLatin1GeneralCp1CiAi => fold_ci_ai_char(c),
            Self::UnicodeWordCiAs | Self::SqlLatin1GeneralCp1CiAs | Self::Latin1General100CiAs
            | Self::Latin1General100CiAsSc | Self::Latin1General100CiAsUtf8 if c.is_ascii() =>
                c.to_ascii_lowercase(),
            Self::UnicodeWordCiAs | Self::SqlLatin1GeneralCp1CiAs | Self::Latin1General100CiAs
            | Self::Latin1General100CiAsSc | Self::Latin1General100CiAsUtf8 =>
                c.to_lowercase().next().unwrap_or(c),
            _ => c,
        }
    }

    pub fn key(self, s: &str) -> String {
        if self == Self::UnicodeWordCiAs { return word_weights(s).collect(); }
        self.fold(trim_trailing_spaces(s))
    }


    pub fn name(&self) -> &'static str {
        match self {
            Collation::UnicodeWordCiAs | Collation::SqlLatin1GeneralCp1CiAs => "SQL_Latin1_General_CP1_CI_AS",
            Collation::SqlLatin1GeneralCp1CiAi => "SQL_Latin1_General_CP1_CI_AI",
            Collation::SqlLatin1GeneralCp1CsAs => "SQL_Latin1_General_CP1_CS_AS",
            Collation::Latin1General100CiAs => "Latin1_General_100_CI_AS",
            Collation::Latin1General100CiAsSc => "Latin1_General_100_CI_AS_SC",
            Collation::Latin1General100CiAsUtf8 => "Latin1_General_100_CI_AS_SC_UTF8",
            Collation::Latin1GeneralBin2 => "Latin1_General_BIN2",
            Collation::TurkishCiAs => "Turkish_CI_AS",
            Collation::TurkishCiAsUtf8 => "Turkish_100_CI_AS_SC_UTF8",
            Collation::TurkishCsAs => "Turkish_CS_AS",
        }
    }
}

/// SQL Latin1 uses word sorting for Unicode operands. Keep this separate
/// from the ANSI comparator registered on existing SQLite indexes.
pub const UNICODE_WORD: &str = "TSQL_UNICODE_WORD_CI_AS";

pub fn comparison_name<'a>(name: &'a str, ty: &crate::SqlType) -> &'a str {
    if name == "SQL_Latin1_General_CP1_CI_AS" && matches!(ty, crate::SqlType::NChar(_) | crate::SqlType::NVarChar(_)) {
        UNICODE_WORD
    } else {
        name
    }
}

// ASCII weights under the Unicode SQL Latin1 profile. Non-ASCII letters
// retain the existing lowercase fallback until full locale tables exist.
const PUNCTUATION: &[u8] = br##" !"#$%&()*,./:;?@[\]^_`{|}~+<=>"##;

fn primary(c: char) -> char {
    if c.is_ascii_punctuation()
        && let Some((weight, _)) = (33u8..).zip(PUNCTUATION).find(|(_, p)| char::from(**p) == c)
    {
        return char::from(weight);
    }
    if c.is_ascii_digit() {
        return char::from_u32(65 + u32::from(c) - u32::from('0')).unwrap_or(c);
    }
    if c <= ' ' { return char::from_u32(c as u32 + 1).unwrap_or(c); }
    c
}

fn word_weights(text: &str) -> impl Iterator<Item = char> + '_ {
    let text = trim_trailing_spaces(text);
    let letters = text.chars().filter(|c| !matches!(c, '-' | '\''))
        .flat_map(char::to_lowercase).map(primary);
    // A secondary run distinguishes equal primary strings by the position
    // and identity of each deferred mark. Fixed-width big-endian positions
    // preserve order when planner keys are compared as UTF-8.
    let marks = text.chars().flat_map(char::to_lowercase).enumerate()
        .filter(|(_, c)| matches!(c, '\'' | '-'))
        .flat_map(|(i, c)| (i as u64).to_be_bytes().into_iter().map(char::from)
            .chain(std::iter::once(c)));
    letters.chain(std::iter::once('\0')).chain(marks)
}

pub fn compare_unicode_word(a: &str, b: &str) -> Ordering {
    let left = trim_trailing_spaces(a).as_bytes();
    let right = trim_trailing_spaces(b).as_bytes();
    // For ASCII letters and digits the primary ordering is identical to
    // folded byte order. A deferred mark may change the result even at the
    // end of a prefix, so restart on any other character.
    for (&x, &y) in left.iter().zip(right) {
        if !x.is_ascii_alphanumeric() || !y.is_ascii_alphanumeric() {
            return word_weights(a).cmp(word_weights(b));
        }
        let ord = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
        if ord != Ordering::Equal { return ord; }
    }
    if left.len() == right.len() { return Ordering::Equal; }
    word_weights(a).cmp(word_weights(b))
}

pub const DEFAULT_COLLATION: &str = "SQL_Latin1_General_CP1_CI_AS";

/// The properties of a collation of SQL Server.
#[derive(Debug, PartialEq, Eq)]
pub struct CollationInfo {
    /// The name as the server writes it.
    pub name: &'static str,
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

/// The code page of literals and variables. `None` keeps every character.
pub fn database_page() -> Option<&'static CodePage> {
    DATABASE.get().map_or_else(|| Some(CodePage::latin1()), CollationInfo::page)
}

/// A request moves between threads and can run requests in other databases.
/// The guard brings the outer database back.
#[must_use]
pub struct DatabaseCollation(Option<&'static CollationInfo>, std::marker::PhantomData<*const ()>);

impl DatabaseCollation {
    pub fn enter(info: &'static CollationInfo) -> Self {
        let outer = DATABASE.get();
        Self::change(info);
        Self(outer, std::marker::PhantomData)
    }

    /// `USE` changes the database of the request that runs.
    pub fn change(info: &'static CollationInfo) {
        DATABASE.set((info.name != DEFAULT_COLLATION).then_some(info));
    }
}

impl Drop for DatabaseCollation {
    fn drop(&mut self) {
        DATABASE.set(self.0);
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

impl CollationInfo {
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
            "DATABASE_DEFAULT" | "DEFAULT" => return Some(database_collation()),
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

/// Compare two strings using SQL Server `SQL_Latin1_General_CP1_CI_AS` semantics:
/// case-insensitive (Unicode-aware lowercase folding) and trailing-space-insensitive.
pub fn compare_ci_as(a: &str, b: &str) -> Ordering {
    let ta = trim_trailing_spaces(a);
    let tb = trim_trailing_spaces(b);

    // Fast ASCII path
    if ta.is_ascii() && tb.is_ascii() {
        for (ba, bb) in ta.bytes().zip(tb.bytes()) {
            let ca = ba.to_ascii_lowercase();
            let cb = bb.to_ascii_lowercase();
            if ca != cb {
                return ca.cmp(&cb);
            }
        }
        return ta.len().cmp(&tb.len());
    }

    let mut ia = ta.chars().flat_map(|c| c.to_lowercase());
    let mut ib = tb.chars().flat_map(|c| c.to_lowercase());
    loop {
        match (ia.next(), ib.next()) {
            (Some(ca), Some(cb)) => {
                if ca != cb {
                    return ca.cmp(&cb);
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

/// Case-sensitive, accent-sensitive, ANSI trailing-space-trimmed comparison (`*_CS_AS`).
pub fn compare_cs_as(a: &str, b: &str) -> Ordering {
    trim_trailing_spaces(a).cmp(trim_trailing_spaces(b))
}

fn fold_ci_ai_char(c: char) -> char {
    let folded = match c {
        'À'..='Å' | 'à'..='å' | 'Ā'..='Ą' | 'ā'..='ą' => 'a',
        'Ç' | 'ç' | 'Ć'..='Č' | 'ć'..='č' => 'c',
        'Ď' | 'ď' | 'Đ' | 'đ' => 'd',
        'È'..='Ë' | 'è'..='ë' | 'Ē'..='Ě' | 'ē'..='ě' => 'e',
        'Ĝ'..='Ģ' | 'ĝ'..='ģ' => 'g',
        'Ĥ'..='Ħ' | 'ĥ'..='ħ' => 'h',
        'Ì'..='Ï' | 'ì'..='ï' | 'Ĩ'..='İ' | 'ĩ'..='ı' => 'i',
        'Ĵ' | 'ĵ' => 'j',
        'Ķ' | 'ķ' => 'k',
        'Ĺ'..='Ł' | 'ĺ'..='ł' => 'l',
        'Ñ' | 'ñ' | 'Ń'..='Ň' | 'ń'..='ň' => 'n',
        'Ò'..='Ö' | 'Ø' | 'ò'..='ö' | 'ø' | 'Ō'..='Ő' | 'ō'..='ő' => 'o',
        'Ŕ'..='Ř' | 'ŕ'..='ř' => 'r',
        'Ś'..='Š' | 'ś'..='š' => 's',
        'Ţ'..='Ŧ' | 'ţ'..='ŧ' => 't',
        'Ù'..='Ü' | 'ù'..='ü' | 'Ũ'..='Ű' | 'ũ'..='ű' => 'u',
        'Ŵ' | 'ŵ' => 'w',
        'Ý' | 'Ÿ' | 'ý' | 'ÿ' | 'Ŷ' | 'ŷ' => 'y',
        'Ź'..='Ž' | 'ź'..='ž' => 'z',
        other => other,
    };
    folded.to_lowercase().next().unwrap_or(folded)
}

/// Case-insensitive, accent-insensitive comparison (`SQL_Latin1_General_CP1_CI_AI`).
pub fn compare_ci_ai(a: &str, b: &str) -> Ordering {
    let ta = trim_trailing_spaces(a);
    let tb = trim_trailing_spaces(b);
    accent_insensitive_chars(ta).cmp(accent_insensitive_chars(tb))
}

fn accent_insensitive_chars(s: &str) -> impl Iterator<Item = char> + '_ {
    s.chars()
        .filter(|c| !('\u{0300}'..='\u{036F}').contains(c))
        .map(fold_ci_ai_char)
}

/// Codepoint binary comparison (`*_BIN2`) — ignores trailing ASCII spaces and preserves case.
pub fn compare_bin2(a: &str, b: &str) -> Ordering {
    trim_trailing_spaces(a)
        .as_bytes()
        .cmp(trim_trailing_spaces(b).as_bytes())
}

fn turkish_lower(c: char) -> char {
    match c {
        'I' => 'ı',
        'İ' => 'i',
        'Ç' => 'ç',
        'Ğ' => 'ğ',
        'Ö' => 'ö',
        'Ş' => 'ş',
        'Ü' => 'ü',
        other => other.to_lowercase().next().unwrap_or(other),
    }
}

/// Turkish `Turkish_CI_AS`: `I` <-> `ı`, `İ` <-> `i`, trailing spaces trimmed.
pub fn compare_turkish_ci_as(a: &str, b: &str) -> Ordering {
    let ta = trim_trailing_spaces(a);
    let tb = trim_trailing_spaces(b);
    let mut ia = ta.chars().map(turkish_lower);
    let mut ib = tb.chars().map(turkish_lower);
    loop {
        match (ia.next(), ib.next()) {
            (Some(ca), Some(cb)) => {
                if ca != cb {
                    return ca.cmp(&cb);
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

/// Turkish `Turkish_CS_AS`: case-sensitive, trailing spaces trimmed.
pub fn compare_turkish_cs_as(a: &str, b: &str) -> Ordering {
    trim_trailing_spaces(a).cmp(trim_trailing_spaces(b))
}

pub fn eq_ci_as(a: &str, b: &str) -> bool {
    compare_ci_as(a, b) == Ordering::Equal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_as_trailing_spaces_and_unicode() {
        assert_eq!(compare_ci_as("ilyas", "ILYAS   "), Ordering::Equal);
        assert_ne!(compare_ci_as("İlyas", "ilyas"), Ordering::Equal);
        assert_eq!(compare_ci_as("ÜBER", "über  "), Ordering::Equal);
        assert_eq!(compare_ci_as("abc", "abd"), Ordering::Less);
        assert_eq!(compare_ci_as("  abc", "abc  "), Ordering::Less);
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
        assert_eq!(compare_turkish_ci_as("İSTANBUL", "istanbul  "), Ordering::Equal);
        assert_eq!(compare_turkish_ci_as("ISPARTA", "ısparta"), Ordering::Equal);
        assert_ne!(compare_turkish_ci_as("I", "i"), Ordering::Equal);
        assert_eq!(compare_cs_as("abc   ", "abc"), Ordering::Equal);
        assert_ne!(compare_cs_as("Abc", "abc"), Ordering::Equal);
        assert_eq!(compare_bin2("abc ", "abc"), Ordering::Equal);
        assert_ne!(compare_bin2("Abc", "abc"), Ordering::Equal);
    }
}

#[test]
fn unicode_word_order_agrees_with_owned_planner_keys() {
    let words = ["", " ", "1", "10", "'1", "-10", "1-0", "0", "--1", "a", "a b", "A  ",
        "ab", "a-b", "a'b", "ab-", "a--b", "\0", "İ", "İ-1", "a😀b", "a.b", "a_b", "a+b"];
    let key = |s| Collation::UnicodeWordCiAs.key(s);
    for a in words {
        for b in words {
            let order = compare_unicode_word(a, b);
            assert_eq!(order, key(a).cmp(&key(b)), "{a:?}, {b:?}");
            assert_eq!(order.is_eq(), compare_ci_as(a, b).is_eq(), "{a:?}, {b:?}");
        }
    }
}
