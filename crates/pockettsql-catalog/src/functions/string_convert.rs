use super::json_vector::{format_rows_as_json_udf, parse_vector_f32};
use super::datetime::*;
use super::*;
use pockettsql_types::culture::{Culture, at_utc};

const MAX_SCALAR_TEXT_BYTES: usize = 64 * 1024 * 1024;

fn database_character(byte: u8) -> char {
    pockettsql_types::collation::database_page().unwrap_or_else(pockettsql_types::CodePage::latin1).character(byte)
}

/// Binary conversion depends on the bound SQL type. A 16-byte binary
/// value must not be formatted as a GUID merely because it fits one.
fn implicit_text(input: ValueRef<'_>, binary: bool) -> rusqlite::Result<std::borrow::Cow<'_, str>> {
    use std::borrow::Cow;
    Ok(match input {
        ValueRef::Text(bytes) => Cow::Borrowed(std::str::from_utf8(bytes)
            .map_err(|_| tsql_udf_err(245, 16, 1, "Invalid text."))?),
        ValueRef::Blob(b) if binary => Cow::Owned(b.iter().copied()
            .map(database_character).collect()),
        _ => Cow::Owned(value_ref_to_string(input)),
    })
}

/// Slice at SQL character boundaries. ASCII prefixes have identical byte,
/// scalar and UTF-16 offsets, even if the rest of the string is non-ASCII.
fn slice_text(text: &str, lo: usize, hi: usize, sc: bool) -> rusqlite::Result<&str> {
    if lo == hi || lo >= text.len() { return Ok(""); }
    let end = hi.min(text.len());
    if text.as_bytes()[..end].is_ascii() { return Ok(&text[lo..end]); }
    let mut units = 0;
    let mut begin = None;
    for (i, c) in text.char_indices() {
        if units == lo { begin = Some(i); }
        if units == hi { return Ok(&text[begin.unwrap_or(i)..i]); }
        units += if sc { 1 } else { c.len_utf16() };
        if (units > lo && begin.is_none()) || units > hi {
            return Err(tsql_udf_err(40510, 16, 1, "Cannot represent an isolated UTF-16 surrogate."));
        }
    }
    Ok(&text[begin.unwrap_or(text.len())..])
}

// A typed DATE has no clock or offset. Canonical input can reuse its
// validated date portion. Everything else must use the style-aware parser.
fn date_midnight(target: &str, value: ValueRef<'_>) -> Option<Value> {
    let scale = target.strip_prefix("DATETIME2(")?.strip_suffix(')')?.parse::<u8>().ok()?;
    let date = value.as_str().ok()?;
    let bytes = date.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-'
        || !bytes.iter().enumerate().all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit()) {
        return None;
    }
    let year = date[..4].parse().ok()?;
    if year == 0 { return None; }
    chrono::NaiveDate::from_ymd_opt(year, date[5..7].parse().ok()?, date[8..].parse().ok()?)?;
    // The existing scale-7 storage formatter uses milliseconds for exact
    // millisecond boundaries. Equality and set operations rely on that form.
    let suffix = match scale {
        0..=7 => " 00:00:00.000",
        _ => return None,
    };
    let mut result = String::with_capacity(date.len() + suffix.len());
    result.push_str(date);
    result.push_str(suffix);
    Some(Value::Text(result))
}

/// The common conversions between stored dates, and from text that already has
/// their form. Everything else, also every error, takes the general way.
fn plain_date(runtime: &RuntimeSlot, target: &str, value: ValueRef<'_>, source: &str) -> Option<Value> {
    use pockettsql_types::temporal::{date_text, milliseconds_text, read_stored};
    let (to_date, from) = (target == "DATE", source.strip_prefix('~')?);
    if !to_date && target != "DATETIME" {
        return None;
    }
    let ValueRef::Text(text) = value else { return None };
    let (dt, date_only) = read_stored(text)?;
    match from {
        "DATE" if date_only => {}
        "DATETIME" if to_date => {}
        // The older types take three digits, and the order of the session.
        _ if !to_date && text.len() <= 23 && ["VARCHAR(", "NVARCHAR("].iter().any(|ty| from.starts_with(ty))
            && runtime.with_read(|rt| rt.dateformat.eq_ignore_ascii_case("mdy") || rt.dateformat.eq_ignore_ascii_case("ymd")) => {}
        _ => return None,
    }
    Some(Value::Text(if to_date { date_text(dt.date()) } else { milliseconds_text(round_sql_datetime(dt).ok()?) }))
}

