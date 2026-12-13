use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value, ValueRef};

pub fn register_fts_udfs(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "tsql_fts_match_expr",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let v = ctx.get_raw(0);
            if matches!(v, ValueRef::Null) {
                return Ok(Value::Text(String::new()));
            }
            let s = match v {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => String::new(),
            };
            Ok(Value::Text(contains_to_fts5_match(&s)))
        },
    )?;

    conn.create_scalar_function(
        "tsql_freetext_match_expr",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let v = ctx.get_raw(0);
            if matches!(v, ValueRef::Null) {
                return Ok(Value::Text(String::new()));
            }
            let s = match v {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => String::new(),
            };
            Ok(Value::Text(freetext_to_fts5_match(&s)))
        },
    )?;

    conn.create_scalar_function(
        "tsql_fts_eval",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let text_raw = ctx.get_raw(0);
            let q_raw = ctx.get_raw(1);
            if matches!(text_raw, ValueRef::Null) || matches!(q_raw, ValueRef::Null) {
                return Ok(Value::Integer(0));
            }
            let text = match text_raw {
                ValueRef::Text(t) => String::from_utf8_lossy(t).to_ascii_lowercase(),
                _ => return Ok(Value::Integer(0)),
            };
            let q = match q_raw {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => return Ok(Value::Integer(0)),
            };
            let matched = eval_contains_fallback(&text, &q);
            Ok(Value::Integer(if matched { 1 } else { 0 }))
        },
    )?;

    Ok(())
}

