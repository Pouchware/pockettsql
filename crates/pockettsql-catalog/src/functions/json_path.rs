//! Bind the complete path before traversal, including the suffix after
//! a missing member. Scalar reads retain the original numeric lexeme.
use super::json_vector::strip_json_path_kw;
use rusqlite::types::Value;
use serde::Deserializer;
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use std::fmt;

pub(super) enum Seg {
    Key(String),
    Idx(usize),
}

// State codes identify the path grammar failure and vary by engine version.
#[derive(Clone, Copy)]
pub(super) enum PathGrammar { Legacy, Sql2025 }

impl PathGrammar {
    fn diagnostic(self, legacy: &'static str, modern: &'static str) -> &'static str {
        match self {
            Self::Legacy => legacy,
            Self::Sql2025 => modern,
        }
    }
}

macro_rules! path_error {
    ($grammar:expr, $old:literal, $new:literal) => {
        $grammar.diagnostic(
            concat!("TSQL_ERR_13607_16_", $old, ":JSON path is not properly formatted."),
            concat!("TSQL_ERR_13607_16_", $new, ":JSON path is not properly formatted."),
        )
    };
}
const BAD_JSON: &str = "TSQL_ERR_13609_16_1:JSON text is not properly formatted.";

pub(super) fn parse(path: &str, grammar: PathGrammar) -> Result<(Vec<Seg>, bool), &'static str> {
    let path = path.trim();
    let strict = strip_json_path_kw(path, "strict");
    let path = strict
        .or_else(|| strip_json_path_kw(path, "lax"))
        .unwrap_or(path);
    let mut rest = path.strip_prefix('$').ok_or(path_error!(grammar, 3, 22))?;
    let mut steps = Vec::new();
    while !rest.is_empty() {
        if let Some(key) = rest.strip_prefix('.') {
            if key.starts_with('"') {
                let mut iter = serde_json::Deserializer::from_str(key).into_iter::<String>();
                let name = iter.next().ok_or(path_error!(grammar, 9, 20))?.map_err(|_| path_error!(grammar, 9, 20))?;
                steps.push(Seg::Key(name));
                rest = &key[iter.byte_offset()..];
            } else {
                let end = key.find(['.', '[']).unwrap_or(key.len());
                let name = &key[..end];
                if name.contains(char::is_whitespace) {
                    return Err(path_error!(grammar, 4, 22));
                }
                if name.is_empty()
                    || name
                        .chars()
                        .any(|c| matches!(c, '"' | ']'))
                {
                    return Err(path_error!(grammar, 4, 14));
                }
                steps.push(Seg::Key(name.to_owned()));
                rest = &key[end..];
            }
        } else if let Some(index) = rest.strip_prefix('[') {
            let (digits, tail) = index.split_once(']').ok_or(path_error!(grammar, 4, 14))?;
            let digits = digits.trim();
            if let Some(bad) = digits.bytes().position(|c| !c.is_ascii_digit()) {
                return Err(if bad == 0 { path_error!(grammar, 4, 21) } else { path_error!(grammar, 4, 15) });
            }
            steps.push(Seg::Idx(digits.parse().map_err(|_| path_error!(grammar, 4, 14))?));
            rest = tail;
        } else {
            return Err(path_error!(grammar, 4, 22));
        }
    }
    Ok((steps, strict.is_some()))
}

// Deserialize one level only. Object lookup must select the first match,
// while a general-purpose JSON map would overwrite it with the last one.
impl<'de> Visitor<'de> for &Seg {
    type Value = Option<&'de RawValue>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON array or object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut found = None;
        while let Some((name, value)) = map.next_entry::<String, &'de RawValue>()? {
            if found.is_none() && matches!(self, Seg::Key(k) if *k == name) {
                found = Some(value);
            }
        }
        Ok(found)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut found = None;
        let mut i = 0;
        while let Some(value) = seq.next_element::<&'de RawValue>()? {
            if matches!(self, Seg::Idx(index) if *index == i) {
                found = Some(value);
            }
            i += 1;
        }
        Ok(found)
    }
}