/// The table name in a truncation error. A temporary table has its internal name.
fn target_name(runtime: &SessionRuntimeInfo, table: &str) -> String {
    match table.split_once('.') {
        Some((_, name)) if name.starts_with('#') => {
            let id = runtime.temp_object_ids.get(&name.to_ascii_lowercase()).copied().unwrap_or(0);
            format!("tempdb.dbo.{}", crate::schema::temp_internal_name(name, id.into()))
        }
        Some((_, name)) if name.starts_with('@') => {
            // The internal name of a table variable is a hexadecimal number.
            let id = name.bytes().fold(0x811C_9DC5_u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
            format!("tempdb.dbo.#{id:08X}")
        }
        _ => format!("{}.{table}", runtime.db_name),
    }
}

pub(super) fn register_string_and_convert_udfs(
    conn: &Connection,
    runtime: RuntimeSlot,
) -> rusqlite::Result<()> {
    // 3. GUID
    reg_volatile(conn, "tsql_newid", 0, |_ctx| {
        super::note_changing_value();
        Ok(Uuid::new_v4().as_bytes().to_vec())
    })?;
    for (name, inverse) in [("tsql_guid_key", false), ("tsql_guid_value", true)] {
        reg_det(conn, name, 1, move |ctx| {
            let invalid = || tsql_udf_err(8169, 16, 2, "Conversion failed when converting from a character string to uniqueidentifier.");
            let bytes = match ctx.get_raw(0) {
                ValueRef::Null => return Ok(None),
                ValueRef::Blob(b) => b.try_into().map_err(|_| invalid())?,
                ValueRef::Text(t) if !inverse => {
                    parse_guid_str(std::str::from_utf8(t).map_err(|_| invalid())?).map_err(|_| invalid())?
                }
                _ => return Err(invalid()),
            };
            Ok(Some(if inverse {
                pockettsql_types::guid_from_order_key(bytes)
            } else {
                pockettsql_types::guid_order_key(bytes)
            }))
        })?;
    }
    reg_det(conn, "tsql_guid_str", 1, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Blob(b) if b.len() == 16 => {
                let arr: [u8; 16] = b.try_into().unwrap();
                Ok(Value::Text(format_guid_upper(&arr)))
            }
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("");
                Ok(Value::Text(s.to_ascii_uppercase()))
            }
            _ => Ok(Value::Null),
        }
    })?;

    // 4. String functions (T-SQL semantics!)
    for arity in [1, 2] {
        reg_det(conn, "tsql_len", arity, |ctx| {
            use pockettsql_types::Collation;
            let coll = if ctx.len() == 1 {
                // Preserve scalar counting for legacy stored expressions.
                Collation::of_characters()
            } else {
                ctx.get_raw(1).as_str().ok().and_then(Collation::from_name)
                    .ok_or_else(|| tsql_udf_err(448, 16, 1, "Invalid LEN collation."))?
            };
            let len = match ctx.get_raw(0) {
                ValueRef::Null => return Ok(Value::Null),
                ValueRef::Text(t) => coll.text_len(std::str::from_utf8(t)
                    .map_err(|_| tsql_udf_err(245, 16, 1, "Invalid LEN input."))?),
                ValueRef::Blob(b) => pockettsql_types::util::binary_len(b),
                other => coll.text_len(&value_ref_to_string(other)),
            };
            Ok(Value::Integer(i64::try_from(len)
                .map_err(|_| tsql_udf_err(8115, 16, 1, "LEN overflow."))?))
        })?;
    }
    reg_det(conn, "tsql_decimal_datalength", 2, |ctx| {
        let value = ctx.get_raw(0);
        if matches!(value, ValueRef::Null) { return Ok(Value::Null); }
        let bytes = value_ref_to_decimal(value)?.data_length(ctx.get::<u8>(1)?)
            .map_err(|e| tsql_udf_err(e.number, e.severity, e.state, &e.message))?;
        Ok(Value::Integer(i64::from(bytes)))
    })?;
    for (name, arity) in [("tsql_datalength", 1), ("tsql_datalength_ansi", 1), ("tsql_datalength_ansi", 2)] {
        reg_det(conn, name, arity, move |ctx| {
            let overflow = || tsql_udf_err(8115, 16, 1, "DATALENGTH overflow.");
            let bytes = match ctx.get_raw(0) {
                ValueRef::Null => return Ok(Value::Null),
                ValueRef::Blob(b) => b.len(),
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t)
                        .map_err(|_| tsql_udf_err(245, 16, 1, "Invalid DATALENGTH input."))?;
                    if arity == 2 {
                        let info = ctx.get_raw(1).as_str().ok().and_then(pockettsql_types::CollationInfo::find)
                            .ok_or_else(|| tsql_udf_err(448, 16, 1, "Invalid DATALENGTH collation."))?;
                        pockettsql_types::CodePage::stored_bytes(info.code_page, s)
                    } else if name == "tsql_datalength_ansi" {
                        // Legacy persisted expressions used the SQLite byte count.
                        t.len()
                    } else {
                        s.encode_utf16().count().checked_mul(2).ok_or_else(overflow)?
                    }
                }
                ValueRef::Integer(_) => 4,
                ValueRef::Real(_) => 8,
            };
            Ok(Value::Integer(i64::try_from(bytes).map_err(|_| overflow())?))
        })?;
    }
    for (name, offset) in [("tsql_substring", 0), ("tsql_substring_collated", 1)] {
        reg_det(conn, name, -1, move |ctx| {
            use pockettsql_types::Collation;
            if !(offset + 2..=offset + 3).contains(&ctx.len()) {
                return Err(tsql_udf_err(174, 15, 1, "Invalid SUBSTRING arity."));
            }
            if (offset..ctx.len()).any(|i| matches!(ctx.get_raw(i), ValueRef::Null)) {
                return Ok(Value::Null);
            }
            let sc = if offset == 0 {
                true
            } else {
                match ctx.get_raw(0) {
                    ValueRef::Integer(flags) => flags & 1 == 1,
                    // Stored expressions may still pass the collation name.
                    name => name.as_str().ok().and_then(Collation::from_name)
                        .ok_or_else(|| tsql_udf_err(448, 16, 1, "Invalid SUBSTRING collation."))?
                        .supplementary_characters(),
                }
            };
            // Clip the one-based interval after computing its exclusive end.
            let start = i128::from(int_arg(ctx, offset + 1)?) - 1;
            let end = if ctx.len() == offset + 3 {
                let len = int_arg(ctx, offset + 2)?;
                if len < 0 {
                    let narrow = offset == 1 && matches!(ctx.get_raw(0), ValueRef::Integer(flags) if flags & 2 != 0);
                    return Err(tsql_udf_err(537, 16, if narrow { 2 } else { 3 }, "Invalid length parameter passed to the LEFT or SUBSTRING function."));
                }
                start + i128::from(len)
            } else {
                i128::MAX
            };
            let clip = |n: i128| usize::try_from(n.max(0)).unwrap_or(usize::MAX);
            let (lo, hi) = (clip(start), clip(end));
            if let ValueRef::Blob(bytes) = ctx.get_raw(offset) {
                return Ok(Value::Blob(bytes[lo.min(bytes.len())..hi.min(bytes.len())].to_vec()));
            }
            let text = ctx.get_raw(offset).as_str()
                .map_err(|_| tsql_udf_err(8116, 16, 1, "Invalid SUBSTRING input."))?;
            Ok(Value::Text(slice_text(text, lo, hi, sc)?.to_owned()))
        })?;
    }
    reg_det(conn, "tsql_like", -1, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let pat = value_ref_to_string(ctx.get_raw(1));
        let esc = if ctx.len() >= 3 && !matches!(ctx.get_raw(2), ValueRef::Null) {
            value_ref_to_string(ctx.get_raw(2)).chars().next()
        } else {
            None
        };
        Ok(Value::Integer(if tsql_like_matches(&s, &pat, esc, false) { 1 } else { 0 }))
    })?;
    // Stored expressions of older versions use the first name for all types.
    for (name, ignore_blanks) in [("tsql_like_collated", false), ("tsql_like_ansi", true)] {
        reg_det(conn, name, 4, move |ctx| {
            if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
                return Ok(Value::Null);
            }
            let text = |value| match value {
                ValueRef::Text(text) => String::from_utf8_lossy(text),
                other => value_ref_to_string(other).into(),
            };
            let (s, pat) = (text(ctx.get_raw(0)), text(ctx.get_raw(1)));
            let esc = if matches!(ctx.get_raw(2), ValueRef::Null) {
                None
            } else {
                let escape = value_ref_to_string(ctx.get_raw(2));
                let mut chars = escape.chars();
                let (Some(c), None) = (chars.next(), chars.next()) else {
                    return Err(tsql_udf_err(506, 16, if ignore_blanks { 1 } else { 2 }, format!(
                        "The invalid escape character \"{escape}\" was specified in a LIKE predicate.")));
                };
                Some(c)
            };
            use pockettsql_types::Collation;
            let collation = match ctx.get_raw(3) {
                // Previously persisted expressions used a case-sensitive flag.
                ValueRef::Integer(0) => Collation::default(),
                ValueRef::Integer(1) => Collation::binary(),
                value => value.as_str().ok().and_then(Collation::from_name)
                    .ok_or_else(|| tsql_udf_err(448, 16, 1, "Invalid collation for LIKE."))?,
            };
            Ok(Value::Integer(i64::from(pockettsql_types::util::like_collated(&s, &pat, esc, collation, ignore_blanks))))
        })?;
    }
    for (name, upper) in [("tsql_upper", true), ("tsql_lower", false)] {
        reg_det(conn, name, 2, move |ctx| {
            let value = ctx.get_raw(0);
            if matches!(value, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let rules = match ctx.get_raw(1) {
                ValueRef::Integer(rules @ 0..=5) => rules as u8,
                _ => return Err(tsql_udf_err(448, 16, 1, "Invalid case mapping collation.")),
            };
            let converted;
            let text = if let Ok(text) = value.as_str() {
                text
            } else {
                converted = value_ref_to_string(value);
                &converted
            };
            Ok(Value::Text(pockettsql_types::collation::map_case(rules, text, upper)))
        })?;
    }
    for (name, ignore_blanks) in [("tsql_patindex", false), ("tsql_patindex_ansi", true)] {
        // Stored expressions of earlier versions have two arguments.
        for arity in [2, 3] { reg_det(conn, name, arity, move |ctx| {
            use pockettsql_types::Collation;
            if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
                return Ok(Value::Null);
            }
            let pat = value_ref_to_string(ctx.get_raw(0));
            let s = value_ref_to_string(ctx.get_raw(1));
            let coll = if arity == 2 { Collation::default() } else {
                ctx.get_raw(2).as_str().ok().and_then(Collation::from_name)
                    .ok_or_else(|| tsql_udf_err(448, 16, 1, "Invalid PATINDEX collation."))?
            };
            Ok(Value::Integer(tsql_patindex_pos(&pat, &s, coll, ignore_blanks)))
        })?; }
    }
    // Keep the original three-argument entry point for stored expressions.
    for (name, arity) in [("tsql_replace_ci", 3), ("tsql_replace_collated", 5)] {
        reg_det(conn, name, arity, |ctx| {
            use pockettsql_types::{Collation, SqlType, util};
            if (0..3).any(|i| matches!(ctx.get_raw(i), ValueRef::Null)) {
                return Ok(Value::Null);
            }
            let (coll, ty) = if ctx.len() == 3 {
                (Collation::default(), SqlType::NVarChar(None))
            } else {
                let coll = ctx.get_raw(3).as_str().ok().and_then(Collation::from_name)
                    .ok_or_else(|| tsql_udf_err(448, 16, 1, "Invalid REPLACE collation."))?;
                let ty = ctx.get_raw(4).as_str().ok().and_then(SqlType::deserialize_spec)
                    .filter(|ty| matches!(ty, SqlType::NVarChar(_) | SqlType::VarChar(_)))
                    .ok_or_else(|| tsql_udf_err(50000, 16, 1, "Invalid REPLACE result domain."))?;
                (coll, ty)
            };
            let [text, from, to] = [0, 1, 2].map(|i| value_ref_to_string(ctx.get_raw(i)));
            Ok(Value::Text(util::replace_text(&text, &from, &to, coll, &ty)))
        })?;
    }
    reg_det(conn, "tsql_translate", 4, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) || matches!(ctx.get_raw(2), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let from_chars: Vec<char> = value_ref_to_string(ctx.get_raw(1)).chars().collect();
        let to_chars: Vec<char> = value_ref_to_string(ctx.get_raw(2)).chars().collect();
        if from_chars.len() != to_chars.len() {
            return Err(tsql_udf_err(9828, 16, 1, "The second and third arguments of the TRANSLATE built-in function must contain an equal number of characters."));
        }
        let coll = ctx.get_raw(3).as_str().ok().and_then(pockettsql_types::Collation::from_name)
            .ok_or_else(|| tsql_udf_err(448, 16, 1, "Invalid TRANSLATE collation."))?;
        let same = |a: char, b: char| a == b
            || coll.compare(a.encode_utf8(&mut [0; 4]), b.encode_utf8(&mut [0; 4])) == std::cmp::Ordering::Equal;
        let mut out = String::with_capacity(s.len());
        for ch in s.chars() {
            if let Some(pos) = from_chars.iter().position(|c| same(*c, ch)) {
                out.push(to_chars[pos]);
            } else {
                out.push(ch);
            }
        }
        Ok(Value::Text(out))
    })?;
    reg_det(conn, "tsql_space", 1, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let n: i64 = ctx.get(0)?;
        if n < 0 {
            return Ok(Value::Null);
        }
        Ok(Value::Text(" ".repeat(usize::try_from(n).unwrap_or(8000).min(8000))))
    })?;
    reg_det(conn, "tsql_quotename", -1, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        if s.contains('\0') || s.encode_utf16().count() > 128 || (ctx.len() >= 2 && matches!(ctx.get_raw(1), ValueRef::Null)) {
            return Ok(Value::Null);
        }
        let qc = if ctx.len() >= 2 {
            value_ref_to_string(ctx.get_raw(1)).chars().next().unwrap_or('[')
        } else {
            '['
        };
        let (open, close) = match qc {
            '[' | ']' => ('[', ']'),
            '(' | ')' => ('(', ')'),
            '{' | '}' => ('{', '}'),
            '<' | '>' => ('<', '>'),
            '\'' => ('\'', '\''),
            '"' => ('"', '"'),
            '`' => ('`', '`'),
            _ => return Ok(Value::Null),
        };
        let escaped = s.replace(close, &format!("{close}{close}"));
        Ok(Value::Text(format!("{open}{escaped}{close}")))
    })?;
    reg_det(conn, "tsql_parsename", 2, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let obj = value_ref_to_string(ctx.get_raw(0));
        let idx: i64 = ctx.get(1)?;
        if !(1..=4).contains(&idx) {
            return Ok(Value::Null);
        }
        let Some(parts) = multipart_identifier(&obj) else { return Ok(Value::Null); };
        Ok(parts.iter().rev().nth(idx as usize - 1)
            .filter(|part| !part.is_empty()).map_or(Value::Null, |part| Value::Text(part.clone())))
    })?;
    reg_det(conn, "tsql_ascii", 2, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let text = value_ref_to_string(ctx.get_raw(0));
        let first = text.chars().next().map(String::from).unwrap_or_default();
        let bytes = pockettsql_types::CodePage::find(ctx.get(1)?)
            .map_or_else(|| first.as_bytes().to_vec(), |page| page.encode(&first).into_owned());
        Ok(bytes.first().map_or(Value::Null, |byte| Value::Integer(i64::from(*byte))))
    })?;
    reg_det(conn, "tsql_ascii", 1, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        match s.bytes().next() {
            Some(b) => Ok(Value::Integer(b as i64)),
            None => Ok(Value::Null),
        }
    })?;
    reg_det(conn, "tsql_unicode", 1, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        match s.chars().next() {
            Some(c) => Ok(Value::Integer(c as u32 as i64)),
            None => Ok(Value::Null),
        }
    })?;
    reg_det(conn, "tsql_char", 1, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let Some(code) = value_ref_to_codepoint(ctx.get_raw(0)) else {
            return Ok(Value::Null);
        };
        Ok(u8::try_from(code).map_or(Value::Null, |byte| {
            Value::Text(database_character(byte).to_string())
        }))
    })?;
    reg_det(conn, "tsql_nchar", 1, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let Some(code) = value_ref_to_codepoint(ctx.get_raw(0)) else {
            return Ok(Value::Null);
        };
        match u16::try_from(code).ok().and_then(|code| char::from_u32(u32::from(code))) {
            Some(c) => Ok(Value::Text(c.to_string())),
            None => Ok(Value::Null),
        }
    })?;
    reg_det(conn, "tsql_choose", -1, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let idx: i64 = ctx.get(0)?;
        if idx < 1 || (idx as usize) >= ctx.len() {
            return Ok(Value::Null);
        }
        ctx.get::<Value>(idx as usize)
    })?;
    reg_det(conn, "tsql_sign", 1, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Integer(i) => Ok(Value::Integer(i.signum())),
            ValueRef::Real(f) => Ok(Value::Integer(if f > 0.0 { 1 } else if f < 0.0 { -1 } else { 0 })),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("").trim();
                let d = SqlDecimal::parse(s).map_err(|e| rusqlite::Error::UserFunctionError(e.message.into()))?;
                Ok(Value::Integer(if d.unscaled > 0 { 1 } else if d.unscaled < 0 { -1 } else { 0 }))
            }
            _ => Ok(Value::Null),
        }
    })?;
    // SQLite ABS, FLOOR and CEIL convert textual decimals to double.
    for op in ["tsql_dec_abs", "tsql_dec_floor", "tsql_dec_ceil"] {
        reg_det(conn, op, 1, move |ctx| {
            if matches!(ctx.get_raw(0), ValueRef::Null) {
                return Ok(Value::Null);
            }
            let mut d = value_ref_to_decimal(ctx.get_raw(0))?;
            if op == "tsql_dec_abs" {
                d.unscaled = d.unscaled.checked_abs().ok_or_else(round_overflow)?;
            } else {
                let factor = 10_i128.pow(u32::from(d.scale));
                let q = d.unscaled.div_euclid(factor);
                let up = op == "tsql_dec_ceil" && d.unscaled.rem_euclid(factor) != 0;
                d.unscaled = q + i128::from(up);
                d.scale = 0;
            }
            Ok(Value::Text(d.to_string()))
        })?;
    }
    reg_det(conn, "tsql_round", -1, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let position = |i| i32::try_from(int_arg(ctx, i)?).map_err(|_| round_overflow());
        let digits = position(1)?;
        let trunc = ctx.len() >= 3 && !matches!(ctx.get_raw(2), ValueRef::Null) && position(2)? != 0;
        match ctx.get_raw(0) {
            ValueRef::Integer(i) => {
                let rounded = round_exact(SqlDecimal::from_i64(i), i64::from(digits), trunc)?;
                Ok(Value::Integer(i64::try_from(rounded.unscaled).map_err(|_| round_overflow())?))
            }
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("").trim();
                if let Ok(d) = SqlDecimal::parse(s) {
                    let rounded = round_exact(d, i64::from(digits), trunc)?;
                    if ctx.len() > 3 && rounded.unscaled.unsigned_abs() >= 10_u128.pow(ctx.get(3)?) {
                        return Err(tsql_udf_err(8115, 16, 2, "Arithmetic overflow error converting expression to data type numeric."));
                    }
                    Ok(Value::Text(rounded.to_string()))
                } else {
                    let f: f64 = s.parse().map_err(|_| rusqlite::Error::UserFunctionError("Invalid number in ROUND".into()))?;
                    Ok(Value::Real(round_f64(f, digits, trunc)))
                }
            }
            ValueRef::Real(f) => Ok(Value::Real(round_f64(f, digits, trunc))),
            _ => Ok(Value::Null),
        }
    })?;
    reg_math(conn, &runtime, "tsql_power", 2, |ctx| {
        let Some((b, e)) = get_f64_pair(ctx.get_raw(0), ctx.get_raw(1))? else {
            return Ok(Value::Null);
        };
        if b == 0.0 && e < 0.0 {
            return Err(tsql_udf_err(8134, 16, 1, "Divide by zero error encountered."));
        }
        let power = b.powf(e);
        if power.is_nan() {
            return Err(tsql_udf_err(3623, 16, 1, "An invalid floating point operation occurred."));
        }
        if power.is_infinite() {
            return Err(tsql_udf_err(8115, 16, 2, "Arithmetic overflow error converting expression to data type float."));
        }
        Ok(Value::Real(power))
    })?;
    reg_math(conn, &runtime, "tsql_sqrt", 1, |ctx| {
        let Some(x) = get_f64_arg(ctx.get_raw(0))? else {
            return Ok(Value::Null);
        };
        if x < 0.0 {
            return Err(tsql_udf_err(3623, 16, 1, "An invalid floating point operation occurred."));
        }
        Ok(Value::Real(x.sqrt()))
    })?;
    reg_math(conn, &runtime, "tsql_log", -1, |ctx| {
        if ctx.is_empty() {
            return Err(rusqlite::Error::UserFunctionError("LOG requires at least 1 arg".into()));
        }
        let Some(x) = get_f64_arg(ctx.get_raw(0))? else {
            return Ok(Value::Null);
        };
        if x <= 0.0 {
            return Err(tsql_udf_err(3623, 16, 1, "An invalid floating point operation occurred."));
        }
        if ctx.len() >= 2 {
            let Some(base) = get_f64_arg(ctx.get_raw(1))? else {
                return Ok(Value::Null);
            };
            if base <= 0.0 || base == 1.0 {
                return Err(tsql_udf_err(3623, 16, 1, "An invalid floating point operation occurred."));
            }
            Ok(Value::Real(x.log(base)))
        } else {
            Ok(Value::Real(x.ln()))
        }
    })?;
    reg_math(conn, &runtime, "tsql_log10", 1, |ctx| {
        let Some(x) = get_f64_arg(ctx.get_raw(0))? else {
            return Ok(Value::Null);
        };
        if x <= 0.0 {
            return Err(tsql_udf_err(3623, 16, 1, "An invalid floating point operation occurred."));
        }
        Ok(Value::Real(x.log10()))
    })?;
    reg_math(conn, &runtime, "tsql_exp", 1, |ctx| {
        let Some(x) = get_f64_arg(ctx.get_raw(0))? else {
            return Ok(Value::Null);
        };
        Ok(Value::Real(x.exp()))
    })?;
    let register_ceil_or_floor = |name: &str, is_ceil: bool| {
        conn.create_scalar_function(name, 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
            match ctx.get_raw(0) {
                ValueRef::Null => Ok(Value::Null),
                ValueRef::Integer(i) => Ok(Value::Integer(i)),
                ValueRef::Real(f) => Ok(Value::Real(if is_ceil { f.ceil() } else { f.floor() })),
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("").trim();
                    if let Ok(d) = SqlDecimal::parse(s) {
                        let factor = 10_i128.pow(d.scale as u32);
                        let q = d.unscaled / factor;
                        let r = d.unscaled % factor;
                        let whole = if r == 0 {
                            q
                        } else if is_ceil && r > 0 {
                            q + 1
                        } else if !is_ceil && r < 0 {
                            q - 1
                        } else {
                            q
                        };
                        Ok(Value::Text(SqlDecimal::from_i64(whole as i64).to_string()))
                    } else {
                        let f: f64 = s.parse().map_err(|_| rusqlite::Error::UserFunctionError("Invalid number in CEIL/FLOOR".into()))?;
                        Ok(Value::Real(if is_ceil { f.ceil() } else { f.floor() }))
                    }
                }
                _ => Ok(Value::Null),
            }
        })
    };
    register_ceil_or_floor("CEIL", true)?;
    register_ceil_or_floor("CEILING", true)?;
    register_ceil_or_floor("FLOOR", false)?;
    reg_fn(conn, "tsql_raise_err", 2, |ctx| {
        let code: i64 = ctx.get(0).unwrap_or(50000);
        let msg = value_ref_to_string(ctx.get_raw(1));
        Err::<Value, _>(rusqlite::Error::UserFunctionError(format!("TSQL_ERR_{code}:{msg}").into()))
    })?;
    // The value of a NOT NULL column. The error has the form of SQLite.
    reg_fn(conn, "tsql_missing", 1, |ctx| {
        let column = value_ref_to_string(ctx.get_raw(0));
        Err::<Value, _>(rusqlite::Error::UserFunctionError(format!("NOT NULL constraint failed: {column}").into()))
    })?;
    reg_fn(conn, "tsql_maxrec_step", 2, |ctx| {
        let depth: i64 = ctx.get(0).unwrap_or(0);
        let limit: i64 = ctx.get(1).unwrap_or(100);
        if depth >= limit {
            return Err(rusqlite::Error::UserFunctionError(
                format!("TSQL_ERR_530:The statement terminated. The maximum recursion {limit} has been exhausted before statement completion.").into(),
            ));
        }
        Ok(Value::Integer(depth + 1))
    })?;
    // SET column.WRITE(value, offset, length). Text counts UTF-16 units.
    reg_det(conn, "tsql_write_part", 5, |ctx| {
        fn splice<T: Clone>(old: &[T], new: Option<&[T]>, offset: Option<i64>, length: Option<i64>) -> Option<Vec<T>> {
            let at = offset.map_or(Some(old.len()), |n| usize::try_from(n).ok().filter(|n| *n <= old.len()))?;
            let mut out = old[..at].to_vec();
            let Some(new) = new else { return Some(out) };
            out.extend_from_slice(new);
            if let Some(length) = length.filter(|_| offset.is_some()) {
                let end = at.saturating_add(usize::try_from(length).unwrap_or(usize::MAX)).min(old.len());
                out.extend_from_slice(&old[end..]);
            }
            Some(out)
        }
        let (offset, length) = (ctx.get::<Option<i64>>(2)?, ctx.get::<Option<i64>>(3)?);
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            let column = value_ref_to_string(ctx.get_raw(4));
            return Err(tsql_udf_err(5302, 16, 1, format!("Mutator 'write()' on '{column}' cannot be called on a null value.")));
        }
        if offset.is_some_and(|n| n < 0) || length.is_some_and(|n| n < 0) {
            return Err(tsql_udf_err(583, 16, 0, "Negative offset or length in write."));
        }
        let missing = matches!(ctx.get_raw(1), ValueRef::Null);
        let written = if let ValueRef::Blob(old) = ctx.get_raw(0) {
            let new = if missing { None } else { Some(ctx.get_raw(1).as_bytes()?) };
            splice(old, new, offset, length).map(Value::Blob)
        } else {
            let old: Vec<u16> = value_ref_to_string(ctx.get_raw(0)).encode_utf16().collect();
            let new: Option<Vec<u16>> = (!missing).then(|| value_ref_to_string(ctx.get_raw(1)).encode_utf16().collect());
            splice(&old, new.as_deref(), offset, length).map(|units| Value::Text(String::from_utf16_lossy(&units)))
        };
        written.ok_or_else(|| tsql_udf_err(582, 16, 0, "Offset is greater than the length of the column to be updated in write."))
    })?;
    for (name, right) in [("tsql_left", false), ("tsql_right", true)] {
        for arity in [2, 4] {
            reg_det(conn, name, arity, move |ctx| {
                let input = ctx.get_raw(0);
                if matches!(input, ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
                    return Ok(Value::Null);
                }
                let n = int_arg(ctx, 1)?;
                // Bit 0: supplementary characters, 1: not Unicode, 2: (max).
                let flags = if arity == 4 { int_arg(ctx, 2)? } else { 1 };
                if n < 0 {
                    let narrow = flags & 2 != 0;
                    return Err(if right {
                        tsql_udf_err(536, 16, if narrow { 2 } else if flags & 4 != 0 { 5 } else { 4 }, "Invalid length parameter passed to the RIGHT function.")
                    } else {
                        tsql_udf_err(537, 16, if narrow { 2 } else { 3 }, "Invalid length parameter passed to the LEFT or SUBSTRING function.")
                    });
                }
                let sc = flags & 1 == 1;
                let binary = arity == 4 && int_arg(ctx, 3)? != 0;
                let value = implicit_text(input, binary)?;
                let text = value.as_ref();
                let count = usize::try_from(n).unwrap_or(usize::MAX);
                let result = if right {
                    let units = if text.is_ascii() { text.len() } else if sc {
                        text.chars().count()
                    } else {
                        text.encode_utf16().count()
                    };
                    slice_text(text, units.saturating_sub(count), units, sc)?
                } else {
                    slice_text(text, 0, count, sc)?
                };
                Ok(Value::Text(result.to_owned()))
            })?;
        }
    }
    reg_det(conn, "tsql_charindex", -1, |ctx| {
        use pockettsql_types::{Collation, util};
        // Older persisted expressions omit the collation and optional start.
        if !(2..=4).contains(&ctx.len()) {
            return Err(tsql_udf_err(174, 15, 1, "CHARINDEX requires 2 or 3 arguments."));
        }
        if (0..ctx.len().min(3)).any(|i| matches!(ctx.get_raw(i), ValueRef::Null)) {
            return Ok(Value::Null);
        }
        let start = if ctx.len() < 3 { 1 } else {
            match ctx.get_raw(2) {
                ValueRef::Integer(n) => n,
                v => value_ref_to_string(v).trim().parse::<i64>()
                    .map_err(|_| tsql_udf_err(245, 16, 1, "Invalid CHARINDEX start position."))?,
            }
        };
        let coll = if ctx.len() == 4 {
            ctx.get_raw(3).as_str().ok().and_then(Collation::from_name)
                .ok_or_else(|| tsql_udf_err(448, 16, 1, "Invalid CHARINDEX collation."))?
        } else { Collation::default() };
        let pos = match (ctx.get_raw(0), ctx.get_raw(1)) {
            (ValueRef::Blob(a), ValueRef::Blob(b)) => util::binary_index(a, b, start),
            (ValueRef::Text(a), ValueRef::Text(b)) => util::charindex(
                std::str::from_utf8(a).map_err(|_| tsql_udf_err(245, 16, 1, "Invalid search text."))?,
                std::str::from_utf8(b).map_err(|_| tsql_udf_err(245, 16, 1, "Invalid source text."))?,
                start, coll),
            (a, b) => util::charindex(&value_ref_to_string(a), &value_ref_to_string(b), start, coll),
        };
        Ok(Value::Integer(i64::try_from(pos)
            .map_err(|_| tsql_udf_err(8115, 16, 1, "CHARINDEX position overflow."))?))
    })?;
    for arity in [4, 8] {
        reg_det(conn, "tsql_stuff", arity, move |ctx| {
            use pockettsql_types::{Collation, SqlType, util};
            if (0..3).any(|i| matches!(ctx.get_raw(i), ValueRef::Null)) {
                return Ok(Value::Null);
            }
            let start = int_arg(ctx, 1)?;
            let len = int_arg(ctx, 2)?;
            if start <= 0 || len < 0 { return Ok(Value::Null); }
            let (coll, ty) = if arity == 4 {
                (Collation::of_characters(), SqlType::NVarChar(None))
            } else {
                let coll = ctx.get_raw(4).as_str().ok().and_then(Collation::from_name)
                    .ok_or_else(|| tsql_udf_err(448, 16, 1, "Invalid STUFF collation."))?;
                let ty = ctx.get_raw(5).as_str().ok().and_then(SqlType::deserialize_spec)
                    .filter(|ty| matches!(ty, SqlType::NVarChar(_) | SqlType::VarChar(_)))
                    .ok_or_else(|| tsql_udf_err(8116, 16, 1, "Invalid STUFF result domain."))?;
                (coll, ty)
            };
            let text = implicit_text(ctx.get_raw(0), arity == 8 && int_arg(ctx, 6)? != 0)?;
            let sc = coll.supplementary_characters();
            let lo = usize::try_from(start - 1).unwrap_or(usize::MAX);
            let hi = lo.saturating_add(usize::try_from(len).unwrap_or(usize::MAX));
            let prefix = slice_text(&text, 0, lo, sc)?;
            if prefix.len() == text.len() { return Ok(Value::Null); }
            let suffix = slice_text(&text, hi, usize::MAX, sc)?;
            let replacement = if matches!(ctx.get_raw(3), ValueRef::Null) {
                std::borrow::Cow::Borrowed("")
            } else {
                implicit_text(ctx.get_raw(3), arity == 8 && int_arg(ctx, 7)? != 0)?
            };
            Ok(Value::Text(util::splice_text(prefix, &replacement, suffix, coll, &ty)))
        })?;
    }
    for arity in [2, 5] {
        reg_det(conn, "tsql_replicate", arity, move |ctx| {
            use pockettsql_types::{Collation, SqlType};
            let input = ctx.get_raw(0);
            if matches!(input, ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
                return Ok(Value::Null);
            }
            let n = int_arg(ctx, 1)?;
            if n < 0 { return Ok(Value::Null); }
            if n == 0 { return Ok(Value::Text(String::new())); }
            let value = implicit_text(input, arity == 5 && int_arg(ctx, 4)? != 0)?;
            let text = value.as_ref();
            if text.is_empty() { return Ok(Value::Text(String::new())); }
            let mut copies = usize::try_from(n).unwrap_or(usize::MAX);
            if arity == 5 {
                let ty = ctx.get_raw(2).as_str().ok().and_then(SqlType::deserialize_spec)
                    .ok_or_else(|| tsql_udf_err(8116, 16, 1, "Invalid REPLICATE domain."))?;
                let limit = match ty {
                    SqlType::NVarChar(Some(_)) => 4000 / text.encode_utf16().count(),
                    SqlType::VarChar(Some(_)) => {
                        let coll = ctx.get_raw(3).as_str().ok().and_then(Collation::from_name)
                            .ok_or_else(|| tsql_udf_err(448, 16, 1, "Invalid REPLICATE collation."))?;
                        8000 / coll.varchar_bytes(text)
                    }
                    SqlType::VarChar(None) | SqlType::NVarChar(None) => usize::MAX,
                    _ => return Err(tsql_udf_err(8116, 16, 1, "Invalid REPLICATE type.")),
                };
                copies = copies.min(limit);
            }
            // SQLite scalar results must be contiguous. Reject oversized MAX
            // expansions before allocating instead of returning a partial value.
            let resource_error = || tsql_udf_err(701, 17, 1, "REPLICATE exceeds the scalar memory budget.");
            let size = text.len().checked_mul(copies).filter(|n| *n <= MAX_SCALAR_TEXT_BYTES)
                .ok_or_else(resource_error)?;
            let mut result = String::new();
            result.try_reserve_exact(size).map_err(|_| resource_error())?;
            if copies > 0 {
                result.push_str(text);
                while result.len() < size {
                    result.extend_from_within(..result.len().min(size - result.len()));
                }
            }
            Ok(Value::Text(result))
        })?;
    }
    reg_det(conn, "tsql_reverse", 1, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        Ok(Value::Text(s.chars().rev().collect()))
    })?;
    // Stored definitions may still call the untyped variants.
    for name in ["tsql_concat", "tsql_concat_ws", "tsql_concat_typed"] {
        reg_det(conn, name, -1, move |ctx| {
            use pockettsql_types::{Collation, SqlType, util};
            let invalid = || tsql_udf_err(8116, 16, 1, "Invalid CONCAT domain.");
            let (offset, separated, ty, coll, binary) = if name == "tsql_concat_typed" {
                if ctx.len() < 6 { return Err(invalid()); }
                let ty = ctx.get_raw(1).as_str().ok().and_then(SqlType::deserialize_spec)
                    .filter(|t| matches!(t, SqlType::VarChar(_) | SqlType::NVarChar(_))).ok_or_else(invalid)?;
                let coll = ctx.get_raw(2).as_str().ok().and_then(Collation::from_name).ok_or_else(invalid)?;
                let flags = ctx.get_raw(3).as_str().map_err(|_| invalid())?.as_bytes();
                if flags.len() != ctx.len() - 4 { return Err(invalid()); }
                (4, int_arg(ctx, 0)? != 0, ty, coll, flags)
            } else {
                (0, name == "tsql_concat_ws", SqlType::NVarChar(None), Collation::default(), &[][..])
            };
            let piece = |i| implicit_text(ctx.get_raw(i), binary.get(i - offset) == Some(&b'1'));
            let separator = if separated && ctx.len() > offset && !matches!(ctx.get_raw(offset), ValueRef::Null) {
                piece(offset)?
            } else {
                std::borrow::Cow::Borrowed("")
            };
            let mut pieces = Vec::with_capacity(ctx.len() - offset);
            let mut bytes = 0usize;
            for i in offset + usize::from(separated)..ctx.len() {
                if matches!(ctx.get_raw(i), ValueRef::Null) { continue; }
                let part = piece(i)?;
                if !pieces.is_empty() { bytes = bytes.saturating_add(separator.len()); }
                bytes = bytes.saturating_add(part.len());
                if matches!(ty, SqlType::VarChar(None) | SqlType::NVarChar(None)) && bytes > MAX_SCALAR_TEXT_BYTES {
                    return Err(tsql_udf_err(701, 17, 1, "CONCAT exceeds the scalar memory budget."));
                }
                pieces.push(part);
            }
            Ok(Value::Text(util::concat_text(pieces.iter().map(|p| p.as_ref()), &separator, coll, &ty)))
        })?;
    }

    // 5. Conditional / Conversion
    reg_det(conn, "tsql_bytes_to_nvarchar", 1, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Blob(b) => {
                let units: Vec<u16> = b
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                Ok(Value::Text(String::from_utf16_lossy(&units)))
            }
            other => Ok(Value::Text(value_ref_to_string(other))),
        }
    })?;
    reg_det(conn, "tsql_bytes_to_varchar", 1, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Blob(b) => Ok(Value::Text(String::from_utf8_lossy(b).into_owned())),
            other => Ok(Value::Text(value_ref_to_string(other))),
        }
    })?;
    reg_det(conn, "tsql_display_cell", 1, |ctx| {
        let v = ctx.get_raw(0);
        match v {
            ValueRef::Blob(_) => Ok(Value::Text(value_ref_to_string(v))),
            ValueRef::Text(t) => std::str::from_utf8(t).map(|s| Value::Text(s.to_owned()))
                .map_err(|e| rusqlite::Error::UserFunctionError(e.into())),
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Integer(i) => Ok(Value::Integer(i)),
            ValueRef::Real(f) => Ok(Value::Real(f)),
        }
    })?;
    reg_det(conn, "tsql_json_safe", 1, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Integer(i) => Ok(Value::Integer(i)),
            ValueRef::Real(f) => Ok(Value::Real(f)),
            ValueRef::Text(t) => Ok(Value::Text(String::from_utf8_lossy(t).into_owned())),
            ValueRef::Blob(b) => Ok(Value::Text(format!("{BLOB_JSON_SENTINEL}{}", hex_bytes(b)))),
        }
    })?;
    reg_det(conn, "tsql_apply_pack", 1, |ctx| apply::encode(ctx.get_raw(0)))?;
    reg_det(conn, "tsql_apply_unpack", 1, |ctx| apply::decode(ctx.get_raw(0)))?;
    reg_det(conn, "tsql_for_json", 2, |ctx| {
        let spec_s: String = ctx.get(0)?;
        let rows_s: String = ctx.get(1)?;
        format_rows_as_json_udf(&spec_s, &rows_s)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))
    })?;
    reg_det(conn, "tsql_iif", 3, |ctx| {
        let cond = match ctx.get_raw(0) {
            ValueRef::Null => false,
            ValueRef::Integer(i) => i != 0,
            ValueRef::Real(f) => f != 0.0,
            ValueRef::Text(t) => !t.is_empty(),
            ValueRef::Blob(b) => !b.is_empty(),
        };
        ctx.get::<Value>(if cond { 1 } else { 2 })
    })?;
    let rt_parse = runtime.clone();
    reg_det(conn, "tsql_parse", -1, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let given = match ctx.len() {
            3 => None,
            _ if matches!(ctx.get_raw(3), ValueRef::Null) => Some("NULL".to_owned()),
            _ => Some(value_ref_to_string(ctx.get_raw(3))),
        };
        let rt_arc = rt_parse.get();
        let runtime = rt_arc.read();
        let culture = Culture::named(given.as_deref().unwrap_or_else(|| Culture::of_language(&runtime.language)), runtime.server_version)
            .ok_or_else(|| tsql_udf_err(9818, 16, 1, format!(
                "The culture parameter '{}' provided in the function call is not supported.", given.as_deref().unwrap_or_default())))?;
        let text = value_ref_to_string(ctx.get_raw(0));
        let spec = ctx.get_raw(1).as_str()?;
        let ty = SqlType::deserialize_spec(spec)
            .ok_or_else(|| rusqlite::Error::UserFunctionError("Invalid PARSE type.".into()))?;
        let plain = if ty.is_datetime() {
            culture.date(&text, runtime.clock.statement_time().date(), if runtime.server_version == pockettsql_types::version::SqlServerVersion::Sql2025 { 2049 } else { 2029 }).and_then(|(value, offset)| {
                if matches!(ty, SqlType::DateTimeOffset(_)) {
                    return super::datetime::typed_date_text(&ty, value, i16::try_from(offset.unwrap_or(0)).ok()?);
                }
                super::datetime::typed_date_text(&ty, at_utc(value, offset)?, 0)
            })
        } else {
            let approximate = matches!(ty, SqlType::Float | SqlType::Real);
            culture.number(&text, approximate, matches!(ty, SqlType::Money | SqlType::SmallMoney)).and_then(|number| {
                match number.split_once('.') {
                    Some((whole, fraction)) if ty.is_integer() =>
                        fraction.bytes().all(|b| b == b'0').then(|| whole.to_owned()),
                    _ => Some(number),
                }
            })
        };
        drop(runtime);
        let value = plain.and_then(|plain| convert_value_with_style_fmt(
            spec, ValueRef::Text(plain.as_bytes()), 0, "ymd", false, "text").ok());
        match value {
            Some(value) => Ok(value),
            None if int_arg(ctx, 2)? != 0 => Ok(Value::Null),
            None => Err(tsql_udf_err(9819, 16, 1, format!(
                "Error converting string value '{text}' into data type {} using culture '{}'.",
                if matches!(ty, SqlType::Decimal { .. } | SqlType::Numeric { .. }) { "numeric" } else { ty.sql_server_name() }, given.unwrap_or_default()))),
        }
    })?;
    // The value, the format, the type of the value and an optional culture.
    // Computed columns of older files have no type.
    let rt_format = runtime.clone();
    reg_det(conn, "tsql_format", -1, move |ctx| {
        let given = match ctx.len() {
            ..=3 => None,
            _ => Some(match ctx.get_raw(3) { ValueRef::Null => "NULL".to_owned(), text => value_ref_to_string(text) }),
        };
        let culture = rt_format.with_read(|runtime| {
            Culture::named(given.as_deref().unwrap_or_else(|| Culture::of_language(&runtime.language)), runtime.server_version)
        })
        .ok_or_else(|| tsql_udf_err(9818, 16, 1, format!(
            "The culture parameter '{}' provided in the function call is not supported.", given.unwrap_or_default())))?;
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let spec = match ctx.get_raw(0) {
            _ if ctx.len() > 2 => ctx.get_raw(2).as_str()?,
            ValueRef::Integer(_) => "BIGINT",
            ValueRef::Real(_) => "FLOAT",
            _ => "DATETIME2(7)",
        };
        let shown = format_value(ctx.get_raw(0), spec, &value_ref_to_string(ctx.get_raw(1)), culture)
            .map_err(|e| tsql_udf_err(e.number, e.severity, e.state, e.message))?;
        Ok(shown.map_or(Value::Null, Value::Text))
    })?;
    let rt_conv = runtime.clone();
    reg_det(conn, "tsql_convert", -1, move |ctx| {
        if ctx.len() < 2 {
            return Err(rusqlite::Error::UserFunctionError("tsql_convert requires >= 2 args".into()));
        }
        let target = ctx.get_raw(0).as_str()?;
        let val = ctx.get_raw(1);
        let style = if ctx.len() >= 3 {
            if matches!(ctx.get_raw(2), ValueRef::Null) { return Ok(Value::Null); }
            int_arg(ctx, 2)?
        } else {
            0
        };
        let is_try = ctx.len() >= 4 && int_arg(ctx, 3).unwrap_or(0) != 0;
        if matches!(val, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let source = if ctx.len() > 4 { ctx.get_raw(4).as_str()? } else { "" };
        if source == "xml" && !(0..=3).contains(&style) && !is_try {
            return Err(tsql_udf_err(6358, 16, 1, format!("{style} is not a valid style number when converting to XML.")));
        }
        convert_from(&rt_conv, target, val, style, is_try, source)
    })?;

    let approx_runtime = runtime.clone();
    reg_volatile(conn, "tsql_approx", 4, move |ctx| {
        let Some((a, b)) = get_f64_pair(ctx.get_raw(0), ctx.get_raw(1))? else {
            return Ok(Value::Null);
        };
        let single = int_arg(ctx, 3)? != 0;
        let narrow = |x: f64| if single { f64::from(x as f32) } else { x };
        let (a, b) = (narrow(a), narrow(b));
        let result = match ctx.get_raw(2) {
            ValueRef::Text(b"+") => a + b,
            ValueRef::Text(b"-") => a - b,
            ValueRef::Text(b"*") => a * b,
            ValueRef::Text(b"/") => a / b,
            _ => return Err(rusqlite::Error::InvalidQuery),
        };
        let value = narrow(result);
        if !value.is_finite() {
            let div_zero = b == 0.0 && matches!(ctx.get_raw(2), ValueRef::Text(b"/"));
            if approx_runtime.with_write(|rt| rt.suppress_arithmetic(if div_zero { 8134 } else { 8115 })) {
                return Ok(Value::Null);
            }
            if div_zero {
                return Err(tsql_udf_err(8134, 16, 1, "Divide by zero error encountered."));
            }
            return Err(tsql_udf_err(8115, 16, 2, "Arithmetic overflow in floating point expression."));
        }
        Ok(Value::Real(value))
    })?;

    // Persisted views may still use the two-argument forms.
    for name in ["tsql_dec_add", "tsql_dec_sub", "tsql_dec_mul", "tsql_dec_div", "tsql_dec_mod"] {
        let options = runtime.clone();
        reg_det(conn, name, -1, move |ctx| {
            let shape = match ctx.len() {
                2 => None,
                4 => Some((ctx.get::<u8>(2)?, ctx.get::<u8>(3)?)),
                _ => return Err(rusqlite::Error::InvalidParameterCount(ctx.len(), 4)),
            };
            dec_bin_op(&options, ctx.get_raw(0), ctx.get_raw(1), |a, b| match (name, shape) {
                ("tsql_dec_add", Some((p, s))) => a.checked_add_to(b, p, s),
                ("tsql_dec_sub", Some((p, s))) => a.checked_add_to(b.checked_neg()?, p, s),
                ("tsql_dec_mul", Some((p, s))) => a.checked_mul_to(b, p, s),
                ("tsql_dec_div", Some((p, s))) => a.sql_quotient(b, p, s),
                ("tsql_dec_add", None) => a.checked_add(b),
                ("tsql_dec_sub", None) => a.checked_sub(b),
                ("tsql_dec_mul", None) => a.checked_mul(b),
                ("tsql_dec_div", None) => a.checked_div(b),
                ("tsql_dec_mod", None) => a.checked_rem(b),
                _ => Err(pockettsql_types::SqlError::internal("Invalid fixed-point operation.")),
            })
        })?;
    }
    let options = runtime.clone();
    reg_det(conn, "tsql_money", 5, move |ctx| {
        let op = ctx.get::<String>(2)?.chars().next().unwrap_or(' ');
        let small = int_arg(ctx, 3)? != 0;
        let wide = int_arg(ctx, 4)? != 0;
        // An integer operand takes the money type before the operation.
        for i in 0..2 {
            if !small && wide && let ValueRef::Integer(n) = ctx.get_raw(i)
                && !(-922_337_203_685_477..=922_337_203_685_477).contains(&n)
            {
                if options.with_write(|rt| rt.suppress_arithmetic(8115)) {
                    return Ok(Value::Null);
                }
                return Err(tsql_udf_err(8115, 16, 2, "Arithmetic overflow error converting expression to data type money."));
            }
            if small && let ValueRef::Integer(n) = ctx.get_raw(i) && !(-214_748..=214_748).contains(&n) {
                if options.with_write(|rt| rt.suppress_arithmetic(8115)) {
                    return Ok(Value::Null);
                }
                if wide {
                    return Err(tsql_udf_err(8115, 16, 2, "Arithmetic overflow error converting expression to data type smallmoney."));
                }
                return Err(tsql_udf_err(220, 16, 3, format!(
                    "Arithmetic overflow error for data type smallmoney, value = {n}.")));
            }
        }
        dec_bin_op(&options, ctx.get_raw(0), ctx.get_raw(1), |a, b| a.money_op(b, op, small))
    })?;
    reg_det(conn, "tsql_dec_neg", 1, |ctx| {
        let v = ctx.get_raw(0);
        if matches!(v, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let d = value_ref_to_decimal(v)?;
        let res = d.checked_neg().map_err(|e| rusqlite::Error::UserFunctionError(e.message.into()))?;
        Ok(Value::Text(res.to_string()))
    })?;
    reg_det(conn, "tsql_dec_cmp", 2, |ctx| {
        let v1 = ctx.get_raw(0);
        let v2 = ctx.get_raw(1);
        if matches!(v1, ValueRef::Null) || matches!(v2, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let d1 = value_ref_to_decimal(v1)?;
        let d2 = value_ref_to_decimal(v2)?;
        let ord = match d1.cmp(&d2) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        };
        Ok(Value::Integer(ord))
    })?;

    // Text in the code page of a `varchar` value.
    reg_volatile(conn, "tsql_fit", 2, |ctx| {
        let ValueRef::Text(text) = ctx.get_raw(0) else { return Ok(ScalarResult::Arg(0)) };
        if text.is_ascii() {
            return Ok(ScalarResult::Arg(0));
        }
        let text = std::str::from_utf8(text).map_err(|_| tsql_udf_err(245, 16, 1, "Invalid UTF-8 in text."))?;
        Ok(match pockettsql_types::CodePage::find(ctx.get(1)?).map(|page| page.fit(text)) {
            Some(std::borrow::Cow::Owned(text)) => ScalarResult::Owned(Value::Text(text)),
            _ => ScalarResult::Arg(0),
        })
    })?;

    // Variables that an UPDATE assigns keep their value from row to row.
    let running = runtime.clone();
    reg_fn(conn, "tsql_running", 2, move |ctx| {
        let slot = usize::from(ctx.get::<u16>(0)?);
        let existing = running.with_read(|rt| rt.running_values.get(slot).and_then(|v| v.clone()));
        match existing {
            Some(value) => Ok(value),
            None => ctx.get::<Value>(1),
        }
    })?;
    let running = runtime.clone();
    reg_fn(conn, "tsql_running_set", 2, move |ctx| {
        let slot = usize::from(ctx.get::<u16>(0)?);
        let value = ctx.get::<Value>(1)?;
        running.with_write(|rt| {
            if let Some(target) = rt.running_values.get_mut(slot) {
                *target = Some(value.clone());
            }
        });
        Ok(value)
    })?;

    let skipped = runtime.clone();
    reg_fn(conn, "tsql_row_free", 2, move |ctx| {
        let obj = int_arg(ctx, 0)?;
        let row = ctx.get::<Option<i64>>(1)?;
        Ok(skipped.with_read(|runtime| {
            let Some(rows) = runtime.skipped_rows.get(&obj) else { return true };
            row.is_none_or(|row| !rows.every && !rows.rows.contains(&row))
        }))
    })?;

    use ScalarResult::{Arg, Owned};
    // Arg(0) asks SQLite to return the original value. Do not build owned
    // strings or fetch the database name just to prove that a value fits.
    let rt_width = runtime.clone();
    reg_fn(conn, "tsql_check_str_len", 8, move |ctx| {
        let raw = ctx.get_raw(0);
        if matches!(raw, ValueRef::Null) {
            return Ok(Arg(0));
        }
        let s = match raw {
            ValueRef::Text(bytes) => std::borrow::Cow::Borrowed(std::str::from_utf8(bytes)
                .map_err(|_| tsql_udf_err(245, 16, 1, "Invalid UTF-8 in text assignment."))?),
            _ => std::borrow::Cow::Owned(value_ref_to_string(raw)),
        };
        let limit = ctx.get::<u16>(1)?;
        let source = ctx.get::<u8>(5)?;
        let unicode = source & 1 != 0;
        let fixed = int_arg(ctx, 6)? != 0;
        // The code page of the target, or zero for Unicode text.
        let page = ctx.get::<u16>(7)?;
        let held = pockettsql_types::CodePage::find(page).map_or(std::borrow::Cow::Borrowed(&*s), |page| page.fit(&s));
        let wide = matches!(page, 65001 | 932 | 936 | 949 | 950);
        let checked = if wide {
            SqlType::checked_byte_width(&held, limit, fixed, page)
        } else {
            SqlType::checked_text_width(&held, limit, unicode, fixed)
        };
        let assigned = match checked {
            Ok(text) => text,
            // ANSI_WARNINGS OFF cuts the text.
            Err(trunc) if !rt_width.with_read(|rt| rt.ansi_warnings) => return Ok(Owned(Value::Text(trunc.to_owned()))),
            Err(trunc) => {
                let raw_tbl = value_ref_to_string(ctx.get_raw(2));
                let col = value_ref_to_string(ctx.get_raw(3));
                let lvl = ctx.get(4)?;
                let (table, compat) = rt_width.with_read(|rt| (target_name(rt, &raw_tbl), rt.truncation_level(lvl)));
                let e = if wide && compat < 170 {
                    pockettsql_types::SqlError::new(8152, 16, 31, "String or binary data would be truncated.")
                } else {
                    pockettsql_types::SqlError::truncation(compat, &table, &col, if source & 2 == 0 { trunc } else { "" })
                };
                return Err(tsql_udf_err(e.number, e.severity, e.state, e.message));
            }
        };
        if fixed || *assigned != *s {
            return Ok(Owned(Value::Text(assigned.into_owned())));
        }
        Ok(Arg(0))
    })?;

    reg_fn(conn, "tsql_check_bin_len", 6, move |ctx| {
            let raw = ctx.get_raw(0);
            if matches!(raw, ValueRef::Null) {
                return Ok(Arg(0));
            }
            let max_len = usize::from(ctx.get::<u16>(1)?);
            let is_fixed = int_arg(ctx, 2)? != 0;
            if let ValueRef::Blob(data) = raw
                && (data.len() == max_len || (!is_fixed && data.len() < max_len))
            {
                return Ok(Arg(0));
            }
            let (mut bytes, is_int) = match raw {
                ValueRef::Blob(b) => (b.to_vec(), false),
                ValueRef::Integer(i) => {
                    if let Ok(i32_v) = i32::try_from(i) {
                        (i32_v.to_be_bytes().to_vec(), true)
                    } else {
                        (i.to_be_bytes().to_vec(), true)
                    }
                }
                ValueRef::Text(t) => (t.to_vec(), false),
                ValueRef::Real(f) => (f.to_be_bytes().to_vec(), false),
                ValueRef::Null => return Ok(Arg(0)),
            };

            if bytes.len() > max_len && !runtime.with_read(|rt| rt.ansi_warnings) {
                bytes.truncate(max_len);
            }
            if bytes.len() > max_len {
                let raw_tbl = value_ref_to_string(ctx.get_raw(3));
                let col = value_ref_to_string(ctx.get_raw(4));
                let lvl = ctx.get(5)?;
                let (table, compat) = runtime.with_read(|rt| (target_name(rt, &raw_tbl), rt.truncation_level(lvl)));
                let e = pockettsql_types::SqlError::truncation(compat, &table, &col, "");
                return Err(tsql_udf_err(e.number, e.severity, e.state, e.message));
            }
            if is_fixed && bytes.len() < max_len {
                if is_int {
                    let mut padded = vec![0u8; max_len - bytes.len()];
                    padded.extend_from_slice(&bytes);
                    bytes = padded;
                } else {
                    bytes.resize(max_len, 0);
                }
            }
            Ok(Owned(Value::Blob(bytes)))
        },
    )?;


    Ok(())
}

/// Character conversion of a value whose T-SQL type is `spec`.
/// Read a storage value by its declared type.
pub(super) fn typed_value(val: ValueRef<'_>, source: &SqlType, spec: &str) -> Result<pockettsql_types::SqlValue, pockettsql_types::SqlError> {
    use pockettsql_types::{SqlError, SqlValue};
    let invalid = || pockettsql_types::SqlError::internal(format!("Invalid {spec} storage value."));
    Ok(match (source, val) {
        (ty, _) if ty.is_datetime() => {
            let (dt, offset, _, _) = parse_datetime_val(val).ok_or_else(invalid)?;
            if matches!(ty, SqlType::DateTimeOffset(_)) {
                SqlValue::DateTimeOffset { dt, offset_minutes: offset }
            } else {
                SqlValue::DateTime2(dt)
            }
        }
        (SqlType::UniqueIdentifier, ValueRef::Blob(b)) => SqlValue::Guid(b.try_into().map_err(|_| invalid())?),
        (SqlType::Float | SqlType::Real, ValueRef::Real(f)) => SqlValue::Float(f),
        #[allow(clippy::cast_precision_loss)]
        (SqlType::Float | SqlType::Real, ValueRef::Integer(i)) => SqlValue::Float(i as f64),
        (ty, _) if ty.is_decimal() => {
            let value = value_ref_to_decimal(val).map_err(|e| SqlError::internal(e.to_string()))?;
            match ty {
                SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. } if value.scale != *scale => {
                    SqlValue::Decimal(value.rescale(*scale)?)
                }
                _ => SqlValue::Decimal(value),
            }
        }
        (_, ValueRef::Integer(i)) => SqlValue::BigInt(i),
        // SQLite gives a constant the affinity of the column that it is compared with.
        (ty, ValueRef::Text(t)) if ty.is_integer() => {
            std::str::from_utf8(t).ok().and_then(|t| t.parse().ok()).map(SqlValue::BigInt).ok_or_else(invalid)?
        }
        (SqlType::Float | SqlType::Real, ValueRef::Text(t)) => {
            std::str::from_utf8(t).ok().and_then(|t| t.parse().ok()).map(SqlValue::Float).ok_or_else(invalid)?
        }
        (SqlType::Binary(_) | SqlType::VarBinary(_), ValueRef::Blob(b)) => SqlValue::Binary(b.to_vec()),
        (ty, ValueRef::Blob(b)) if ty.is_clr() => SqlValue::Binary(b.to_vec()),
        (ty, ValueRef::Text(t)) if ty.is_clr() => pockettsql_types::clr::parse(ty, &String::from_utf8_lossy(t))?,
        _ => SqlValue::String(value_ref_to_string(val)),
    })
}

