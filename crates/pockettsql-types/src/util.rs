//! Shared T-SQL utility helpers (SQLite quoting, XML escaping, LIKE/PATINDEX matching, CSV splitting).

/// Double-quote an identifier for SQLite SQL, escaping embedded `"` as `""`.
pub fn sqlite_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Escape XML attribute/text characters (`&`, `<`, `>`, `"`, `'`) in a single pass.
pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Escape XML text-node characters (`&`, `<`, `>`) in a single pass.
pub fn xml_escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Split a comma-separated SQL clause at top-level commas, respecting nested
/// parentheses and quoted strings/identifiers (`'...'`, `"..."`, `[...]`).
pub fn split_top_level_csv(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_bracket = false;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 1;
                } else {
                    in_single = false;
                }
            }
        } else if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 1;
                } else {
                    in_double = false;
                }
            }
        } else if in_bracket {
            if b == b']' {
                if i + 1 < bytes.len() && bytes[i + 1] == b']' {
                    i += 1;
                } else {
                    in_bracket = false;
                }
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'[' => in_bracket = true,
                b'(' => depth += 1,
                b')' => depth = (depth - 1).max(0),
                b',' if depth == 0 => {
                    let piece = s[start..i].trim();
                    if !piece.is_empty() {
                        out.push(piece);
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

#[derive(Debug, Clone)]
enum LikeToken {
    Percent,
    AnyChar,
    Literal(char),
    CharClass {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

fn compile_tsql_pattern(pat: &str, escape: Option<char>) -> Vec<LikeToken> {
    let chars: Vec<char> = pat.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if Some(ch) == escape {
            if i + 1 < chars.len() {
                out.push(LikeToken::Literal(chars[i + 1]));
                i += 2;
                continue;
            }
            out.push(LikeToken::Literal(ch));
            i += 1;
            continue;
        }
        match ch {
            '%' => {
                if !matches!(out.last(), Some(LikeToken::Percent)) {
                    out.push(LikeToken::Percent);
                }
                i += 1;
            }
            '_' => {
                out.push(LikeToken::AnyChar);
                i += 1;
            }
            '[' => {
                if let Some(close_rel) = chars[i + 1..].iter().position(|&c| c == ']') {
                    let close_idx = i + 1 + close_rel;
                    let inner = &chars[i + 1..close_idx];
                    let mut k = 0;
                    let negated = inner.first() == Some(&'^');
                    if negated {
                        k += 1;
                    }
                    let mut ranges = Vec::new();
                    while k < inner.len() {
                        if k + 2 < inner.len() && inner[k + 1] == '-' {
                            let a = inner[k];
                            let b = inner[k + 2];
                            ranges.push((a.min(b), a.max(b)));
                            k += 3;
                        } else {
                            let a = inner[k];
                            ranges.push((a, a));
                            k += 1;
                        }
                    }
                    out.push(LikeToken::CharClass { negated, ranges });
                    i = close_idx + 1;
                } else {
                    out.push(LikeToken::Literal('['));
                    i += 1;
                }
            }
            other => {
                out.push(LikeToken::Literal(other));
                i += 1;
            }
        }
    }
    out
}

/// Without Unicode operands the blanks after the match are not significant.
fn match_like_tokens(text: &[char], pat: &[LikeToken], collation: crate::Collation, ignore_blanks: bool) -> bool {
    let m = pat.len();
    let blanks = if ignore_blanks { text.iter().rev().take_while(|c| **c == ' ').count() } else { 0 };
    let mut dp = vec![false; m + 1];
    dp[0] = true;
    for j in 0..m {
        if matches!(pat[j], LikeToken::Percent) {
            dp[j + 1] = dp[j];
        }
    }
    let mut next = vec![false; m + 1];
    for (position, &tc) in text.iter().enumerate() {
        if dp[m] && position + blanks >= text.len() {
            return true;
        }
        let tl = collation.pattern_char(tc);
        next.fill(false);
        for j in 0..m {
            match &pat[j] {
                LikeToken::Percent => {
                    next[j + 1] = dp[j + 1] || next[j];
                }
                LikeToken::AnyChar => {
                    next[j + 1] = dp[j];
                }
                LikeToken::Literal(c) => {
                    let pc = collation.pattern_char(*c);
                    if tl == pc {
                        next[j + 1] = dp[j];
                    }
                }
                LikeToken::CharClass { negated, ranges } => {
                    let hit = ranges.iter().any(|&(lo, hi)| {
                        let a = collation.pattern_char(lo);
                        let b = collation.pattern_char(hi);
                        tl >= a && tl <= b
                    });
                    if (hit && !negated) || (!hit && *negated) {
                        next[j + 1] = dp[j];
                    }
                }
            }
        }
        std::mem::swap(&mut dp, &mut next);
    }
    dp[m]
}

/// Full T-SQL `LIKE` matcher supporting `%`, `_`, `[a-z]`, `[^x]`, optional `ESCAPE`, and CI/CS.
pub fn tsql_like_matches(text: &str, pat: &str, escape: Option<char>, cs: bool) -> bool {
    let collation = if cs { crate::Collation::Latin1GeneralBin2 } else { crate::Collation::default() };
    like_collated(text, pat, escape, collation, false)
}

pub fn like_collated(
    text: &str, pat: &str, escape: Option<char>, collation: crate::Collation, ignore_blanks: bool,
) -> bool {
    let t: Vec<char> = text.chars().collect();
    let tokens = compile_tsql_pattern(pat, escape);
    match_like_tokens(&t, &tokens, collation, ignore_blanks)
}

/// Full T-SQL `PATINDEX(pattern, text)` returning 1-based start position or 0 if not found.
pub fn tsql_patindex_pos(pat: &str, text: &str, ignore_blanks: bool) -> i64 {
    let t: Vec<char> = text.chars().collect();
    let tokens = compile_tsql_pattern(pat, None);
    let mut end_start = tokens.len();
    let has_trail_pct = matches!(tokens.last(), Some(LikeToken::Percent));
    if has_trail_pct && end_start > 0 {
        end_start -= 1;
    }
    let has_lead_pct = matches!(tokens.first(), Some(LikeToken::Percent));
    let core_start = if has_lead_pct { 1 } else { 0 };
    if core_start > end_start {
        return i64::from(!t.is_empty());
    }
    let core = &tokens[core_start..end_start];
    // An empty pattern matches a value of blanks, but not an empty value.
    if core.is_empty() && ignore_blanks && !t.is_empty() && t.iter().all(|c| *c == ' ') {
        return 1;
    }
    let max_start = if has_lead_pct { t.len() } else { 0 };
    for start in 0..=max_start {
        if !has_trail_pct {
            if match_like_tokens(&t[start..], core, crate::Collation::default(), ignore_blanks) {
                return (start + 1) as i64;
            }
        } else {
            for end in start..=t.len() {
                if match_like_tokens(&t[start..end], core, crate::Collation::default(), false) {
                    return (start + 1) as i64;
                }
            }
        }
    }
    0
}

/// Linear search with memory proportional to the pattern. Count source
/// units, never UTF-8 bytes of a normalized copy. Visit non-overlapping
/// half-open intervals until the consumer declines the next match.
fn visit_matches<T: Eq>(
    pattern: &[T], input: impl Iterator<Item = (T, usize)>, skip: usize,
    mut visit: impl FnMut(usize, usize) -> bool,
) {
    if pattern.is_empty() {
        return;
    }
    if let [single] = pattern {
        let mut position = 0;
        for (key, width) in input {
            if position >= skip && key == *single && !visit(position, position + width) {
                return;
            }
            position += width;
        }
        return;
    }
    let mut prefix = vec![0; pattern.len()];
    let mut matched = 0;
    for i in 1..pattern.len() {
        while matched > 0 && pattern[matched] != pattern[i] {
            matched = prefix[matched - 1];
        }
        if pattern[matched] == pattern[i] {
            matched += 1;
        }
        prefix[i] = matched;
    }
    matched = 0;
    let mut position = 0;
    let mut offsets = vec![0; pattern.len()];
    for (i, (key, width)) in input.enumerate() {
        let slot = i % pattern.len();
        offsets[slot] = position;
        position += width;
        if offsets[slot] < skip {
            continue;
        }
        while matched > 0 && pattern[matched] != key {
            matched = prefix[matched - 1];
        }
        if pattern[matched] == key {
            matched += 1;
            if matched == pattern.len() {
                if !visit(offsets[(slot + 1) % pattern.len()], position) {
                    return;
                }
                matched = 0;
            }
        }
    }
}

fn locate<T: Eq>(pattern: &[T], input: impl Iterator<Item = (T, usize)>, start: i64) -> usize {
    let Ok(skip) = usize::try_from(start.max(1) - 1) else { return 0 };
    let mut result = 0;
    visit_matches(pattern, input, skip, |start, _| {
        result = start + 1;
        false
    });
    result
}

/// Feed complete characters into a bounded SQL text result. Stop accepting
/// pieces at the first character that cannot fit, even across splice boundaries.
fn collect_text(
    initial: usize, coll: crate::Collation, result: &crate::SqlType,
    build: impl FnOnce(&mut dyn FnMut(&str) -> bool),
) -> String {
    use crate::SqlType;
    let mut remaining = match result {
        SqlType::NVarChar(Some(n)) | SqlType::VarChar(Some(n)) => usize::from(*n),
        _ => usize::MAX,
    };
    let mut output = String::with_capacity(initial.min(remaining));
    let mut emit = |piece: &str| {
        if remaining == usize::MAX {
            output.push_str(piece);
            return true;
        }
        for c in piece.chars() {
            let width = match result {
                SqlType::NVarChar(_) => c.len_utf16(),
                _ if coll == crate::Collation::Latin1General100CiAsUtf8 => c.len_utf8(),
                _ => 1,
            };
            let Some(left) = remaining.checked_sub(width) else { return false };
            remaining = left;
            output.push(c);
        }
        remaining != 0
    };
    build(&mut emit);
    output
}

pub fn concat_text<'a>(
    pieces: impl Iterator<Item = &'a str>, separator: &str, coll: crate::Collation, result: &crate::SqlType,
) -> String {
    collect_text(0, coll, result, |emit| {
        for (i, piece) in pieces.enumerate() {
            if (i != 0 && !emit(separator)) || !emit(piece) { break; }
        }
    })
}

pub fn splice_text(
    prefix: &str, replacement: &str, suffix: &str, coll: crate::Collation, result: &crate::SqlType,
) -> String {
    collect_text(prefix.len().saturating_add(replacement.len()).saturating_add(suffix.len()), coll, result, |emit| {
        if emit(prefix) && emit(replacement) { emit(suffix); }
    })
}

/// Emit only the prefix that fits the result domain, even for large expansions.
pub fn replace_text(
    text: &str, from: &str, to: &str, coll: crate::Collation, result: &crate::SqlType,
) -> String {
    collect_text(text.len(), coll, result, |emit| {
        let pattern: Vec<_> = from.chars().map(|c| coll.pattern_char(c)).collect();
        let input = text.chars().map(|c| (coll.pattern_char(c), c.len_utf8()));
        let mut cursor = 0;
        visit_matches(&pattern, input, 0, |start, end| {
            if !emit(&text[cursor..start]) || !emit(to) {
                cursor = text.len();
                return false;
            }
            cursor = end;
            true
        });
        emit(&text[cursor..]);
    })
}

pub fn charindex(needle: &str, text: &str, start: i64, coll: crate::Collation) -> usize {
    let sc = coll.supplementary_characters();
    let mut chars = needle.chars();
    let Some(first) = chars.next() else { return 0 };
    if chars.as_str().is_empty() {
        let key = coll.pattern_char(first);
        return locate(&[key], text.chars().map(|c| {
            (coll.pattern_char(c), if sc { 1 } else { c.len_utf16() })
        }), start);
    }
    let pattern: Vec<_> = needle.chars().map(|c| coll.pattern_char(c)).collect();
    locate(&pattern, text.chars().map(|c| {
        (coll.pattern_char(c), if sc { 1 } else { c.len_utf16() })
    }), start)
}

pub fn binary_len(bytes: &[u8]) -> usize {
    bytes.iter().rposition(|&b| b != b' ').map_or(0, |last| last + 1)
}

pub fn binary_index(needle: &[u8], bytes: &[u8], start: i64) -> usize {
    locate(needle, bytes.iter().map(|&b| (b, 1)), start)
}

#[test]
fn charindex_matches_naive_utf16_search() {
    let mut seed = 0xbb67_ae85_84ca_a73bu64;
    let mut draw = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (seed >> 32) as u32
    };
    let alphabet = ['a', 'A', 'a', 'b', '😀', 'ı', ' '];
    for case in 0..4096 {
        let text: String = (0..draw() % 60).map(|_| alphabet[draw() as usize % alphabet.len()]).collect();
        let needle: String = (0..1 + draw() % 7).map(|_| alphabet[draw() as usize % alphabet.len()]).collect();
        let start = i64::from(draw() % 70) - 4;
        let actual = replace_text(&text, &needle, "x😀", crate::Collation::Latin1GeneralBin2,
            &crate::SqlType::NVarChar(None));
        assert_eq!(actual, text.replace(&needle, "x😀"), "replacement case {case}");
        let units = text.encode_utf16().collect::<Vec<_>>();
        let key = needle.encode_utf16().collect::<Vec<_>>();
        let expected = units.windows(key.len()).enumerate()
            .skip(usize::try_from(start.max(1) - 1).unwrap())
            .find_map(|(i, w)| (w == key).then_some(i + 1)).unwrap_or(0);
        assert_eq!(charindex(&needle, &text, start, crate::Collation::Latin1GeneralBin2),
            expected, "case {case}, {needle:?}, {text:?}, {start}");
    }
}

/// Decode one byte in the default SQL Server Latin1 code page.
pub fn cp1252_byte_to_char(b: u8) -> char {
    match b {
        0x80 => '€',
        0x82 => '‚',
        0x83 => 'ƒ',
        0x84 => '„',
        0x85 => '…',
        0x86 => '†',
        0x87 => '‡',
        0x88 => 'ˆ',
        0x89 => '‰',
        0x8A => 'Š',
        0x8B => '‹',
        0x8C => 'Œ',
        0x8E => 'Ž',
        0x91 => '‘',
        0x92 => '’',
        0x93 => '“',
        0x94 => '”',
        0x95 => '•',
        0x96 => '–',
        0x97 => '—',
        0x98 => '˜',
        0x99 => '™',
        0x9A => 'š',
        0x9B => '›',
        0x9C => 'œ',
        0x9E => 'ž',
        0x9F => 'Ÿ',
        other => other as char,
    }
}

pub fn encode_cp1252(s: &str) -> std::borrow::Cow<'_, [u8]> {
    use std::borrow::Cow;
    if s.is_ascii() {
        return Cow::Borrowed(s.as_bytes());
    }
    Cow::Owned(
        s.chars()
            .map(|c| {
                if let Ok(byte) = u8::try_from(u32::from(c))
                    && cp1252_byte_to_char(byte) == c
                {
                    return byte;
                }
                // Unrepresentable characters use the default code page substitution.
                (0x80..=0x9f)
                    .find(|&b| cp1252_byte_to_char(b) == c)
                    .unwrap_or(b'?')
            })
            .collect(),
    )
}