fn lookup<'a>(json: &'a str, path: &str, grammar: PathGrammar) -> Result<(Option<&'a str>, bool), &'static str> {
    let (steps, strict) = parse(path, grammar)?;
    Ok((locate(json, &steps, strict)?, strict))
}

const MISSING: &str = "TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.";
/// The state tells who looked for the property.
const MISSING_ROWS: &str = "TSQL_ERR_13608_16_3:Property cannot be found on the specified JSON path.";
const MISSING_TYPED_ROWS: &str = "TSQL_ERR_13608_16_4:Property cannot be found on the specified JSON path.";
const MISSING_COLUMN: &str = "TSQL_ERR_13608_16_6:Property cannot be found on the specified JSON path.";
const MISSING_CHANGED: &str = "TSQL_ERR_13608_16_2:Property cannot be found on the specified JSON path.";
const NO_ARRAY: &str = "TSQL_ERR_13610_16_1:Array cannot be found in the specified JSON path.";

fn locate<'a>(json: &'a str, steps: &[Seg], strict: bool) -> Result<Option<&'a str>, &'static str> {
    let mut raw = serde_json::from_str::<&RawValue>(json)
        .map_err(|_| BAD_JSON)?
        .get();
    for step in steps {
        let mut de = serde_json::Deserializer::from_str(raw);
        let next = match (raw.as_bytes().first(), step) {
            (Some(b'{'), Seg::Key(_)) => de.deserialize_map(step).map_err(|_| BAD_JSON)?,
            (Some(b'['), Seg::Idx(_)) => de.deserialize_seq(step).map_err(|_| BAD_JSON)?,
            _ => None,
        };
        let Some(next) = next else {
            return if strict { Err(MISSING) } else { Ok(None) };
        };
        raw = next.get();
    }
    Ok(Some(raw))
}

pub(super) fn read(
    json: &str,
    path: &str,
    scalar: bool,
    bounded: bool,
    grammar: PathGrammar,
) -> Result<Value, &'static str> {
    let (raw, strict) = lookup(json, path, grammar)?;
    let Some(raw) = raw else {
        return Ok(Value::Null);
    };
    let container = raw.starts_with(['{', '[']);
    if container == scalar {
        return match (strict, scalar) {
            (false, _) => Ok(Value::Null),
            (true, true) => {
                Err("TSQL_ERR_13623_16_2:Scalar value cannot be found in the specified JSON path.")
            }
            (true, false) => Err(
                "TSQL_ERR_13624_16_2:Object or array cannot be found in the specified JSON path.",
            ),
        };
    }
    if raw == "null" {
        return Ok(Value::Null);
    }
    let text = if raw.starts_with('"') {
        serde_json::from_str::<String>(raw).map_err(|_| BAD_JSON)?
    } else {
        raw.to_owned()
    };
    if bounded && scalar && text.len() > 4000 && text.encode_utf16().count() > 4000 {
        return if strict {
            Err("TSQL_ERR_13625_16_1:String value in the specified JSON path would be truncated.")
        } else {
            Ok(Value::Null)
        };
    }
    Ok(Value::Text(text))
}

// SQLite must never parse a user numeric token as a floating-point JSON
// number. Give json_each a list of opaque documents or typed row triples.
struct Members;

impl<'de> Visitor<'de> for Members {
    type Value = Vec<(String, &'de RawValue)>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut rows = Vec::new();
        while let Some(pair) = map.next_entry()? {
            rows.push(pair);
        }
        Ok(rows)
    }
}

/// Up to SQL Server 2022 a document is an object or an array.
fn check_document(json: &str, grammar: PathGrammar, error: &'static str) -> Result<(), &'static str> {
    let scalar = matches!(grammar, PathGrammar::Legacy) && !json.trim_start().starts_with(['{', '[']);
    if scalar { Err(error) } else { Ok(()) }
}

pub(super) fn read_document(json: &str, path: &str, scalar: bool, grammar: PathGrammar) -> Result<Value, &'static str> {
    check_document(json, grammar, BAD_JSON)?;
    read(json, path, scalar, scalar, grammar)
}

const BAD_ROWS: &str = "TSQL_ERR_13609_16_4:JSON text is not properly formatted.";
const NOT_OPENED: [&str; 2] = [
    "TSQL_ERR_13611_16_1:Value referenced by JSON path is not an array or object and cannot be opened with OPENJSON.",
    "TSQL_ERR_13611_16_2:Value referenced by JSON path is not an array or object and cannot be opened with OPENJSON.",
];