/// FORMAT of a value whose T-SQL type is `spec`.
fn format_value(val: ValueRef<'_>, spec: &str, format: &str, culture: &Culture) -> Result<Option<String>, pockettsql_types::SqlError> {
    use pockettsql_types::{SqlError, SqlValue, net_format::{self, Number}};
    let invalid = || SqlError::internal(format!("Invalid {spec} storage value."));
    let ty = SqlType::deserialize_spec(spec).ok_or_else(invalid)?;
    Ok(match typed_value(val, &ty, spec)? {
        SqlValue::DateTime2(dt) if matches!(ty, SqlType::Time(_)) => net_format::time(dt.time(), format, culture),
        SqlValue::DateTime2(dt) => net_format::date(dt, None, format, culture),
        SqlValue::DateTimeOffset { dt, offset_minutes } => net_format::date(dt, Some(offset_minutes.into()), format, culture),
        SqlValue::Decimal(value) => {
            let value = if matches!(ty, SqlType::Money | SqlType::SmallMoney) { value.rescale(4)? } else { value };
            Number::Decimal(&value.to_string()).format(format, culture)
        }
        #[allow(clippy::cast_possible_truncation)]
        SqlValue::Float(f) if ty == SqlType::Real => Number::Single(f as f32).format(format, culture),
        SqlValue::Float(f) => Number::Double(f).format(format, culture),
        value => {
            let bytes = match ty {
                SqlType::TinyInt => 1,
                SqlType::SmallInt => 2,
                SqlType::Int => 4,
                _ => 8,
            };
            Number::Integer(value.as_i64()?.ok_or_else(invalid)?, bytes).format(format, culture)
        }
    })
}

