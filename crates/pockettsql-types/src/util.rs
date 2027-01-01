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
                            // A range written backwards matches nothing.
                            ranges.push((a, b));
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

/// The first place where the pattern matches the text up to its end. With
/// `anywhere` it can start at any character, otherwise only at the first one.
/// Every state of the pattern keeps the earliest start that reaches it, so one
/// pass over the text is enough. Without Unicode operands the blanks after the
/// match are not significant.
fn first_match(
    text: &[char], pat: &[LikeToken], collation: crate::Collation, ignore_blanks: bool, anywhere: bool,
) -> Option<usize> {
    const NONE: usize = usize::MAX;
    let pat: Vec<LikeToken> = pat.iter().flat_map(|token| match token {
        LikeToken::Literal(c) => search_keys(*c, collation).into_iter().map(LikeToken::Literal).collect(),
        LikeToken::CharClass { negated, ranges } => vec![LikeToken::CharClass {
            negated: *negated,
            ranges: ranges.iter().map(|&(lo, hi)| (collation.pattern_char(lo), collation.pattern_char(hi))).collect(),
        }],
        other => vec![other.clone()],
    }).collect();
    let m = pat.len();
    let open_end = matches!(pat.last(), Some(LikeToken::Percent));
    let blanks = if ignore_blanks { text.iter().rev().take_while(|c| **c == ' ').count() } else { 0 };
    let mut states = vec![NONE; m + 1];
    let mut next = vec![NONE; m + 1];
    let mut found = NONE;
    for position in 0..=text.len() {
        if position == 0 || anywhere {
            states[0] = position;
        }
        for (j, token) in pat.iter().enumerate() {
            if matches!(token, LikeToken::Percent) {
                states[j + 1] = states[j + 1].min(states[j]);
            }
        }
        if open_end && states[m] != NONE {
            return Some(states[m]);
        }
        if position + blanks >= text.len() {
            found = found.min(states[m]);
        }
        let Some(&c) = text.get(position) else { break };
        let letters = collation.letters(c);
        let c = collation.pattern_char(c);
        next.fill(NONE);
        for (j, token) in pat.iter().enumerate() {
            let hit = match token {
                LikeToken::Percent => {
                    next[j + 1] = next[j + 1].min(states[j + 1]);
                    continue;
                }
                LikeToken::AnyChar => true,
                LikeToken::Literal(expected) => c == *expected,
                LikeToken::CharClass { negated, ranges } => ranges.iter().any(|&(lo, hi)| c >= lo && c <= hi) != *negated,
            };
            if hit {
                next[j + 1] = next[j + 1].min(states[j]);
            }
            // The letters of the pattern can together stand for one of the text.
            if let Some(letters) = letters && let Some(run) = pat.get(j..j + letters.len())
                && run.iter().zip(letters).all(|(token, letter)| matches!(token, LikeToken::Literal(c) if *c == collation.pattern_char(*letter)))
            {
                next[j + letters.len()] = next[j + letters.len()].min(states[j]);
            }
        }
        std::mem::swap(&mut states, &mut next);
    }
    (found != NONE).then_some(found)
}

/// The characters that a search compares for one character.
fn search_keys(c: char, collation: crate::Collation) -> Vec<char> {
    match collation.letters(c) {
        Some(letters) => letters.iter().map(|letter| collation.pattern_char(*letter)).collect(),
        None => vec![collation.pattern_char(c)],
    }
}

/// Full T-SQL `LIKE` matcher supporting `%`, `_`, `[a-z]`, `[^x]`, optional `ESCAPE`, and CI/CS.
pub fn tsql_like_matches(text: &str, pat: &str, escape: Option<char>, cs: bool) -> bool {
    let collation = if cs { crate::Collation::binary() } else { crate::Collation::default() };
    like_collated(text, pat, escape, collation, false)
}

/// Unicode operands keep their blanks, and have the order of nvarchar text.
fn pattern_rules(collation: crate::Collation, ignore_blanks: bool) -> crate::Collation {
    if ignore_blanks { collation } else { collation.for_type(&crate::SqlType::NVarChar(None)) }
}

