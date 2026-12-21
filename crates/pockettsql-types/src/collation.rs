use std::cmp::Ordering;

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
    TurkishCsAs,
}

impl Collation {
    /// Width of text in the supported single-byte and UTF-8 VARCHAR domains.
    pub fn varchar_bytes(self, text: &str) -> usize {
        if self == Self::Latin1General100CiAsUtf8 || text.is_ascii() {
            text.len()
        } else {
            text.encode_utf16().count()
        }
    }

    pub fn from_name(raw: &str) -> Option<Self> {
        Some(match canonical_collation_name(raw)? {
            "SQL_Latin1_General_CP1_CI_AS" => Self::SqlLatin1GeneralCp1CiAs,
            "SQL_Latin1_General_CP1_CI_AI" => Self::SqlLatin1GeneralCp1CiAi,
            "SQL_Latin1_General_CP1_CS_AS" | "Latin1_General_CS_AS" => Self::SqlLatin1GeneralCp1CsAs,
            "Latin1_General_100_CI_AS" => Self::Latin1General100CiAs,
            "Latin1_General_100_CI_AS_SC" => Self::Latin1General100CiAsSc,
            "Latin1_General_100_CI_AS_SC_UTF8" => Self::Latin1General100CiAsUtf8,
            "Latin1_General_BIN2" | "Latin1_General_100_BIN2" => Self::Latin1GeneralBin2,
            "Turkish_CI_AS" => Self::TurkishCiAs,
            "Turkish_CS_AS" => Self::TurkishCsAs,
            _ => return None,
        })
    }

    pub fn supplementary_characters(self) -> bool {
        matches!(self, Self::Latin1General100CiAsSc | Self::Latin1General100CiAsUtf8)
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
        matches!(self, Self::TurkishCiAs | Self::TurkishCsAs)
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
            Self::TurkishCiAs => s.chars().map(turkish_lower).collect(),
            _ => s.to_owned(),
        }
    }

    // LIKE consumes one input character per literal or wildcard. Escape
    // handling and bracket syntax must be parsed before case folding.
    pub(crate) fn pattern_char(self, c: char) -> char {
        match self {
            Self::TurkishCiAs => turkish_lower(c),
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

/// Maps any supported SQL Server collation name to its registered SQLite collation name.
pub fn canonical_collation_name(raw: &str) -> Option<&'static str> {
    let clean = raw
        .trim()
        .trim_matches(|c| c == '[' || c == ']' || c == '"')
        .to_ascii_uppercase();
    match clean.as_str() {
        "SQL_LATIN1_GENERAL_CP1_CI_AS"
        | "LATIN1_GENERAL_CI_AS"
        | "DATABASE_DEFAULT"
        | "DEFAULT" => Some("SQL_Latin1_General_CP1_CI_AS"),
        "SQL_LATIN1_GENERAL_CP1_CI_AI"
        | "LATIN1_GENERAL_CI_AI"
        | "LATIN1_GENERAL_100_CI_AI"
        | "LATIN1_GENERAL_100_CI_AI_UTF8" => Some("SQL_Latin1_General_CP1_CI_AI"),
        "LATIN1_GENERAL_100_CI_AS" => Some("Latin1_General_100_CI_AS"),
        "LATIN1_GENERAL_100_CI_AS_SC" => Some("Latin1_General_100_CI_AS_SC"),
        // The shorter UTF8 alias is present in existing physical schemas.
        "LATIN1_GENERAL_100_CI_AS_UTF8" | "LATIN1_GENERAL_100_CI_AS_SC_UTF8" => {
            Some("Latin1_General_100_CI_AS_SC_UTF8")
        }
        "SQL_LATIN1_GENERAL_CP1_CS_AS" => Some("SQL_Latin1_General_CP1_CS_AS"),
        "LATIN1_GENERAL_CS_AS" | "LATIN1_GENERAL_100_CS_AS" => Some("Latin1_General_CS_AS"),
        "LATIN1_GENERAL_BIN2" => Some("Latin1_General_BIN2"),
        "LATIN1_GENERAL_BIN"
        | "SQL_LATIN1_GENERAL_CP1_BIN"
        | "LATIN1_GENERAL_100_BIN"
        | "TURKISH_BIN"
        | "TURKISH_BIN2"
        | "TURKISH_100_BIN"
        | "TURKISH_100_BIN2"
        | "C"
        | "POSIX" => Some("Latin1_General_BIN2"),
        "LATIN1_GENERAL_100_BIN2" | "SQL_LATIN1_GENERAL_CP1_BIN2" | "BIN" | "BIN2" => {
            Some("Latin1_General_100_BIN2")
        }
        "TURKISH_CI_AS" | "TURKISH_100_CI_AS" | "SQL_LATIN1_GENERAL_CP1254_CI_AS" => {
            Some("Turkish_CI_AS")
        }
        "TURKISH_CS_AS" | "TURKISH_100_CS_AS" | "SQL_LATIN1_GENERAL_CP1254_CS_AS" => {
            Some("Turkish_CS_AS")
        }
        other => canonical_windows_or_sql_collation(other),
    }
}

fn canonical_windows_or_sql_collation(upper: &str) -> Option<&'static str> {
    if upper.is_empty()
        || !upper
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let is_turkish = upper.contains("TURKISH") || upper.contains("_CP1254_");
    let mut base = upper;
    loop {
        let mut changed = false;
        for suffix in ["_UTF8", "_SC", "_KS", "_WS", "_KI", "_WI"] {
            if let Some(stripped) = base.strip_suffix(suffix) {
                base = stripped;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    if base.ends_with("_BIN2") {
        Some("Latin1_General_100_BIN2")
    } else if base.ends_with("_BIN") {
        Some("Latin1_General_BIN2")
    } else if base.ends_with("_CI_AI") {
        Some("SQL_Latin1_General_CP1_CI_AI")
    } else if base.ends_with("_CI_AS") {
        if is_turkish {
            Some("Turkish_CI_AS")
        } else if upper.contains("_UTF8") {
            Some("Latin1_General_100_CI_AS_SC_UTF8")
        } else {
            Some("SQL_Latin1_General_CP1_CI_AS")
        }
    } else if base.ends_with("_CS_AS") || base.ends_with("_CS_AI") {
        if is_turkish {
            Some("Turkish_CS_AS")
        } else if upper.starts_with("SQL_") {
            Some("SQL_Latin1_General_CP1_CS_AS")
        } else {
            Some("Latin1_General_CS_AS")
        }
    } else {
        None
    }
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