/// The conversion of a value that is not NULL.
pub(super) fn convert_from(
    runtime: &RuntimeSlot, target: &str, val: ValueRef<'_>, style: i64, is_try: bool, source: &str,
) -> rusqlite::Result<Value> {
    // `=TYPE` carries an explicit style, `~TYPE` none and `^TYPE` asks for
    // the FOR XML and FOR JSON form.
    if let Some(spec) = source.strip_prefix(['=', '~', '^']) {
        let text_target = matches!(target.split('(').next(),
            Some("NVARCHAR" | "VARCHAR" | "NCHAR" | "CHAR" | "TEXT" | "NTEXT"));
        if let Some(value) = plain_date(runtime, target, val, source) {
            return Ok(value);
        }
        if !text_target {
            let (dateformat, round_abort) = runtime.with_read(|guard| (guard.dateformat.clone(), guard.numeric_roundabort));
            return match typed_convert(target, val, spec, style, &dateformat, round_abort) {
                Ok(value) => Ok(value),
                Err(e) if is_try && e.number != 529 => Ok(Value::Null),
                Err(e) if matches!(e.number, 220 | 232 | 237 | 242 | 244 | 248 | 294 | 8115)
                    && runtime.with_write(|rt| rt.suppress_arithmetic(8115)) => Ok(if target == "REAL" && spec == "FLOAT" { Value::Real(0.0) } else { Value::Null }),
                Err(e) => Err(tsql_udf_err(e.number, e.severity, e.state, e.message)),
            };
        }
        let style = match source.as_bytes()[0] {
            b'=' => Some(style),
            b'~' => Some(pockettsql_types::text::NO_STYLE),
            _ => None,
        };
        return match typed_text(target, val, spec, style) {
            Ok(text) => Ok(Value::Text(text)),
            Err(e) if is_try && !pockettsql_types::clr::is_truncation(&e) => Ok(Value::Null),
            Err(e) if matches!(e.number, 232 | 8115) && runtime.with_write(|rt| rt.suppress_arithmetic(8115)) => Ok(Value::Null),
            Err(e) => Err(tsql_udf_err(e.number, e.severity, e.state, e.message)),
        };
    }
    if source == "date" && style == 0 && let Some(midnight) = date_midnight(target, val) {
        return Ok(midnight);
    }
    // Without a source type the value has its stored form.
    let num_ra = runtime.with_read(|rt| rt.numeric_roundabort);
    match convert_value_with_style_fmt(target, val, style, "ymd", num_ra, source) {
        Ok(v) => Ok(v),
        Err(_) if is_try => Ok(Value::Null),
        Err(e) if pockettsql_types::SqlError::from_storage_function(&e)
            .is_some_and(|fault| matches!(fault.number, 220 | 248 | 8115)
                && runtime.with_write(|rt| rt.suppress_arithmetic(fault.number))) => Ok(Value::Null),
        Err(e) => Err(rusqlite::Error::UserFunctionError(e.into())),
    }
}