/// The error of a value in a column of OPENJSON.
pub(super) fn of_column(error: &'static str) -> &'static str {
    if error == MISSING {
        MISSING_COLUMN
    } else if error.starts_with("TSQL_ERR_13623") || error.starts_with("TSQL_ERR_13624") {
        "TSQL_ERR_13624_16_1:Object or array cannot be found in the specified JSON path."
    } else {
        error
    }
}

pub(super) fn open(json: &str, path: &str, typed: bool, grammar: PathGrammar) -> Result<String, &'static str> {
    check_document(json, grammar, BAD_ROWS)?;
    let (target, strict) = lookup(json, path, grammar)
        .map_err(|e| if e == BAD_JSON { BAD_ROWS } else if e != MISSING { e } else if typed { MISSING_TYPED_ROWS } else { MISSING_ROWS })?;
    let Some(raw) = target else {
        return Ok("[]".into());
    };
    // An empty object has no row, also with columns.
    let empty = raw.starts_with(['{', '[']) && raw[1..raw.len() - 1].trim().is_empty();
    if empty && !strict {
        return Ok("[]".into());
    }
    let members = if empty {
        return Err(NOT_OPENED[usize::from(typed)]);
    } else if raw.starts_with('[') {
        let items = serde_json::from_str::<Vec<&RawValue>>(raw).map_err(|_| BAD_JSON)?;
        if typed {
            return serde_json::to_string(&items.iter().map(|v| v.get()).collect::<Vec<_>>())
                .map_err(|_| BAD_JSON);
        }
        items
            .into_iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect()
    } else if raw.starts_with('{') {
        if typed {
            return serde_json::to_string(&[raw]).map_err(|_| BAD_JSON);
        }
        serde_json::Deserializer::from_str(raw)
            .deserialize_map(Members)
            .map_err(|_| BAD_JSON)?
    } else if strict {
        return Err(NOT_OPENED[usize::from(typed)]);
    } else {
        return Ok("[]".into());
    };
    let mut rows = Vec::with_capacity(members.len());
    for (key, value) in members {
        let raw = value.get();
        let (value, kind) = match raw.as_bytes()[0] {
            b'n' => (None, 0),
            b'"' => (
                Some(serde_json::from_str::<String>(raw).map_err(|_| BAD_JSON)?),
                1,
            ),
            b't' | b'f' => (Some(raw.to_owned()), 3),
            b'[' => (Some(raw.to_owned()), 4),
            b'{' => (Some(raw.to_owned()), 5),
            _ => (Some(raw.to_owned()), 2),
        };
        rows.push((key, value, kind));
    }
    serde_json::to_string(&rows).map_err(|_| BAD_JSON)
}

// The borrowed target is a slice of the validated document. Replace that
// span only. Never serialize the rest of the document through a JSON map.
fn substitute(input: &str, span: &str, replacement: &str) -> Result<String, &'static str> {
    let start = span
        .as_ptr()
        .addr()
        .checked_sub(input.as_ptr().addr())
        .ok_or(BAD_JSON)?;
    let end = start.checked_add(span.len()).ok_or(BAD_JSON)?;
    if input.get(start..end) != Some(span) {
        return Err(BAD_JSON);
    }
    Ok([&input[..start], replacement, &input[end..]].concat())
}

fn append_to(input: &str, container: &str, field: &str) -> Result<String, &'static str> {
    let tail = &container[container.len() - 1..];
    let comma = if container[1..container.len() - 1].trim().is_empty() {
        ""
    } else {
        ","
    };
    substitute(input, tail, &format!("{comma}{field}{tail}"))
}

pub(super) fn modify(input: &str, path: &str, value: Option<&str>, grammar: PathGrammar) -> Result<String, &'static str> {
    let append = strip_json_path_kw(path.trim(), "append");
    let (steps, strict) = parse(append.unwrap_or(path), grammar)?;
    check_document(input, grammar, "TSQL_ERR_13609_16_7:JSON text is not properly formatted.")?;
    let new = value.unwrap_or("null");
    let target = locate(input, &steps, false)?;
    if append.is_some() {
        if let Some(array) = target.filter(|s| s.starts_with('[')) {
            return append_to(input, array, new);
        }
        if strict {
            return Err(NO_ARRAY);
        }
        if target.is_some() {
            return Ok(input.into());
        }
    } else if let Some(old) = target {
        if value.is_some() || strict || matches!(steps.last(), Some(Seg::Idx(_))) {
            return substitute(input, old, new);
        }
    } else if strict {
        return Err(MISSING_CHANGED);
    }
    let Some((Seg::Key(key), parent_steps)) = steps.split_last() else {
        return Ok(input.into());
    };
    let Some(object) = locate(input, parent_steps, false)?.filter(|s| s.starts_with('{')) else {
        return Ok(input.into());
    };
    if append.is_some() || value.is_some() {
        let body = if append.is_some() {
            format!("[{new}]")
        } else {
            new.into()
        };
        return append_to(
            input,
            object,
            &format!("{}:{body}", super::for_json::quoted(key)),
        );
    }
    if target.is_none() {
        return Ok(input.into());
    }

    // Deleting a property also removes its separator. Only the first
    // occurrence is addressed, and other values retain their exact tokens.
    let members = serde_json::Deserializer::from_str(object)
        .deserialize_map(Members)
        .map_err(|_| BAD_JSON)?;
    let mut deleted = false;
    let mut kept = Vec::with_capacity(members.len());
    for (name, raw) in members {
        if !deleted && name == *key {
            deleted = true;
        } else {
            kept.push(format!("{}:{}", super::for_json::quoted(&name), raw.get()));
        }
    }
    substitute(input, object, &format!("{{{}}}", kept.join(",")))
}