/// LIKE between ASCII texts whose pattern has no wildcard but `%`.
fn like_ascii(text: &[u8], pat: &[u8], escape: Option<char>, collation: crate::Collation, ignore_blanks: bool) -> Option<bool> {
    if escape.is_some() || !pat.is_ascii() || !text.is_ascii() || pat.iter().any(|b| matches!(b, b'_' | b'[' | b']'))
        || ignore_blanks && pat.last() != Some(&b'%')
    {
        return None;
    }
    let classes = collation.ascii_classes();
    let same = |a: &[u8], b: &[u8]| a.iter().zip(b).all(|(a, b)| classes[usize::from(*a)] == classes[usize::from(*b)]);
    let mut pieces = pat.split(|b| *b == b'%');
    let first = pieces.next()?;
    let Some(last) = pieces.next_back() else { return Some(text.len() == pat.len() && same(text, pat)) };
    if text.len() < first.len() + last.len() || !same(first, text) || !same(last, &text[text.len() - last.len()..]) {
        return Some(false);
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for piece in pieces.filter(|piece| !piece.is_empty()) {
        let Some(at) = rest.windows(piece.len()).position(|window| same(window, piece)) else { return Some(false) };
        rest = &rest[at + piece.len()..];
    }
    Some(true)
}

pub fn like_collated(
    text: &str, pat: &str, escape: Option<char>, collation: crate::Collation, ignore_blanks: bool,
) -> bool {
    let collation = pattern_rules(collation, ignore_blanks);
    if let Some(found) = like_ascii(text.as_bytes(), pat.as_bytes(), escape, collation, ignore_blanks) {
        return found;
    }
    let t: Vec<char> = text.chars().collect();
    let tokens = compile_tsql_pattern(pat, escape);
    first_match(&t, &tokens, collation, ignore_blanks, false).is_some()
}

/// Full T-SQL `PATINDEX(pattern, text)` returning 1-based start position or 0 if not found.
pub fn tsql_patindex_pos(pat: &str, text: &str, collation: crate::Collation, ignore_blanks: bool) -> i64 {
    let collation = pattern_rules(collation, ignore_blanks);
    let t: Vec<char> = text.chars().collect();
    let tokens = compile_tsql_pattern(pat, None);
    let has_lead_pct = matches!(tokens.first(), Some(LikeToken::Percent));
    let core = &tokens[usize::from(has_lead_pct)..];
    if core.is_empty() && has_lead_pct {
        return i64::from(!t.is_empty());
    }
    // An empty pattern matches a value of blanks, but not an empty value.
    if core.is_empty() && ignore_blanks && !t.is_empty() && t.iter().all(|c| *c == ' ') {
        return 1;
    }
    let ignore_blanks = ignore_blanks && !matches!(core.last(), Some(LikeToken::Percent));
    first_match(&t, core, collation, ignore_blanks, has_lead_pct).map_or(0, |start| start as i64 + 1)
}

#[cfg(test)]
mod pattern_tests {
    use super::*;

    #[test]
    fn ascii_patterns_match_as_all_others() {
        let mut state = 11u64;
        let mut next = |limit: usize| {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % limit
        };
        let mut found = 0;
        for name in ["SQL_Latin1_General_CP1_CI_AS", "Latin1_General_CS_AS", "Latin1_General_BIN2", "Latin1_General_CI_AI"] {
            let own = crate::Collation::from_name(name).unwrap();
            for round in 0..60_000 {
                let mut make = |letters: &[u8], most: usize| (0..next(most)).map(|_| char::from(letters[next(letters.len())])).collect::<String>();
                let (text, pat) = (make(b"abAB -'\t", 9), make(b"aAb% -'", 7));
                let ignore_blanks = round % 2 == 0;
                let collation = pattern_rules(own, ignore_blanks);
                let Some(fast) = like_ascii(text.as_bytes(), pat.as_bytes(), None, collation, ignore_blanks) else { continue };
                let chars: Vec<char> = text.chars().collect();
                let slow = first_match(&chars, &compile_tsql_pattern(&pat, None), collation, ignore_blanks, false).is_some();
                assert_eq!(fast, slow, "{name} {text:?} {pat:?} {ignore_blanks}");
                found += usize::from(fast);
            }
        }
        assert!(found > 5_000, "{found}");
    }

    #[test]
    fn a_pattern_takes_one_pass() {
        let at = |pat: &str, text: &str| tsql_patindex_pos(pat, text, crate::Collation::default(), false);
        assert_eq!(at("%b%", "abab"), 2);
        assert_eq!(at("%a_c%", "abbabc"), 4);
        assert_eq!(at("%ab", "abcab"), 4);
        assert_eq!(at("ab%", "cab"), 0);
        assert_eq!(at("%[^a]%", "aaab"), 4);
        assert_eq!(at("%", ""), 0);
        assert_eq!(tsql_patindex_pos("%b", "ab  ", crate::Collation::default(), true), 2);
        let long = "long text with many characters ".repeat(2000);
        assert_eq!(at("%text %many% nowhere%", &long), 0);
        assert_eq!(at("%text %many% char%", &long), 6);
        assert!(!tsql_like_matches(&long, "%a%b%c%d%e%f%g%", None, false));
    }
}

/// Visit the places of a text. Some characters equal several letters, and a
/// match begins and ends between characters.
fn visit_text(pattern: &str, text: &str, coll: crate::Collation, width: impl Fn(char) -> usize, skip: usize, mut visit: impl FnMut(usize, usize) -> bool) {
    if !pattern.chars().chain(text.chars()).any(|c| coll.letters(c).is_some()) {
        let pattern: Vec<_> = pattern.chars().map(|c| coll.pattern_char(c)).collect();
        return visit_matches(&pattern, text.chars().map(|c| (coll.pattern_char(c), width(c))), skip, visit);
    }
    let pattern: Vec<char> = pattern.chars().flat_map(|c| search_keys(c, coll)).collect();
    let input: Vec<(Vec<char>, usize)> = text.chars().map(|c| (search_keys(c, coll), width(c))).collect();
    if pattern.is_empty() { return }
    let (mut first, mut start) = (0, 0);
    while first < input.len() {
        let (mut rest, mut end, mut last) = (&pattern[..], start, first);
        while !rest.is_empty() && let Some((keys, width)) = input.get(last) && rest.starts_with(keys) {
            rest = &rest[keys.len()..];
            end += width;
            last += 1;
        }
        if rest.is_empty() && start >= skip {
            if !visit(start, end) { return }
            (first, start) = (last, end);
        } else {
            start += input[first].1;
            first += 1;
        }
    }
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
                _ if coll.utf8() => c.len_utf8(),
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
        let mut cursor = 0;
        visit_text(from, text, coll, char::len_utf8, 0, |start, end| {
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
    let Ok(skip) = usize::try_from(start.max(1) - 1) else { return 0 };
    let mut result = 0;
    visit_text(needle, text, coll, |c| if sc { 1 } else { c.len_utf16() }, skip, |start, _| {
        result = start + 1;
        false
    });
    result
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
        let actual = replace_text(&text, &needle, "x😀", crate::Collation::binary(),
            &crate::SqlType::NVarChar(None));
        assert_eq!(actual, text.replace(&needle, "x😀"), "replacement case {case}");
        let units = text.encode_utf16().collect::<Vec<_>>();
        let key = needle.encode_utf16().collect::<Vec<_>>();
        let expected = units.windows(key.len()).enumerate()
            .skip(usize::try_from(start.max(1) - 1).unwrap())
            .find_map(|(i, w)| (w == key).then_some(i + 1)).unwrap_or(0);
        assert_eq!(charindex(&needle, &text, start, crate::Collation::binary()),
            expected, "case {case}, {needle:?}, {text:?}, {start}");
    }
}