/// Conversion whose error or rounding depends on the declared source type.
pub(super) fn typed_convert(
    target: &str, val: ValueRef<'_>, spec: &str, style: i64, dateformat: &str, round_abort: bool,
) -> Result<Value, pockettsql_types::SqlError> {
    use pockettsql_types::{SqlError, SqlValue, convert};
    let invalid = || SqlError::internal(format!("Invalid {spec} storage value."));
    let to = SqlType::deserialize_spec(target).ok_or_else(invalid)?;
    let source = SqlType::deserialize_spec(spec).ok_or_else(invalid)?;
    if style != 0 && matches!(source, SqlType::DateTimeOffset(_)) && to.is_datetime() && !matches!(to, SqlType::DateTimeOffset(_)) {
        // Style 1 gives the time in UTC, and every other style is an error.
        if style != 1 {
            return Err(SqlError::new(9809, 16, 1, format!(
                "The style {style} is not supported for conversions from datetimeoffset to {}.", to.sql_server_name())));
        }
        let SqlValue::DateTimeOffset { dt, offset_minutes } = typed_value(val, &source, spec)? else { return Err(invalid()) };
        let utc = dt - chrono::Duration::minutes(offset_minutes.into());
        let text = format!("{}.{:07}", utc.format("%Y-%m-%d %H:%M:%S"), chrono::Timelike::nanosecond(&utc) / 100);
        return typed_convert(target, ValueRef::Text(text.as_bytes()), "DATETIME2(7)", 0, dateformat, round_abort);
    }
    if source == SqlType::SqlVariant {
        let (base, value) = SqlValue::decode_variant_json(&value_ref_to_string(val)).ok_or_else(invalid)?;
        if matches!(value, SqlValue::Null) {
            return Ok(Value::Null);
        }
        if !matches!(to, SqlType::Binary(_) | SqlType::VarBinary(_)) {
            // TRY_CAST does not hide this error.
            base.validate_explicit_conversion(&to).map_err(|mut e| { e.state = 3; e })?;
            let stored = super::system::variant_storage(&base, value);
            let typed = convert::applies(&base, &to) || to.is_datetime() && (base.is_datetime() || base.is_string());
            return if typed {
                typed_convert(target, ValueRef::from(&stored), &base.serialize_spec(), style, dateformat, round_abort)
            } else {
                let hint = if matches!(base, SqlType::Binary(_) | SqlType::VarBinary(_)) { "binary" } else { "" };
                convert_value_with_style_fmt(target, ValueRef::from(&stored), style, "ymd", round_abort, hint)
                    .map_err(|e| SqlError::from_storage_function(&e).unwrap_or_else(|| SqlError::internal(e)))
            };
        }
        if convert::applies(&base, &to)
            && let SqlValue::Binary(bytes) = convert::convert(&value, &base, &to, round_abort)?
        {
            return Ok(Value::Blob(bytes));
        }
        let (stored, hint) = match value {
            SqlValue::Binary(bytes) => (Value::Blob(bytes), ""),
            value => (Value::Text(value.to_display_string()),
                if matches!(base, SqlType::NChar(_) | SqlType::NVarChar(_)) { "unicode" } else { "ansi" }),
        };
        return convert_value_with_style_fmt(target, ValueRef::from(&stored), style, dateformat, round_abort, hint)
            .map_err(|e| SqlError::from_storage_function(&e).unwrap_or_else(|| SqlError::internal(e)));
    }
    if convert::applies(&source, &to) {
        let value = convert::convert(&typed_value(val, &source, spec)?, &source, &to, round_abort)?;
        // Store these types in the same way as a conversion from text.
        let digits = |dt: &chrono::NaiveDateTime, format: &str|
            format!("{}.{:07}", dt.format(format), chrono::Timelike::nanosecond(dt) / 100);
        let text = match &value {
            SqlValue::DateTime2(dt) if matches!(to, SqlType::Time(_)) => Some(digits(dt, "%H:%M:%S")),
            SqlValue::DateTime2(dt) if matches!(to, SqlType::Date | SqlType::DateTime2(_)) =>
                Some(digits(dt, "%Y-%m-%d %H:%M:%S")),
            SqlValue::DateTimeOffset { dt, offset_minutes } => {
                let sign = if *offset_minutes < 0 { '-' } else { '+' };
                let offset = offset_minutes.unsigned_abs();
                Some(format!("{} {sign}{:02}:{:02}", digits(dt, "%Y-%m-%d %H:%M:%S"), offset / 60, offset % 60))
            }
            _ => None,
        };
        if let Some(text) = text {
            return convert_value_with_style_fmt(target, ValueRef::Text(text.as_bytes()), 0, "ymd", round_abort, "")
                .map_err(|e| SqlError::from_storage_function(&e).unwrap_or_else(|| SqlError::internal(e)));
        }
        return Ok(match value {
            SqlValue::Null => Value::Null,
            SqlValue::Binary(bytes) => Value::Blob(bytes),
            SqlValue::Guid(bytes) => Value::Blob(bytes.to_vec()),
            SqlValue::Float(f) => Value::Real(f),
            SqlValue::Real(f) => Value::Real(f64::from(f)),
            SqlValue::Decimal(d) => Value::Text(d.to_string()),
            SqlValue::DateTime2(dt) => Value::Text(pockettsql_types::temporal::milliseconds_text(dt)),
            other => Value::Integer(other.as_i64()?.ok_or_else(invalid)?),
        });
    }
    let legacy = matches!(to, SqlType::DateTime | SqlType::SmallDateTime);
    let unreadable = || if to == SqlType::SmallDateTime {
        SqlError::new(295, 16, 3, "Conversion failed when converting character string to smalldatetime data type.")
    } else {
        SqlError::new(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
    };
    // Only text depends on the order of the session.
    let (mut style, mut order) = (style, if source.is_string() { dateformat } else { "ymd" });
    let out_of_range = || SqlError::new(242, 16, 3, format!(
        "The conversion of a {} data type to a {} data type resulted in an out-of-range value.",
        convert::source_name(&source), to.sql_server_name()));
    let mut read = None;
    if source.is_string() && to.is_datetime() && matches!(val, ValueRef::Text(_)) {
        let only_time = matches!(to, SqlType::Time(_));
        let other_style = || SqlError::new(9807, 16, 0, format!(
            "The input character string does not follow style {style}, either change the input character string or use a different style."));
        let has_offset = |text: &str| text.rsplit_once(['+', '-']).is_some_and(|(_, zone)| zone.contains(':'));
        let (text, parts) = date_input::canonical(&value_ref_to_string(val), legacy, only_time, style, dateformat)
            .map_err(|refused| match refused {
                // These styles name what they expect when the text has an offset.
                date_input::Refused::Unreadable if matches!(style, 9 | 100 | 109 | 130)
                    && matches!(to, SqlType::DateTimeOffset(_)) && has_offset(&value_ref_to_string(val)) => other_style(),
                date_input::Refused::Unreadable => unreadable(),
                date_input::Refused::OutOfRange => out_of_range(),
                date_input::Refused::UnknownStyle => SqlError::new(9809, 16, 1, format!(
                    "The style {style} is not supported for conversions from {} to {}.",
                    convert::source_name(&source), to.sql_server_name())),
                date_input::Refused::OtherStyle => other_style(),
            })?;
        read = Some(text);
        order = parts;
        style = 0;
    }
    let val = read.as_ref().map_or(val, |text| ValueRef::Text(text.as_bytes()));
    let instant = if source == SqlType::DateTime && !matches!(to, SqlType::DateTime | SqlType::SmallDateTime | SqlType::Date) {
        let (dt, ..) = parse_datetime_val(val).ok_or_else(invalid)?;
        Some(pockettsql_types::temporal::format_timestamp(convert::datetime_instant(dt)))
    } else {
        None
    };
    let mut input = instant.as_ref().map_or(val, |s| ValueRef::Text(s.as_bytes()));
    // The last instant of datetime2 does not round into the next year.
    if to == SqlType::DateTime && matches!(source, SqlType::DateTime2(_))
        && value_ref_to_string(val).strip_prefix("9999-12-31 23:59:59.").is_some_and(|rest| rest.starts_with("999") || rest.starts_with("9985"))
    {
        input = ValueRef::Text(b"9999-12-31 23:59:59.997");
    }
    convert_value_with_style_fmt(target, input, style, order, round_abort, "").map_err(|text| {
        let Some(mut e) = SqlError::from_storage_function(&text) else { return SqlError::internal(text) };
        if legacy && e.number == 241 && source.is_string() {
            e = if convert::looks_like_date(&value_ref_to_string(val)) {
                out_of_range()
            } else {
                unreadable()
            };
        }
        if e.number == 242 {
            e.message = e.message.replacen("a varchar data type", &format!("a {} data type", convert::source_name(&source)), 1);
        }
        e
    })
}

fn typed_text(target: &str, val: ValueRef<'_>, spec: &str, style: Option<i64>) -> Result<String, pockettsql_types::SqlError> {
    use pockettsql_types::{SqlError, SqlValue};
    let invalid = || SqlError::internal(format!("Invalid {spec} storage value."));
    let target = SqlType::deserialize_spec(target).ok_or_else(invalid)?;
    let source = SqlType::deserialize_spec(spec).ok_or_else(invalid)?;
    let style_or_none = style.unwrap_or(pockettsql_types::text::NO_STYLE);
    if source == SqlType::SqlVariant {
        let packed = value_ref_to_string(val);
        let (base, value) = SqlValue::decode_variant_json(&packed).ok_or_else(invalid)?;
        if let SqlValue::Binary(bytes) = &value {
            let style = style.filter(|style| *style != pockettsql_types::text::NO_STYLE).unwrap_or(0);
            return match convert_value_with_style_fmt(&target.serialize_spec(), ValueRef::Blob(bytes), style, "ymd", false, "binary") {
                Ok(Value::Text(text)) => Ok(text),
                Ok(_) => Err(SqlError::internal("Invalid conversion of a binary variant.")),
                Err(e) => Err(SqlError::from_storage_function(&e).unwrap_or_else(|| SqlError::internal(e))),
            };
        }
        if base.renders_as_text() {
            return pockettsql_types::text::convert(&value, &base, style_or_none, &target);
        }
        let text = SqlValue::String(value.to_display_string());
        return pockettsql_types::text::convert(&text, &SqlType::VarChar(None), style_or_none, &target);
    }
    let value = typed_value(val, &source, spec)?;
    match style {
        Some(style) => pockettsql_types::text::convert(&value, &source, style, &target),
        None => pockettsql_types::text::serialized(&value, &source),
    }
}

pub(super) fn convert_value_with_style_fmt(
    target: &str,
    val: ValueRef<'_>,
    style: i64,
    dateformat: &str,
    numeric_roundabort: bool,
    source: &str,
) -> Result<Value, String> {
    let upper = target.trim().to_ascii_uppercase();
    let base = upper.split('(').next().unwrap_or(&upper).trim();
    if source == "binary" && let ValueRef::Blob(bytes) = val {
        let width = upper.split_once('(').and_then(|(_, n)| n.trim_end_matches(')').parse::<usize>().ok());
        let unicode = matches!(base, "NVARCHAR" | "NCHAR");
        let mut text = match style {
            0 if unicode => {
                let units = bytes.chunks(2).take(width.unwrap_or(usize::MAX))
                    .map(|pair| u16::from_le_bytes([pair[0], pair.get(1).copied().unwrap_or(0)]));
                char::decode_utf16(units).collect::<Result<String, _>>()
                    .map_err(|_| "TSQL_ERR_40510_16_1:Cannot represent an isolated UTF-16 surrogate.".to_owned())?
            }
            0 => bytes.iter().take(width.unwrap_or(usize::MAX)).copied()
                .map(database_character).collect(),
            1 | 2 => {
                let pairs = width.unwrap_or(usize::MAX) / 2;
                let prefix = style == 1 && pairs != 0;
                let keep = bytes.len().min(pairs - usize::from(prefix));
                let hex = hex_bytes(&bytes[..keep]);
                if prefix { format!("0x{hex}") } else { hex }
            }
            _ => return Err(format!("TSQL_ERR_9809_16_1:The style {style} is not supported for conversions from varbinary to {}.", base.to_ascii_lowercase())),
        };
        if matches!(base, "CHAR" | "NCHAR") && let Some(n) = width {
            let used = if unicode { text.encode_utf16().count() } else { text.chars().count() };
            text.extend(std::iter::repeat_n(' ', n.saturating_sub(used)));
        }
        return Ok(Value::Text(text));
    }
    if matches!(base, "NVARCHAR" | "VARCHAR" | "NCHAR" | "CHAR") && style != 0 {
        if let ValueRef::Blob(bytes) = val {
            let hex: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
            let formatted = if style == 1 {
                format!("0x{hex}")
            } else {
                hex
            };
            let max_chars = upper
                .split('(')
                .nth(1)
                .and_then(|rest| rest.trim_end_matches(')').trim().parse::<usize>().ok());
            if let Some(n) = max_chars {
                return Ok(Value::Text(formatted.chars().take(n).collect()));
            }
            return Ok(Value::Text(formatted));
        }
        let s = value_ref_to_string(val);
        let st = s.trim();
        if (style == 1 || style == 2)
            && !st.contains(':')
            && !st.contains('-')
            && let Ok(d) = SqlDecimal::parse(st)
            && let Ok(rescaled) = d.rescale(2)
        {
            let plain = rescaled.to_string();
            let formatted = if style == 1 {
                add_thousands_commas(&plain)
            } else {
                plain
            };
            let max_chars = upper
                .split('(')
                .nth(1)
                .and_then(|rest| rest.trim_end_matches(')').trim().parse::<usize>().ok());
            if let Some(n) = max_chars {
                return Ok(Value::Text(formatted.chars().take(n).collect()));
            }
            return Ok(Value::Text(formatted));
        }
        let has_offset = st.ends_with('Z')
            || st.ends_with('z')
            || crate::tz::split_trailing_tz_offset(st).is_some();
        if let Some((dt, off)) = crate::tz::parse_datetimeoffset_any(&s) {
            let formatted = match style {
                0 | 100 => dt.format("%b %e %Y %l:%M%p").to_string(),
                1 => dt.date().format("%m/%d/%y").to_string(),
                2 => dt.date().format("%y.%m.%d").to_string(),
                3 => dt.date().format("%d/%m/%y").to_string(),
                4 => dt.date().format("%d.%m.%y").to_string(),
                5 => dt.date().format("%d-%m-%y").to_string(),
                6 => dt.date().format("%d %b %y").to_string(),
                7 => dt.date().format("%b %d, %y").to_string(),
                9 | 109 => dt.format("%b %e %Y %l:%M:%S:%3f%p").to_string(),
                10 => dt.date().format("%m-%d-%y").to_string(),
                11 => dt.date().format("%y/%m/%d").to_string(),
                12 => dt.date().format("%y%m%d").to_string(),
                13 | 113 => dt.format("%d %b %Y %H:%M:%S:%3f").to_string(),
                22 => dt.format("%m/%d/%y %l:%M:%S %p").to_string(),
                23 => dt.date().format("%Y-%m-%d").to_string(),
                25 => dt.format("%Y-%m-%d %H:%M:%S.%3f").to_string(),
                101 => dt.date().format("%m/%d/%Y").to_string(),
                102 => dt.date().format("%Y.%m.%d").to_string(),
                103 => dt.date().format("%d/%m/%Y").to_string(),
                104 => dt.date().format("%d.%m.%Y").to_string(),
                105 => dt.date().format("%d-%m-%Y").to_string(),
                106 => dt.date().format("%d %b %Y").to_string(),
                107 => dt.date().format("%b %d, %Y").to_string(),
                110 => dt.date().format("%m-%d-%Y").to_string(),
                111 => dt.date().format("%Y/%m/%d").to_string(),
                112 => dt.date().format("%Y%m%d").to_string(),
                20 | 120 => {
                    let base_dt = dt.format("%Y-%m-%d %H:%M:%S").to_string();
                    if has_offset {
                        let sign = if off >= 0 { '+' } else { '-' };
                        let a = off.abs();
                        format!("{base_dt} {sign}{:02}:{:02}", a / 60, a % 60)
                    } else {
                        base_dt
                    }
                }
                21 | 121 => {
                    let base_dt = dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string();
                    if has_offset {
                        let sign = if off >= 0 { '+' } else { '-' };
                        let a = off.abs();
                        format!("{base_dt} {sign}{:02}:{:02}", a / 60, a % 60)
                    } else {
                        base_dt
                    }
                }
                8 | 24 | 108 => dt.time().format("%H:%M:%S").to_string(),
                14 | 114 => dt.time().format("%H:%M:%S:%3f").to_string(),
                126 | 127 => {
                    let utc_dt = if has_offset {
                        dt - chrono::Duration::minutes(off as i64)
                    } else {
                        dt
                    };
                    let utc_frac = utc_dt.and_utc().timestamp_subsec_nanos() != 0;
                    let base_iso = if utc_frac {
                        utc_dt.format("%Y-%m-%dT%H:%M:%S%.3f").to_string()
                    } else {
                        utc_dt.format("%Y-%m-%dT%H:%M:%S").to_string()
                    };
                    if style == 127 && has_offset {
                        format!("{base_iso}Z")
                    } else {
                        base_iso
                    }
                }
                _ => dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
            };
            let max_chars = upper
                .split('(')
                .nth(1)
                .and_then(|rest| rest.trim_end_matches(')').trim().parse::<usize>().ok());
            if let Some(n) = max_chars {
                let truncated: String = formatted.chars().take(n).collect();
                return Ok(Value::Text(truncated));
            }
            return Ok(Value::Text(formatted));
        }
    }
    match base {
        "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" => {
            let base_lower = match base {
                "INTEGER" => "int",
                "INT" => "int",
                "BIGINT" => "bigint",
                "SMALLINT" => "smallint",
                _ => "tinyint",
            };
            let check_int_range = |i: i64| -> Result<Value, String> {
                let in_range = match base_lower {
                    "tinyint" => (0..=255).contains(&i),
                    "smallint" => i16::try_from(i).is_ok(),
                    "int" => i32::try_from(i).is_ok(),
                    _ => true,
                };
                if in_range {
                    Ok(Value::Integer(i))
                } else if base_lower == "int" || source == "bigint" {
                    Err(format!("TSQL_ERR_8115_16_2:Arithmetic overflow error converting expression to data type {base_lower}."))
                } else {
                    let st = if base_lower == "tinyint" { 2 } else { 1 };
                    Err(format!(
                        "TSQL_ERR_220_16_{st}:Arithmetic overflow error for data type {base_lower}, value = {i}."
                    ))
                }
            };
            match val {
                ValueRef::Integer(i) => check_int_range(i),
                ValueRef::Real(f) if !(-9223372036854775808.0..9223372036854775808.0).contains(&f) => {
                    Err(format!("TSQL_ERR_8115_16_2:Arithmetic overflow error converting expression to data type {base_lower}."))
                }
                ValueRef::Real(f) => check_int_range(f as i64),
                ValueRef::Blob(b) => {
                    let mut padded = [0u8; 8];
                    let take = b.len().min(8);
                    padded[8 - take..].copy_from_slice(&b[b.len() - take..]);
                    // Binary conversion interprets the low target-width bits,
                    // unlike a range-checked numeric cast. Short inputs zero-extend.
                    let bits = i64::from_be_bytes(padded);
                    Ok(Value::Integer(match base_lower {
                        "tinyint" => i64::from(bits as u8),
                        "smallint" => i64::from(bits as i16),
                        "int" => i64::from(bits as i32),
                        _ => bits,
                    }))
                }
                ValueRef::Text(t) => {
                    let raw = std::str::from_utf8(t).map_err(|_|
                        "TSQL_ERR_245_16_1:Invalid character input.".to_owned())?;
                    if matches!(source, "text" | "varchar") {
                        use pockettsql_types::SqlType;
                        let ty = match base {
                            "BIGINT" => SqlType::BigInt,
                            "SMALLINT" => SqlType::SmallInt,
                            "TINYINT" => SqlType::TinyInt,
                            _ => SqlType::Int,
                        };
                        return ty.parse_integer_text_from(raw, source == "text").map(Value::Integer)
                            .map_err(|e| format!("TSQL_ERR_{}_{}_{}:{}", e.number, e.severity, e.state, e.message));
                    }
                    let s = raw.trim();
                    if s.is_empty() {
                        check_int_range(0)
                    } else if let Ok(i) = s.parse::<i64>() {
                        check_int_range(i)
                    } else if let Ok(d) = SqlDecimal::parse(s) {
                        let whole = if source == "decimal" {
                            d.unscaled / 10_i128.pow(u32::from(d.scale))
                        } else {
                            d.rescale(0).map_err(|e| format!("TSQL_ERR_245_16_1:{}", e.message))?.unscaled
                        };
                        let i = i64::try_from(whole).map_err(|_| format!(
                            "TSQL_ERR_8115_16_2:Arithmetic overflow error converting expression to data type {base_lower}."
                        ))?;
                        check_int_range(i)
                    } else {
                        Err(format!(
                            "TSQL_ERR_245_16_1:Conversion failed when converting the nvarchar value '{s}' to data type {base_lower}."
                        ))
                    }
                }
                _ => Err(format!(
                    "TSQL_ERR_245_16_1:Conversion failed when converting value to data type {base_lower}."
                )),
            }
        }
        "BIT" => match val {
            ValueRef::Real(f) => Ok(Value::Integer(i64::from(f != 0.0))),
            ValueRef::Integer(i) => Ok(Value::Integer(if i != 0 { 1 } else { 0 })),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).map_err(|_|
                    "TSQL_ERR_245_16_1:Conversion failed when converting value to data type bit.".to_string())?;
                let nonzero = if source == "decimal" {
                    SqlDecimal::parse(s).ok().map(|d| d.unscaled != 0)
                } else {
                    pockettsql_types::value::text_to_bit(s)
                };
                nonzero.map(|v| Value::Integer(i64::from(v))).ok_or_else(|| format!(
                    "TSQL_ERR_245_16_1:Conversion failed when converting the nvarchar value '{s}' to data type bit."
                ))
            }
            _ => Err("TSQL_ERR_245_16_1:Conversion failed when converting value to data type bit.".into()),
        },
        "DECIMAL" | "NUMERIC" | "MONEY" | "SMALLMONEY" => {
            let is_sm = base == "SMALLMONEY";
            let is_money_kind = base == "MONEY" || is_sm;
            let base_lower = if is_sm {
                "smallmoney"
            } else if base == "MONEY" {
                "money"
            } else {
                "numeric"
            };
            let d = if is_money_kind && matches!(val, ValueRef::Text(_)) {
                let s = value_ref_to_string(val);
                SqlDecimal::parse_money(&s, is_sm).map_err(|e| {
                    if e.number == 8115 {
                        format!("TSQL_ERR_8115_16_8:{}", e.message)
                    } else if e.number == 293 {
                        format!("TSQL_ERR_293_16_0:{}", e.message)
                    } else {
                        format!("TSQL_ERR_8114_16_5:Error converting data type nvarchar to {base_lower}.")
                    }
                })?
            } else {
                value_ref_to_decimal(val).map_err(|_| {
                    format!("TSQL_ERR_8114_16_5:Error converting data type nvarchar to {base_lower}.")
                })?
            };
            let target_prec = if base == "MONEY" {
                Some(19u8)
            } else if base == "SMALLMONEY" {
                Some(10u8)
            } else {
                upper
                    .split('(')
                    .nth(1)
                    .and_then(|rest| rest.trim_end_matches(')').split(',').next())
                    .and_then(|s| s.trim().parse::<u8>().ok())
            };
            let target_scale = if is_money_kind {
                Some(4u8)
            } else {
                upper
                    .split('(')
                    .nth(1)
                    .and_then(|rest| rest.trim_end_matches(')').split(',').nth(1))
                    .and_then(|s| s.trim().parse::<u8>().ok())
            };
            // Use the same rounding and range check as expression metadata,
            // assignments and native typed values. Omitted scales default to 0.
            let target = match base {
                "MONEY" => SqlType::Money,
                "SMALLMONEY" => SqlType::SmallMoney,
                _ => SqlType::Decimal {
                    precision: target_prec.unwrap_or(18),
                    scale: target_scale.unwrap_or(0),
                },
            };
            let out = target.checked_decimal(d).map_err(|_| format!(
                "TSQL_ERR_8115_16_8:Arithmetic overflow error converting expression to data type {base_lower}."
            ))?;
            if numeric_roundabort
                && out.scale < d.scale
                && out.rescale(d.scale).map(|r| r.unscaled != d.unscaled).unwrap_or(true)
            {
                return Err(format!(
                    "TSQL_ERR_8115_16_8:Arithmetic overflow error converting expression to data type {base_lower}."
                ));
            }
            Ok(Value::Text(out.to_string()))
        }
        "FLOAT" | "REAL" => {
            let base_lower = if base == "REAL" { "real" } else { "float" };
            use pockettsql_types::{SqlType, SqlValue};
            let target = if base == "REAL" { SqlType::Real } else { SqlType::Float };
            let input = match val {
                ValueRef::Integer(i) => SqlValue::BigInt(i),
                ValueRef::Real(f) => SqlValue::Float(f),
                ValueRef::Text(t) => SqlValue::String(std::str::from_utf8(t)
                    .map_err(|_| format!("TSQL_ERR_8114_16_5:Error converting data type nvarchar to {base_lower}."))?.to_owned()),
                ValueRef::Null => return Ok(Value::Null),
                ValueRef::Blob(_) => return Err(format!("TSQL_ERR_8114_16_5:Error converting data type to {base_lower}.")),
            };
            match input.coerce_numeric(&target) {
                Ok(SqlValue::Float(f)) => Ok(Value::Real(f)),
                Ok(SqlValue::Real(f)) => Ok(Value::Real(f64::from(f))),
                Err(e) if e.number == 245 => Err(format!(
                    "TSQL_ERR_8114_16_5:Error converting data type nvarchar to {base_lower}."
                )),
                Err(e) => Err(format!("TSQL_ERR_{}_{}_{}:{}", e.number, e.severity, e.state, e.message)),
                _ => Err("Unexpected approximate numeric representation".into()),
            }
        }
        "NVARCHAR" | "VARCHAR" | "NCHAR" | "CHAR" | "TEXT" | "NTEXT" => {
            let mut s = if let ValueRef::Blob(b) = val {
                let is_non_printable_guid = b.len() == 16
                    && !b
                        .iter()
                        .all(|c| (0x20..=0x7E).contains(c) || matches!(c, b'\t' | b'\n' | b'\r'));
                if is_non_printable_guid {
                    let arr: [u8; 16] = b.try_into().unwrap();
                    format_guid_upper(&arr)
                } else {
                    String::from_utf8_lossy(b).into_owned()
                }
            } else {
                value_ref_to_string(val)
            };
            if let Some(n) = upper
                .split('(')
                .nth(1)
                .and_then(|rest| rest.trim_end_matches(')').trim().parse::<usize>().ok())
            {
                // The types with N count UTF-16 units.
                let units = |c: char| if base.starts_with('N') { c.len_utf16() } else { 1 };
                let cur_len = s.chars().map(units).sum::<usize>();
                if cur_len > n {
                    if source == "xml" {
                        return Err("TSQL_ERR_6354_16_10:Target string size is too small to represent the XML instance".into());
                    }
                    let mut left = n;
                    let end = s.char_indices().find(|&(_, c)| match left.checked_sub(units(c)) {
                        Some(rest) => { left = rest; false }
                        None => true,
                    }).map_or(s.len(), |(at, _)| at);
                    s.truncate(end);
                } else if matches!(base, "CHAR" | "NCHAR") && n <= 8000 {
                    s.extend(std::iter::repeat_n(' ', n - cur_len));
                }
            }
            Ok(Value::Text(s))
        }
        "XML" => {
            use pockettsql_types::xml_text::{Source, canonical};
            let form = match source {
                "unicode" => Source::Unicode,
                "ansi" => Source::Ansi,
                _ => Source::Unknown,
            };
            let text = match val {
                ValueRef::Blob([0..=0x08, ..]) =>
                    return Err("TSQL_ERR_9403_16_1:XML parsing: line 0, character 0, unrecognized input signature".into()),
                ValueRef::Blob([0xff, 0xfe, rest @ ..]) => String::from_utf16_lossy(
                    &rest.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect::<Vec<_>>()),
                ValueRef::Blob(bytes) => String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).into_owned(),
                other => value_ref_to_string(other),
            };
            canonical(&text, form, style).map(Value::Text)
                .map_err(|e| format!("TSQL_ERR_{}_{}_{}:{}", e.number, e.severity, e.state, e.message))
        }
        "UNIQUEIDENTIFIER" => match val {
            ValueRef::Blob(b) if b.len() == 16 => Ok(Value::Blob(b.to_vec())),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("");
                let bytes = parse_guid_str(s).map_err(|_| {
                    "TSQL_ERR_8169_16_2:Conversion failed when converting from a character string to uniqueidentifier."
                        .to_string()
                })?;
                Ok(Value::Blob(bytes.to_vec()))
            }
            _ => Err(
                "TSQL_ERR_8169_16_2:Conversion failed when converting from a character string to uniqueidentifier."
                    .into(),
            ),
        },
        "DATE" => {
            if let ValueRef::Text(t) = val
                && std::str::from_utf8(t).unwrap_or("").trim().is_empty()
            {
                return Ok(Value::Text("1900-01-01".into()));
            }
            let (dt, _, _, _) = parse_datetime_val_with_style_fmt(val, style, dateformat).ok_or_else(|| {
                "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string."
                    .to_string()
            })?;
            if !(1..=9999).contains(&dt.date().year()) {
                return Err(
                    "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string."
                        .to_string(),
                );
            }
            Ok(Value::Text(pockettsql_types::temporal::date_text(dt.date())))
        }
        "TIME" => {
            let explicit_scale = upper.contains('(').then(|| {
                upper
                    .split('(')
                    .nth(1)
                    .and_then(|rest| rest.trim_end_matches(')').trim().parse::<u32>().ok())
                    .unwrap_or(7)
            });
            if let ValueRef::Text(t) = val
                && std::str::from_utf8(t).unwrap_or("").trim().is_empty()
            {
                let sc = explicit_scale.unwrap_or(3).min(7);
                if sc == 0 {
                    return Ok(Value::Text("00:00:00".into()));
                }
                let zeros: String = "0".repeat(sc as usize);
                return Ok(Value::Text(format!("00:00:00.{zeros}")));
            }
            let (dt, _, _, _) = parse_datetime_val_with_style_fmt(val, style, dateformat).ok_or_else(|| {
                "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string."
                    .to_string()
            })?;
            // Digits after the seventh do not carry a time into the next day.
            let last = dt.date().and_hms_nano_opt(23, 59, 59, 999_999_900).unwrap_or(dt);
            let dt = if explicit_scale.is_none_or(|s| s == 7) { dt.min(last) } else { dt };
            match explicit_scale {
                Some(s) => {
                    let (rdt, frac) = crate::tz::format_subsec_fraction(dt, s);
                    Ok(Value::Text(format!("{}{}", rdt.format("%H:%M:%S"), frac)))
                }
                None => {
                    if dt.time().nanosecond() % 1_000_000 == 0 {
                        Ok(Value::Text(dt.format("%H:%M:%S%.3f").to_string()))
                    } else {
                        let (rdt, frac) = crate::tz::format_subsec_fraction(dt, 7);
                        Ok(Value::Text(format!("{}{}", rdt.format("%H:%M:%S"), frac)))
                    }
                }
            }
        }
        "SMALLDATETIME" => {
            let dt = if let ValueRef::Text(t) = val
                && std::str::from_utf8(t).unwrap_or("").trim().is_empty()
            {
                NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            } else {
                parse_datetime_val_with_style_fmt(val, style, dateformat)
                    .ok_or_else(|| {
                        "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string."
                            .to_string()
                    })?
                    .0
            };
            let rounded = round_smalldatetime(dt).map_err(str::to_string)?;
            Ok(Value::Text(pockettsql_types::temporal::format_timestamp(rounded)))
        }
        "DATETIME" => {
            let dt = if let ValueRef::Text(t) = val
                && std::str::from_utf8(t).unwrap_or("").trim().is_empty()
            {
                NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            } else {
                parse_datetime_val_with_style_fmt(val, style, dateformat)
                    .ok_or_else(|| {
                        "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string."
                            .to_string()
                    })?
                    .0
            };
            let rounded = round_sql_datetime(dt).map_err(str::to_string)?;
            Ok(Value::Text(pockettsql_types::temporal::milliseconds_text(rounded)))
        }
        "DATETIME2" => {
            let explicit_scale = upper.contains('(').then(|| {
                upper
                    .split('(')
                    .nth(1)
                    .and_then(|rest| rest.trim_end_matches(')').trim().parse::<u32>().ok())
                    .unwrap_or(7)
            });
            let dt = if let ValueRef::Text(t) = val
                && std::str::from_utf8(t).unwrap_or("").trim().is_empty()
            {
                NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            } else {
                parse_datetime_val_with_style_fmt(val, style, dateformat)
                    .ok_or_else(|| {
                        "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string."
                            .to_string()
                    })?
                    .0
            };
            if !(1..=9999).contains(&dt.date().year()) {
                return Err(
                    "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string."
                        .to_string(),
                );
            }
            Ok(Value::Text(pockettsql_types::temporal::format_timestamp(
                crate::tz::round_dt_to_scale(dt, explicit_scale.unwrap_or(7)),
            )))
        }
        "DATETIMEOFFSET" => {
            let explicit_scale = upper.contains('(').then(|| {
                upper
                    .split('(')
                    .nth(1)
                    .and_then(|rest| rest.trim_end_matches(')').trim().parse::<u32>().ok())
                    .unwrap_or(7)
            });
            if let ValueRef::Text(t) = val
                && std::str::from_utf8(t).unwrap_or("").trim().is_empty()
            {
                let dt0 = NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap();
                return Ok(match explicit_scale {
                    Some(s) if s <= 6 => Value::Text(crate::tz::format_datetimeoffset_with_scale(dt0, 0, s)),
                    _ => Value::Text("1900-01-01 00:00:00.000 +00:00".into()),
                });
            }
            let (dt, off, _, _) = parse_datetime_val_with_style_fmt(val, style, dateformat).ok_or_else(|| {
                "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string."
                    .to_string()
            })?;
            if !(1..=9999).contains(&dt.date().year()) {
                return Err(
                    "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string."
                        .to_string(),
                );
            }
            match explicit_scale {
                Some(s) if s <= 6 => Ok(Value::Text(crate::tz::format_datetimeoffset_with_scale(dt, off, s))),
                _ => {
                    if dt.time().nanosecond() % 1_000_000 == 0 {
                        Ok(Value::Text(crate::tz::format_datetimeoffset(dt, off)))
                    } else {
                        Ok(Value::Text(crate::tz::format_datetimeoffset_with_scale(dt, off, 7)))
                    }
                }
            }
        }
        "JSON" => {
            let s = value_ref_to_string(val);
            let parsed = serde_json::from_str::<serde_json::Value>(&s).map_err(|_| {
                "TSQL_ERR_13609_16_4:JSON text is not properly formatted. Unexpected character is found."
                    .to_string()
            })?;
            Ok(Value::Text(parsed.to_string()))
        }
        "VECTOR" => {
            let s = value_ref_to_string(val);
            let dims = upper
                .split('(')
                .nth(1)
                .and_then(|rest| rest.trim_end_matches(')').trim().parse::<usize>().ok());
            let vec = parse_vector_f32(&s, dims).map_err(|e| e.to_string())?;
            Ok(Value::Text(serde_json::to_string(&vec).unwrap_or_else(|_| "[]".into())))
        }
        "BINARY" | "VARBINARY" | "IMAGE" | "ROWVERSION" | "TIMESTAMP" => {
            let width = upper.split_once('(')
                .and_then(|(_, n)| n.trim_end_matches(')').trim().parse::<usize>().ok())
                .filter(|n| *n <= 8000);
            let written = if source == "unicode" { "nvarchar" } else { "varchar" };
            let mut bytes = match val {
                ValueRef::Blob(b) => b.to_vec(),
                // The binary form of xml is UTF-16 with its mark.
                ValueRef::Text(t) if source == "xml" => {
                    let text = std::str::from_utf8(t).map_err(|_| "TSQL_ERR_9420_16_1:XML parsing: illegal xml character")?;
                    let bytes: Vec<u8> = std::iter::once(0xFEFF).chain(text.encode_utf16()).flat_map(u16::to_le_bytes).collect();
                    if width.is_some_and(|n| bytes.len() > n) {
                        return Err("TSQL_ERR_6354_16_10:Target string size is too small to represent the XML instance".into());
                    }
                    bytes
                }
                // A target of varbinary(max) ignores another style.
                ValueRef::Text(_) if !matches!(style, 0..=2) && width.is_some() && (matches!(source, "ansi" | "unicode") || source.starts_with("cp")) =>
                    return Err(format!("TSQL_ERR_9809_16_1:The style {style} is not supported for conversions from {written} to varbinary.")),
                ValueRef::Text(t) if matches!(style, 1 | 2) => {
                    let invalid = || format!("TSQL_ERR_8114_16_5:Error converting data type {written} to varbinary.");
                    // A char value has blanks behind it.
                    let text = std::str::from_utf8(t).map_err(|_| invalid())?.trim_end_matches(' ');
                    let hex = if style == 1 {
                        text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")).ok_or_else(invalid)?
                    } else {
                        text
                    };
                    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err(invalid());
                    }
                    // The server does not pad an empty text of this style, but it pads blanks.
                    if style == 2 && t.is_empty() {
                        return Ok(Value::Blob(Vec::new()));
                    }
                    decode_hex_bytes(hex).ok_or_else(invalid)?
                }
                // `ansi` is the default code page. Another one has its number.
                ValueRef::Text(t) if source == "ansi" || source.starts_with("cp") => {
                    let page = source.strip_prefix("cp").and_then(|n| n.parse().ok()).unwrap_or(1252);
                    let text = std::str::from_utf8(t).map_err(|_| "TSQL_ERR_245_16_1:Invalid VARCHAR input.")?;
                    pockettsql_types::CodePage::find(page)
                        .map_or_else(|| t.to_vec(), |page| page.encode(text).into_owned())
                }
                ValueRef::Text(t) if source == "unicode" => std::str::from_utf8(t)
                    .map_err(|_| "TSQL_ERR_245_16_1:Invalid NVARCHAR input.")?
                    .encode_utf16().flat_map(u16::to_le_bytes).collect(),
                ValueRef::Text(t) => t.to_vec(),
                ValueRef::Integer(i) => {
                    // Integer conversions keep the low bytes and pad on the left.
                    let size = match source { "byte" => 1, "smallint" => 2, "int" => 4, _ => 8 };
                    let len = width.unwrap_or(size);
                    let keep = size.min(len);
                    let mut out = vec![0; if base == "BINARY" { len - keep } else { 0 }];
                    out.extend_from_slice(&i.to_be_bytes()[8 - keep..]);
                    return Ok(Value::Blob(out));
                }
                _ => value_ref_to_string(val).into_bytes(),
            };
            if let Some(n) = width {
                bytes.truncate(n);
                if base == "BINARY" {
                    bytes.resize(n, 0);
                }
            }
            Ok(Value::Blob(bytes))
        }
        _ => Ok(Value::Text(value_ref_to_string(val))),
    }
}