/// Convert a T-SQL CONTAINS search condition into an SQLite FTS5 MATCH expression.
pub fn contains_to_fts5_match(search: &str) -> String {
    let trimmed = search.trim();
    if trimmed.is_empty() {
        return "\"\"".to_string();
    }

    let mut out = Vec::new();
    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '(' || ch == ')' {
            out.push(ch.to_string());
            i += 1;
            continue;
        }
        if ch == ',' {
            i += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            let quote = ch;
            i += 1;
            let mut inner = String::new();
            while i < chars.len() && chars[i] != quote {
                inner.push(chars[i]);
                i += 1;
            }
            if i < chars.len() {
                i += 1;
            }
            let clean = inner.trim();
            if clean.ends_with('*') && !clean.contains(char::is_whitespace) {
                out.push(clean.to_string());
            } else {
                out.push(format!("\"{}\"", clean.replace('"', "\"\"")));
            }
            continue;
        }

        // Bare token
        let start = i;
        while i < chars.len()
            && !chars[i].is_whitespace()
            && chars[i] != '('
            && chars[i] != ')'
            && chars[i] != ','
        {
            i += 1;
        }
        let word: String = chars[start..i].iter().collect();
        let upper = word.to_ascii_uppercase();
        match upper.as_str() {
            "AND" => out.push("AND".to_string()),
            "OR" => out.push("OR".to_string()),
            "NOT" => out.push("NOT".to_string()),
            "NEAR" => {
                // Convert SQL Server NEAR((w1, w2), dist) -> FTS5 NEAR(w1 w2, dist)
                while i < chars.len() && chars[i].is_whitespace() {
                    i += 1;
                }
                if i < chars.len() && chars[i] == '(' {
                    let mut depth = 1usize;
                    i += 1;
                    let mut inner = String::new();
                    while i < chars.len() && depth > 0 {
                        if chars[i] == '(' {
                            depth += 1;
                        } else if chars[i] == ')' {
                            depth -= 1;
                            if depth == 0 {
                                i += 1;
                                break;
                            }
                        }
                        if depth > 0 {
                            inner.push(chars[i]);
                        }
                        i += 1;
                    }
                    let mut dist: Option<u32> = None;
                    let mut terms: Vec<String> = Vec::new();
                    for tok in inner
                        .split(|c: char| c == ',' || c.is_whitespace() || c == '(' || c == ')')
                        .map(|s| s.trim().trim_matches('"').trim_matches('\''))
                        .filter(|s| !s.is_empty())
                    {
                        if let Ok(d) = tok.parse::<u32>()
                            && !terms.is_empty()
                        {
                            dist = Some(d);
                        } else {
                            terms.push(tok.to_string());
                        }
                    }
                    if let Some(d) = dist {
                        out.push(format!("NEAR({}, {d})", terms.join(" ")));
                    } else {
                        out.push(format!("NEAR({})", terms.join(" ")));
                    }
                } else {
                    out.push("NEAR".to_string());
                }
            }
            "FORMSOF" => {
                while i < chars.len() && chars[i].is_whitespace() {
                    i += 1;
                }
                if i < chars.len() && chars[i] == '(' {
                    let mut depth = 1usize;
                    i += 1;
                    let mut inner = String::new();
                    while i < chars.len() && depth > 0 {
                        if chars[i] == '(' {
                            depth += 1;
                        } else if chars[i] == ')' {
                            depth -= 1;
                            if depth == 0 {
                                i += 1;
                                break;
                            }
                        }
                        if depth > 0 {
                            inner.push(chars[i]);
                        }
                        i += 1;
                    }
                    let parts: Vec<&str> = inner.split(',').collect();
                    let terms: Vec<String> = parts
                        .iter()
                        .skip(1)
                        .map(|p| p.trim().trim_matches('"').trim_matches('\''))
                        .filter(|s| !s.is_empty())
                        .map(|term| {
                            let low = term.to_ascii_lowercase();
                            let stem = if low.len() >= 5 && low.ends_with("ing") {
                                &low[..low.len() - 3]
                            } else if low.len() >= 4 && low.ends_with("ed") {
                                &low[..low.len() - 2]
                            } else if low.len() >= 4 && low.ends_with('s') {
                                &low[..low.len() - 1]
                            } else {
                                low.as_str()
                            };
                            format!("({term}* OR {stem}*)")
                        })
                        .collect();
                    if !terms.is_empty() {
                        out.push(terms.join(" OR "));
                    }
                }
            }
            "ISABOUT" => {
                while i < chars.len() && chars[i].is_whitespace() {
                    i += 1;
                }
                if i < chars.len() && chars[i] == '(' {
                    let mut depth = 1usize;
                    i += 1;
                    let mut inner = String::new();
                    while i < chars.len() && depth > 0 {
                        if chars[i] == '(' {
                            depth += 1;
                        } else if chars[i] == ')' {
                            depth -= 1;
                            if depth == 0 {
                                i += 1;
                                break;
                            }
                        }
                        if depth > 0 {
                            inner.push(chars[i]);
                        }
                        i += 1;
                    }
                    let mut terms = Vec::new();
                    for part in inner.split(',') {
                        let up = part.to_ascii_uppercase();
                        let before_weight = up.find("WEIGHT").map(|idx| &part[..idx]).unwrap_or(part);
                        let t = before_weight.trim().trim_matches('"').trim_matches('\'');
                        if !t.is_empty() {
                            terms.push(format!("\"{}\"", t.replace('"', "\"\"")));
                        }
                    }
                    if !terms.is_empty() {
                        out.push(format!("({})", terms.join(" OR ")));
                    }
                }
            }
            _ => {
                out.push(word);
            }
        }
    }

    if out.is_empty() {
        return "\"\"".to_string();
    }
    out.join(" ")
}

/// Convert a T-SQL FREETEXT phrase into an SQLite FTS5 OR query over content words.
pub fn freetext_to_fts5_match(search: &str) -> String {
    const STOPWORDS: &[&str] = &[
        "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is",
        "it", "no", "not", "of", "on", "or", "such", "that", "the", "their", "then", "there",
        "these", "they", "this", "to", "was", "will", "with",
    ];
    let terms: Vec<String> = search
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .filter(|s| !STOPWORDS.contains(&s.to_ascii_lowercase().as_str()))
        .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
        .collect();
    if terms.is_empty() {
        return "\"\"".to_string();
    }
    terms.join(" OR ")
}

fn eval_contains_fallback(text_lower: &str, search: &str) -> bool {
    let cleaned = search.trim().trim_matches('"').to_ascii_lowercase();
    if let Some(prefix) = cleaned.strip_suffix('*') {
        return text_lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w.starts_with(prefix));
    }
    text_lower.contains(&cleaned)
}
