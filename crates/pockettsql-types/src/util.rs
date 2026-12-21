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

fn match_like_tokens(text: &[char], pat: &[LikeToken], collation: crate::Collation) -> bool {
    let m = pat.len();
    let mut dp = vec![false; m + 1];
    dp[0] = true;
    for j in 0..m {
        if matches!(pat[j], LikeToken::Percent) {
            dp[j + 1] = dp[j];
        }
    }
    let mut next = vec![false; m + 1];
    for &tc in text {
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
    like_collated(text, pat, escape, collation)
}

pub fn like_collated(text: &str, pat: &str, escape: Option<char>, collation: crate::Collation) -> bool {
    let t: Vec<char> = text.chars().collect();
    let tokens = compile_tsql_pattern(pat, escape);
    match_like_tokens(&t, &tokens, collation)
}

/// Full T-SQL `PATINDEX(pattern, text)` returning 1-based start position or 0 if not found.
pub fn tsql_patindex_pos(pat: &str, text: &str) -> i64 {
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
    let max_start = if has_lead_pct { t.len() } else { 0 };
    for start in 0..=max_start {
        if !has_trail_pct {
            if match_like_tokens(&t[start..], core, crate::Collation::default()) {
                return (start + 1) as i64;
            }
        } else {
            for end in start..=t.len() {
                if match_like_tokens(&t[start..end], core, crate::Collation::default()) {
                    return (start + 1) as i64;
                }
            }
        }
    }
    0
}