fn value_ref_to_codepoint(v: ValueRef<'_>) -> Option<i64> {
    match v {
        ValueRef::Integer(i) => Some(i),
        ValueRef::Real(f) => Some(f as i64),
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?.trim().parse::<i64>().ok(),
        ValueRef::Blob(b) => {
            if b.len() > 8 && b[..b.len() - 8].iter().any(|&x| x != 0) {
                return None;
            }
            let slice = if b.len() > 8 { &b[b.len() - 8..] } else { b };
            let mut acc = 0u64;
            for &byte in slice {
                acc = (acc << 8) | (byte as u64);
            }
            i64::try_from(acc).ok()
        }
        ValueRef::Null => None,
    }
}

pub(super) use pockettsql_types::{tsql_like_matches, tsql_patindex_pos};

fn round_overflow() -> rusqlite::Error {
    tsql_udf_err(8115, 16, 2, "Arithmetic overflow in numeric expression.")
}

fn round_exact(mut d: SqlDecimal, digits: i64, truncate: bool) -> rusqlite::Result<SqlDecimal> {
    let places = i64::from(d.scale).saturating_sub(digits);
    if places <= 0 {
        return Ok(d);
    }
    // No significant digit survives beyond the 38-digit SQL precision limit.
    if places > 38 {
        return Ok(SqlDecimal::zero(d.scale));
    }
    let factor = 10_i128.pow(places as u32);
    let mut q = d.unscaled / factor;
    if !truncate && (d.unscaled % factor).abs() >= factor / 2 {
        q += d.unscaled.signum();
    }
    d.unscaled = q.checked_mul(factor).ok_or_else(round_overflow)?;
    Ok(d)
}

pub(super) fn round_f64(f: f64, digits: i32, trunc: bool) -> f64 {
    if f == 0.0 {
        return f;
    }
    let scale = 10_f64.powi(digits);
    if !scale.is_finite() || scale == 0.0 {
        return if digits < 0 { 0.0 } else { f };
    }
    let shifted = f * scale;
    if !shifted.is_finite() || shifted.abs() >= 4503599627370496.0 {
        // The requested quantum is already below a representable increment.
        return f;
    }
    // 2.675 is stored as 2.67499…, and only the product is 267.5. The server
    // rounds the stored number, so take the step back that the product made.
    let above = digits > 0 && f.abs().mul_add(scale, -shifted.abs()) < 0.0;
    let size = shifted.abs();
    let down = above && if trunc { size.fract() == 0.0 } else { size.fract() == 0.5 };
    let rounded = if trunc { size.trunc() - f64::from(down) } else if down { size.trunc() } else { size.round() };
    // Half of the power of two below the place decides whether a zero has the sign.
    let unit = 10_f64.powi(-digits);
    let signed = digits != 0 && f.abs() > f64::from_bits(unit.to_bits() >> 52 << 52) / 2.0;
    if rounded == 0.0 && !signed { 0.0 } else { (rounded / scale).copysign(f) }
}

/// The binder supplies the comparison domain. Never infer numeric
/// semantics from text contents, or serialize a winning argument again.
pub(super) fn eval_greatest_or_least(
    ctx: &rusqlite::functions::Context<'_>,
    want_max: bool,
) -> rusqlite::Result<ScalarResult> {
    use ScalarResult::{Arg, Owned};
    if ctx.len() < 2 {
        return Err(tsql_udf_err(174, 15, 1, "GREATEST or LEAST requires at least one argument."));
    }
    let mode = ctx.get_raw(0).as_str()?;
    let invalid = || tsql_udf_err(245, 16, 1, "Incompatible storage for GREATEST or LEAST.");
    let compare_keys = KEY_COLLATIONS.iter().find(|(name, _)| *name == mode).map(|(_, compare)| *compare);
    let collation = pockettsql_types::Collation::from_name(mode);
    let mut winner = None;
    for i in 1..ctx.len() {
        let cell = ctx.get_raw(i);
        if matches!(cell, ValueRef::Null) { continue; }
        let Some(best) = winner else {
            winner = Some(i);
            continue;
        };
        let ord = match (mode, cell, ctx.get_raw(best)) {
            ("numeric", ValueRef::Integer(a), ValueRef::Integer(b)) => a.cmp(&b),
            ("numeric", ValueRef::Real(a), ValueRef::Real(b)) =>
                a.partial_cmp(&b).ok_or_else(invalid)?,
            ("guid", ValueRef::Blob(a), ValueRef::Blob(b)) => a.cmp(b),
            ("binary", ValueRef::Blob(a), ValueRef::Blob(b)) => super::crypto_agg::compare_binary(a,b),
            ("decimal", a, b) => {
                let a = SqlDecimal::parse(a.as_str()?).map_err(|_| invalid())?;
                let b = SqlDecimal::parse(b.as_str()?).map_err(|_| invalid())?;
                a.cmp(&b)
            }
            (_, a, b) => match compare_keys {
                Some(compare) => compare(a.as_str()?, b.as_str()?),
                None => collation.ok_or_else(invalid)?.compare(a.as_str()?, b.as_str()?),
            },
        };
        if (want_max && ord.is_gt()) || (!want_max && ord.is_lt()) {
            winner = Some(i);
        }
    }
    Ok(winner.map_or(Owned(Value::Null), Arg))
}

fn add_thousands_commas(num_str: &str) -> String {
    let (sign, rest) = if let Some(r) = num_str.strip_prefix('-') {
        ("-", r)
    } else {
        ("", num_str)
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    let bytes = int_part.as_bytes();
    let mut grouped = String::with_capacity(int_part.len() + int_part.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(b as char);
    }
    match frac_part {
        Some(f) => format!("{sign}{grouped}.{f}"),
        None => format!("{sign}{grouped}"),
    }
}

fn soundex_code_char(c: char) -> char {
    match c.to_ascii_uppercase() {
        'B' | 'F' | 'P' | 'V' => '1',
        'C' | 'G' | 'J' | 'K' | 'Q' | 'S' | 'X' | 'Z' => '2',
        'D' | 'T' => '3',
        'L' => '4',
        'M' | 'N' => '5',
        'R' => '6',
        _ => '0',
    }
}

/// The first letter and the codes of the letters after it. The text ends at the
/// first character that is no letter. Letters without a code separate two equal codes.
pub(super) fn compute_soundex(s: &str) -> String {
    let mut letters = s.chars().take_while(|c| c.is_alphabetic());
    let Some(first) = letters.next() else {
        return "0000".into();
    };
    let mut out: String = first.to_uppercase().collect();
    let mut prev = soundex_code_char(first);
    let mut count = 1;
    for c in letters {
        let code = soundex_code_char(c);
        if code != '0' && code != prev {
            out.push(code);
            count += 1;
            if count == 4 {
                break;
            }
        }
        prev = code;
    }
    out.extend(std::iter::repeat_n('0', 4 - count));
    out
}

// Empty intermediate qualifiers are significant (tempdb..#t).
fn multipart_identifier(input: &str) -> Option<Vec<String>> {
    let mut parts = Vec::with_capacity(4);
    // The server keeps every blank: none can stand outside the delimiters.
    let mut chars = input.chars().peekable();
    loop {
        if parts.len() == 4 { return None; }
        let mut part = String::new();
        if let Some(open) = chars.next_if(|c| matches!(c, '[' | '"')) {
            let end = if open == '[' { ']' } else { '"' };
            loop {
                let ch = chars.next()?;
                if ch == end && chars.next_if_eq(&end).is_none() { break; }
                part.push(ch);
            }
        } else {
            while let Some(c) = chars.next_if(|c| *c != '.') {
                if matches!(c, '[' | ']' | '"') { return None; }
                part.push(c);
            }
        }
        if part.encode_utf16().count() > 128 { return None; }
        parts.push(part);
        match chars.next() {
            None => return parts.last().is_some_and(|name| !name.is_empty()).then_some(parts),
            Some('.') => (),
            _ => return None,
        }
    }
}

// Forward the original SQLite argument without copying text or blob data.
pub(super) enum ScalarResult {
    Arg(usize),
    Owned(Value),
}

impl rusqlite::ToSql for ScalarResult {
    fn to_sql(&self, target: rusqlite::types::Assign) -> rusqlite::Result<()> {
        match self {
            Self::Arg(index) => target.assign_arg(*index),
            Self::Owned(value) => value.to_sql(target),
        }
    }

    fn into_sql(self, target: rusqlite::types::Assign) -> rusqlite::Result<()> {
        match self {
            Self::Arg(index) => target.assign_arg(index),
            Self::Owned(value) => value.into_sql(target),
        }
    }
}

#[cfg(test)]
mod date_conversion_tests {
    use super::*;

    #[test]
    fn midnight_matches_full_formatter_at_each_scale() {
        for scale in 0..=7 {
            let target = format!("DATETIME2({scale})");
            for input in ["0001-01-01", "1900-02-28", "2000-02-29", "9999-12-31"] {
                let raw = ValueRef::Text(input.as_bytes());
                let expected = convert_value_with_style_fmt(&target, raw, 0, "mdy", false, "").unwrap();
                assert_eq!(date_midnight(&target, raw), Some(expected), "{target} {input}");
            }
        }
        for input in ["1900-02-29", "0000-01-01", "2024-13-01", "20240101", "2024-01-01 12:00:00", "2024-0é-01"] {
            assert!(date_midnight("DATETIME2(7)", ValueRef::Text(input.as_bytes())).is_none());
        }
    }
}
