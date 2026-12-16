use super::json_vector::{format_rows_as_json_udf, parse_vector_f32};
use super::datetime::*;
use super::*;

pub(super) fn register_string_and_convert_udfs(
    conn: &Connection,
    runtime: Arc<RwLock<SessionRuntimeInfo>>,
) -> rusqlite::Result<()> {
    // 3. GUID
    conn.create_scalar_function("tsql_newid", 0, FunctionFlags::SQLITE_UTF8, |_ctx| {
        Ok(Uuid::new_v4().as_bytes().to_vec())
    })?;
    conn.create_scalar_function("tsql_guid_str", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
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
    conn.create_scalar_function("tsql_len", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("");
                // T-SQL LEN excludes trailing spaces
                let trimmed = trim_trailing_spaces(s);
                Ok(Value::Integer(trimmed.chars().count() as i64))
            }
            other => {
                let s = value_ref_to_string(other);
                Ok(Value::Integer(trim_trailing_spaces(&s).chars().count() as i64))
            }
        }
    })?;
    conn.create_scalar_function("tsql_datalength", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Blob(b) => Ok(Value::Integer(b.len() as i64)),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("");
                Ok(Value::Integer((s.encode_utf16().count() * 2) as i64))
            }
            ValueRef::Integer(_) => Ok(Value::Integer(4)),
            ValueRef::Real(_) => Ok(Value::Integer(8)),
        }
    })?;
    conn.create_scalar_function("tsql_datalength_ansi", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Blob(b) => Ok(Value::Integer(b.len() as i64)),
            ValueRef::Text(t) => Ok(Value::Integer(t.len() as i64)),
            ValueRef::Integer(_) => Ok(Value::Integer(4)),
            ValueRef::Real(_) => Ok(Value::Integer(8)),
        }
    })?;
    conn.create_scalar_function("tsql_substring", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 2 || ctx.len() > 3 {
            return Err(rusqlite::Error::UserFunctionError("SUBSTRING expects 2 or 3 arguments.".into()));
        }
        if matches!(ctx.get_raw(0), ValueRef::Null)
            || matches!(ctx.get_raw(1), ValueRef::Null)
            || (ctx.len() == 3 && matches!(ctx.get_raw(2), ValueRef::Null))
        {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let start: i64 = ctx.get(1)?;
        let chars: Vec<char> = s.chars().collect();
        let len: i64 = if ctx.len() == 3 {
            ctx.get(2)?
        } else {
            (chars.len() as i64).saturating_sub(start - 1).max(0)
        };
        if len < 0 {
            return Err(tsql_udf_err(537, 16, 3, "Invalid length parameter passed to the LEFT or SUBSTRING function."));
        }
        let s_end = start.saturating_add(len).saturating_sub(1);
        let lo = start.max(1);
        let hi = s_end.min(chars.len() as i64);
        if hi < lo {
            return Ok(Value::Text(String::new()));
        }
        Ok(Value::Text(chars[(lo - 1) as usize..hi as usize].iter().collect()))
    })?;
    conn.create_scalar_function("tsql_like", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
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
    conn.create_scalar_function("tsql_like_collated", 4, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let pat = value_ref_to_string(ctx.get_raw(1));
        let esc = if matches!(ctx.get_raw(2), ValueRef::Null) {
            None
        } else {
            value_ref_to_string(ctx.get_raw(2)).chars().next()
        };
        let is_cs = ctx.get::<i64>(3).unwrap_or(0) != 0;
        Ok(Value::Integer(if tsql_like_matches(&s, &pat, esc, is_cs) { 1 } else { 0 }))
    })?;
    conn.create_scalar_function("tsql_upper", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let is_tr = ctx.get::<i64>(1).unwrap_or(0) != 0;
        if is_tr {
            let out: String = s.chars().flat_map(|c| match c {
                'i' => ['İ'].into_iter().collect::<String>().chars().collect::<Vec<_>>(),
                'ı' => vec!['I'],
                other => other.to_uppercase().collect::<Vec<_>>(),
            }).collect();
            Ok(Value::Text(out))
        } else {
            Ok(Value::Text(s.to_uppercase()))
        }
    })?;
    conn.create_scalar_function("tsql_lower", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let is_tr = ctx.get::<i64>(1).unwrap_or(0) != 0;
        if is_tr {
            let out: String = s.chars().flat_map(|c| match c {
                'İ' => vec!['i'],
                'I' => vec!['ı'],
                other => other.to_lowercase().collect::<Vec<_>>(),
            }).collect();
            Ok(Value::Text(out))
        } else {
            Ok(Value::Text(s.to_lowercase()))
        }
    })?;
    conn.create_scalar_function("tsql_patindex", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let pat = value_ref_to_string(ctx.get_raw(0));
        let s = value_ref_to_string(ctx.get_raw(1));
        Ok(Value::Integer(tsql_patindex_pos(&pat, &s)))
    })?;
    conn.create_scalar_function("tsql_replace_ci", 3, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) || matches!(ctx.get_raw(2), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let from = value_ref_to_string(ctx.get_raw(1));
        let to = value_ref_to_string(ctx.get_raw(2));
        Ok(Value::Text(replace_ci(&s, &from, &to)))
    })?;
    conn.create_scalar_function("tsql_translate", 3, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) || matches!(ctx.get_raw(2), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let from_chars: Vec<char> = value_ref_to_string(ctx.get_raw(1)).chars().collect();
        let to_chars: Vec<char> = value_ref_to_string(ctx.get_raw(2)).chars().collect();
        if from_chars.len() != to_chars.len() {
            return Err(rusqlite::Error::UserFunctionError("The second and third arguments of the TRANSLATE built-in function must contain an equal number of characters.".into()));
        }
        let mut out = String::with_capacity(s.len());
        for ch in s.chars() {
            if let Some(pos) = from_chars.iter().position(|c| *c == ch) {
                out.push(to_chars[pos]);
            } else {
                out.push(ch);
            }
        }
        Ok(Value::Text(out))
    })?;
    conn.create_scalar_function("tsql_space", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let n: i64 = ctx.get(0)?;
        if n < 0 {
            return Ok(Value::Null);
        }
        Ok(Value::Text(" ".repeat((n as usize).min(100_000))))
    })?;
    conn.create_scalar_function("tsql_quotename", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let qc = if ctx.len() >= 2 && !matches!(ctx.get_raw(1), ValueRef::Null) {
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
    conn.create_scalar_function("tsql_parsename", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let obj = value_ref_to_string(ctx.get_raw(0));
        let idx: i64 = ctx.get(1)?;
        if !(1..=4).contains(&idx) {
            return Ok(Value::Null);
        }
        let parts: Vec<&str> = obj.split('.').collect();
        let len = parts.len();
        if (idx as usize) > len {
            return Ok(Value::Null);
        }
        let part = parts[len - idx as usize].trim_matches(|c| c == '[' || c == ']');
        Ok(Value::Text(part.to_string()))
    })?;
    conn.create_scalar_function("tsql_ascii", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        match s.bytes().next() {
            Some(b) => Ok(Value::Integer(b as i64)),
            None => Ok(Value::Null),
        }
    })?;
    conn.create_scalar_function("tsql_unicode", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        match s.chars().next() {
            Some(c) => Ok(Value::Integer(c as u32 as i64)),
            None => Ok(Value::Null),
        }
    })?;
    conn.create_scalar_function("tsql_char", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let Some(code) = value_ref_to_codepoint(ctx.get_raw(0)) else {
            return Ok(Value::Null);
        };
        if !(0..=255).contains(&code) {
            return Ok(Value::Null);
        }
        Ok(Value::Text(((code as u8) as char).to_string()))
    })?;
    conn.create_scalar_function("tsql_nchar", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let Some(code) = value_ref_to_codepoint(ctx.get_raw(0)) else {
            return Ok(Value::Null);
        };
        match u32::try_from(code).ok().and_then(char::from_u32) {
            Some(c) => Ok(Value::Text(c.to_string())),
            None => Ok(Value::Null),
        }
    })?;
    conn.create_scalar_function("tsql_choose", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let idx: i64 = ctx.get(0)?;
        if idx < 1 || (idx as usize) >= ctx.len() {
            return Ok(Value::Null);
        }
        Ok(Value::from(ctx.get_raw(idx as usize)))
    })?;
    conn.create_scalar_function("tsql_sign", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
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
    conn.create_scalar_function("tsql_round", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let digits: i64 = ctx.get(1)?;
        let trunc = ctx.len() >= 3 && !matches!(ctx.get_raw(2), ValueRef::Null) && ctx.get::<i64>(2).unwrap_or(0) != 0;
        match ctx.get_raw(0) {
            ValueRef::Integer(i) => {
                if digits >= 0 {
                    Ok(Value::Integer(i))
                } else {
                    let factor = 10_i64.saturating_pow((-digits) as u32);
                    let res = if trunc {
                        (i / factor) * factor
                    } else {
                        let rem = i % factor;
                        let half = factor / 2;
                        let base = (i / factor) * factor;
                        if rem.abs() >= half {
                            base + if i >= 0 { factor } else { -factor }
                        } else {
                            base
                        }
                    };
                    Ok(Value::Integer(res))
                }
            }
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("").trim();
                if let Ok(d) = SqlDecimal::parse(s) {
                    let orig_scale = d.scale;
                    let rounded = if digits >= 0 {
                        let target_scale = (digits as u8).min(orig_scale);
                        let diff = orig_scale - target_scale;
                        if diff == 0 {
                            d
                        } else {
                            let factor = 10_i128.pow(diff as u32);
                            let q = d.unscaled / factor;
                            let r = (d.unscaled % factor).abs();
                            let adj_q = if !trunc && r * 2 >= factor {
                                q + if d.unscaled >= 0 { 1 } else { -1 }
                            } else {
                                q
                            };
                            SqlDecimal {
                                unscaled: adj_q * factor,
                                scale: orig_scale,
                            }
                        }
                    } else {
                        let factor = 10_i128.pow(orig_scale as u32 + (-digits) as u32);
                        let q = d.unscaled / factor;
                        let r = (d.unscaled % factor).abs();
                        let adj_q = if !trunc && r * 2 >= factor {
                            q + if d.unscaled >= 0 { 1 } else { -1 }
                        } else {
                            q
                        };
                        SqlDecimal {
                            unscaled: adj_q * factor,
                            scale: orig_scale,
                        }
                    };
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
    conn.create_scalar_function("tsql_power", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let Some((b, e)) = get_f64_pair(ctx.get_raw(0), ctx.get_raw(1))? else {
            return Ok(Value::Null);
        };
        Ok(Value::Real(b.powf(e)))
    })?;
    conn.create_scalar_function("tsql_sqrt", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let Some(x) = get_f64_arg(ctx.get_raw(0))? else {
            return Ok(Value::Null);
        };
        if x < 0.0 {
            return Err(tsql_udf_err(3623, 16, 1, "An invalid floating point operation occurred."));
        }
        Ok(Value::Real(x.sqrt()))
    })?;
    conn.create_scalar_function("tsql_log", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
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
    conn.create_scalar_function("tsql_log10", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let Some(x) = get_f64_arg(ctx.get_raw(0))? else {
            return Ok(Value::Null);
        };
        if x <= 0.0 {
            return Err(tsql_udf_err(3623, 16, 1, "An invalid floating point operation occurred."));
        }
        Ok(Value::Real(x.log10()))
    })?;
    conn.create_scalar_function("tsql_exp", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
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
    conn.create_scalar_function("tsql_raise_err", 2, FunctionFlags::SQLITE_UTF8, |ctx| {
        let code: i64 = ctx.get(0).unwrap_or(50000);
        let msg = value_ref_to_string(ctx.get_raw(1));
        Err::<Value, _>(rusqlite::Error::UserFunctionError(format!("TSQL_ERR_{code}:{msg}").into()))
    })?;
    conn.create_scalar_function("tsql_maxrec_step", 2, FunctionFlags::SQLITE_UTF8, |ctx| {
        let depth: i64 = ctx.get(0).unwrap_or(0);
        let limit: i64 = ctx.get(1).unwrap_or(100);
        if depth >= limit {
            return Err(rusqlite::Error::UserFunctionError(
                format!("TSQL_ERR_530:The statement terminated. The maximum recursion {limit} has been exhausted before statement completion.").into(),
            ));
        }
        Ok(Value::Integer(depth + 1))
    })?;
    conn.create_scalar_function("tsql_left", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let n: i64 = ctx.get(1)?;
        if n < 0 {
            return Err(tsql_udf_err(
                537,
                16,
                3,
                "Invalid length parameter passed to the LEFT or SUBSTRING function.",
            ));
        }
        let out: String = s.chars().take(n as usize).collect();
        Ok(Value::Text(out))
    })?;
    conn.create_scalar_function("tsql_right", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let n: i64 = ctx.get(1)?;
        if n < 0 {
            return Err(tsql_udf_err(
                536,
                16,
                4,
                "Invalid length parameter passed to the RIGHT function.",
            ));
        }
        let chars: Vec<char> = s.chars().collect();
        let start = chars.len().saturating_sub(n as usize);
        let out: String = chars[start..].iter().collect();
        Ok(Value::Text(out))
    })?;
    conn.create_scalar_function("tsql_charindex", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 2 || ctx.len() > 3 {
            return Err(rusqlite::Error::UserFunctionError("CHARINDEX expects 2 or 3 args".into()));
        }
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let needle = value_ref_to_string(ctx.get_raw(0)).to_lowercase();
        let haystack = value_ref_to_string(ctx.get_raw(1)).to_lowercase();
        if needle.is_empty() {
            return Ok(Value::Integer(0));
        }
        let start: i64 = if ctx.len() == 3 {
            if matches!(ctx.get_raw(2), ValueRef::Null) {
                1
            } else {
                ctx.get::<i64>(2)?.max(1)
            }
        } else {
            1
        };
        let char_skip = (start - 1) as usize;
        let byte_offset = haystack
            .char_indices()
            .nth(char_skip)
            .map(|(idx, _)| idx)
            .unwrap_or(haystack.len());
        if let Some(found_byte) = haystack[byte_offset..].find(&needle) {
            let char_pos = haystack[..byte_offset + found_byte].chars().count() + 1;
            Ok(Value::Integer(char_pos as i64))
        } else {
            Ok(Value::Integer(0))
        }
    })?;
    conn.create_scalar_function("tsql_stuff", 4, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) || matches!(ctx.get_raw(2), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let start: i64 = ctx.get(1)?;
        let len: i64 = ctx.get(2)?;
        if start <= 0 || len < 0 {
            return Ok(Value::Null);
        }
        let chars: Vec<char> = s.chars().collect();
        let idx = (start - 1) as usize;
        if idx >= chars.len() {
            return Ok(Value::Null);
        }
        let repl = if matches!(ctx.get_raw(3), ValueRef::Null) {
            String::new()
        } else {
            value_ref_to_string(ctx.get_raw(3))
        };
        let end = (idx + len as usize).min(chars.len());
        let mut out: String = chars[..idx].iter().collect();
        out.push_str(&repl);
        out.extend(&chars[end..]);
        Ok(Value::Text(out))
    })?;
    conn.create_scalar_function("tsql_replicate", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let n: i64 = ctx.get(1)?;
        if n < 0 {
            return Ok(Value::Null);
        }
        Ok(Value::Text(s.repeat((n as usize).min(100_000))))
    })?;
    conn.create_scalar_function("tsql_reverse", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        Ok(Value::Text(s.chars().rev().collect()))
    })?;
    conn.create_scalar_function("tsql_concat", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let mut out = String::new();
        for i in 0..ctx.len() {
            let v = ctx.get_raw(i);
            if !matches!(v, ValueRef::Null) {
                out.push_str(&value_ref_to_string(v));
            }
        }
        Ok(Value::Text(out))
    })?;

    // 5. Conditional / Conversion
    conn.create_scalar_function("tsql_bytes_to_nvarchar", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Blob(b) => {
                let units: Vec<u16> = b
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                Ok(Value::Text(String::from_utf16_lossy(&units)))
            }
            other => Ok(Value::Text(value_ref_to_string(other))),
        }
    })?;
    conn.create_scalar_function("tsql_bytes_to_varchar", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Blob(b) => Ok(Value::Text(String::from_utf8_lossy(b).into_owned())),
            other => Ok(Value::Text(value_ref_to_string(other))),
        }
    })?;
    conn.create_scalar_function("tsql_json_safe", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Integer(i) => Ok(Value::Integer(i)),
            ValueRef::Real(f) => Ok(Value::Real(f)),
            ValueRef::Text(t) => Ok(Value::Text(String::from_utf8_lossy(t).into_owned())),
            ValueRef::Blob(b) => Ok(Value::Text(format!("{BLOB_JSON_SENTINEL}{}", hex_bytes(b)))),
        }
    })?;
    conn.create_scalar_function("tsql_json_unbox", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Integer(i) => Ok(Value::Integer(i)),
            ValueRef::Real(f) => Ok(Value::Real(f)),
            ValueRef::Blob(b) => Ok(Value::Blob(b.to_vec())),
            ValueRef::Text(t) => {
                let s = String::from_utf8_lossy(t);
                if let Some(hex) = s.strip_prefix(BLOB_JSON_SENTINEL)
                    && let Some(bytes) = decode_hex_bytes(hex)
                {
                    Ok(Value::Blob(bytes))
                } else {
                    Ok(Value::Text(s.into_owned()))
                }
            }
        }
    })?;
    conn.create_scalar_function("tsql_for_json", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let spec_s: String = ctx.get(0)?;
        let rows_s: String = ctx.get(1)?;
        format_rows_as_json_udf(&spec_s, &rows_s)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))
    })?;
    conn.create_scalar_function("tsql_iif", 3, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let cond = match ctx.get_raw(0) {
            ValueRef::Null => false,
            ValueRef::Integer(i) => i != 0,
            ValueRef::Real(f) => f != 0.0,
            ValueRef::Text(t) => !t.is_empty(),
            ValueRef::Blob(b) => !b.is_empty(),
        };
        let chosen = if cond { ctx.get_raw(1) } else { ctx.get_raw(2) };
        Ok(Value::from(chosen))
    })?;
    let rt_conv = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_convert", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        if ctx.len() < 2 {
            return Err(rusqlite::Error::UserFunctionError("tsql_convert requires >= 2 args".into()));
        }
        let target: String = ctx.get(0)?;
        let val = ctx.get_raw(1);
        let style = if ctx.len() >= 3 {
            ctx.get::<i64>(2).unwrap_or(0)
        } else {
            0
        };
        let is_try = ctx.len() >= 4 && ctx.get::<i64>(3).unwrap_or(0) != 0;
        if matches!(val, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let (dfmt, num_ra) = {
            let guard = rt_conv.read();
            (guard.dateformat.clone(), guard.numeric_roundabort)
        };
        match convert_value_with_style_fmt(&target, val, style, &dfmt, num_ra) {
            Ok(v) => Ok(v),
            Err(_) if is_try => Ok(Value::Null),
            Err(e) => Err(rusqlite::Error::UserFunctionError(e.into())),
        }
    })?;

    // 6. Exact Decimal UDFs (tsql_dec_div omits DETERMINISTIC so SQLite doesn't hoist div-by-zero out of CASE/IIF)
    conn.create_scalar_function("tsql_dec_add", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        dec_bin_op(ctx.get_raw(0), ctx.get_raw(1), |a, b| a.checked_add(b))
    })?;
    conn.create_scalar_function("tsql_dec_sub", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        dec_bin_op(ctx.get_raw(0), ctx.get_raw(1), |a, b| a.checked_sub(b))
    })?;
    conn.create_scalar_function("tsql_dec_mul", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        dec_bin_op(ctx.get_raw(0), ctx.get_raw(1), |a, b| a.checked_mul(b))
    })?;
    let rt_ddiv = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_dec_div", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        let v1 = ctx.get_raw(0);
        let v2 = ctx.get_raw(1);
        if matches!(v1, ValueRef::Null) || matches!(v2, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = rt_ddiv.read();
        let suppress = g.arithignore || (!g.arithabort && !g.ansi_warnings);
        drop(g);
        if suppress && let Ok(d2) = value_ref_to_decimal(v2) && d2.unscaled == 0 {
            return Ok(Value::Null);
        }
        dec_bin_op(v1, v2, |a, b| a.checked_div(b))
    })?;
    let rt_dmod = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_dec_mod", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        let v1 = ctx.get_raw(0);
        let v2 = ctx.get_raw(1);
        if matches!(v1, ValueRef::Null) || matches!(v2, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = rt_dmod.read();
        let suppress = g.arithignore || (!g.arithabort && !g.ansi_warnings);
        drop(g);
        if suppress && let Ok(d2) = value_ref_to_decimal(v2) && d2.unscaled == 0 {
            return Ok(Value::Null);
        }
        dec_bin_op(v1, v2, |a, b| a.checked_rem(b))
    })?;
    conn.create_scalar_function("tsql_dec_neg", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let v = ctx.get_raw(0);
        if matches!(v, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let d = value_ref_to_decimal(v)?;
        let res = d.checked_neg().map_err(|e| rusqlite::Error::UserFunctionError(e.message.into()))?;
        Ok(Value::Text(res.to_string()))
    })?;
    conn.create_scalar_function("tsql_dec_cmp", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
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

    let rt_imod = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_imod", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a: i64 = ctx.get(0)?;
        let b: i64 = ctx.get(1)?;
        if b == 0 {
            let g = rt_imod.read();
            if g.arithignore || (!g.arithabort && !g.ansi_warnings) {
                return Ok(Value::Null);
            }
            return Err(tsql_udf_err(8134, 16, 1, "Divide by zero error encountered."));
        }
        Ok(Value::Integer(a % b))
    })?;

    conn.create_scalar_function("tsql_check_str_len", 6, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let raw = ctx.get_raw(0);
        if matches!(raw, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(raw);
        let max_len = ctx.get::<i64>(1).unwrap_or(0).max(0) as usize;
        if s.chars().count() > max_len {
            let db = value_ref_to_string(ctx.get_raw(2));
            let stbl = value_ref_to_string(ctx.get_raw(3));
            let col = value_ref_to_string(ctx.get_raw(4));
            let compat = ctx.get::<i64>(5).unwrap_or(160);
            if compat >= 150 {
                let trunc: String = s.chars().take(max_len).collect();
                return Err(tsql_udf_err(
                    2628,
                    16,
                    1,
                    format!(
                        "String or binary data would be truncated in table '{db}.{stbl}', column '{col}'. Truncated value: '{trunc}'."
                    ),
                ));
            }
            return Err(tsql_udf_err(8152, 16, 30, "String or binary data would be truncated."));
        }
        Ok(value_ref_to_owned(raw))
    })?;

    conn.create_scalar_function(
        "tsql_check_int_range",
        4,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let raw = ctx.get_raw(0);
            if matches!(raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let min_v = ctx.get::<i64>(1).unwrap_or(i64::MIN);
            let max_v = ctx.get::<i64>(2).unwrap_or(i64::MAX);
            let type_name = value_ref_to_string(ctx.get_raw(3));
            let overflow = || {
                tsql_udf_err(
                    220,
                    16,
                    2,
                    format!("Arithmetic overflow error for data type {type_name}."),
                )
            };
            let v = match raw {
                ValueRef::Integer(i) => i,
                ValueRef::Real(f) => {
                    if !f.is_finite() || f.trunc() < (min_v as f64) || f.trunc() > (max_v as f64) {
                        return Err(overflow());
                    }
                    f.trunc() as i64
                }
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("").trim();
                    if s.is_empty() {
                        0
                    } else if let Ok(i) = s.parse::<i64>() {
                        i
                    } else if let Ok(f) = s.parse::<f64>() {
                        if !f.is_finite() || f.trunc() < (min_v as f64) || f.trunc() > (max_v as f64) {
                            return Err(overflow());
                        }
                        f.trunc() as i64
                    } else {
                        return Err(tsql_udf_err(
                            245,
                            16,
                            1,
                            format!(
                                "Conversion failed when converting the varchar value '{s}' to data type {type_name}."
                            ),
                        ));
                    }
                }
                ValueRef::Blob(b) => {
                    if b.is_empty() {
                        0
                    } else if b.len() == 1 {
                        b[0] as i64
                    } else if b.len() <= 4 {
                        let mut buf = [0u8; 4];
                        buf[4 - b.len()..].copy_from_slice(b);
                        i32::from_be_bytes(buf) as i64
                    } else if b.len() <= 8 {
                        let mut buf = [0u8; 8];
                        buf[8 - b.len()..].copy_from_slice(b);
                        i64::from_be_bytes(buf)
                    } else {
                        return Err(overflow());
                    }
                }
                ValueRef::Null => return Ok(Value::Null),
            };
            if v < min_v || v > max_v {
                return Err(overflow());
            }
            Ok(Value::Integer(v))
        },
    )?;

    conn.create_scalar_function(
        "tsql_check_bin_len",
        7,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let raw = ctx.get_raw(0);
            if matches!(raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let max_len = ctx.get::<i64>(1).unwrap_or(0).max(0) as usize;
            let is_fixed = ctx.get::<i64>(2).unwrap_or(0) != 0;
            let db = value_ref_to_string(ctx.get_raw(3));
            let stbl = value_ref_to_string(ctx.get_raw(4));
            let col = value_ref_to_string(ctx.get_raw(5));
            let compat = ctx.get::<i64>(6).unwrap_or(160);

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
                ValueRef::Null => return Ok(Value::Null),
            };

            if bytes.len() > max_len {
                if compat >= 150 {
                    return Err(tsql_udf_err(
                        2628,
                        16,
                        1,
                        format!(
                            "String or binary data would be truncated in table '{db}.{stbl}', column '{col}'. Truncated value: ''."
                        ),
                    ));
                }
                return Err(tsql_udf_err(
                    8152,
                    16,
                    30,
                    "String or binary data would be truncated.",
                ));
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
            Ok(Value::Blob(bytes))
        },
    )?;


    Ok(())
}

pub(super) fn convert_value_with_style_fmt(
    target: &str,
    val: ValueRef<'_>,
    style: i64,
    dateformat: &str,
    numeric_roundabort: bool,
) -> Result<Value, String> {
    let upper = target.trim().to_ascii_uppercase();
    let base = upper.split('(').next().unwrap_or(&upper).trim();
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
                23 => dt.date().format("%Y-%m-%d").to_string(),
                101 => dt.date().format("%m/%d/%Y").to_string(),
                103 => dt.date().format("%d/%m/%Y").to_string(),
                104 => dt.date().format("%d.%m.%Y").to_string(),
                105 => dt.date().format("%d-%m-%Y").to_string(),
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
                } else if base_lower == "int" {
                    Err("TSQL_ERR_8115_16_2:Arithmetic overflow error converting expression to data type int.".into())
                } else {
                    let st = if base_lower == "tinyint" { 2 } else { 1 };
                    Err(format!(
                        "TSQL_ERR_220_16_{st}:Arithmetic overflow error for data type {base_lower}, value = {i}."
                    ))
                }
            };
            match val {
                ValueRef::Integer(i) => check_int_range(i),
                ValueRef::Real(f) => check_int_range(f as i64),
                ValueRef::Blob(b) => {
                    let mut padded = [0u8; 8];
                    let take = b.len().min(8);
                    padded[8 - take..].copy_from_slice(&b[b.len() - take..]);
                    check_int_range(i64::from_be_bytes(padded))
                }
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("").trim();
                    if s.is_empty() {
                        check_int_range(0)
                    } else if let Ok(i) = s.parse::<i64>() {
                        check_int_range(i)
                    } else if let Ok(d) = SqlDecimal::parse(s) {
                        let r = d.rescale(0).map_err(|e| format!("TSQL_ERR_245_16_1:{}", e.message))?;
                        check_int_range(r.unscaled as i64)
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
            ValueRef::Integer(i) => Ok(Value::Integer(if i != 0 { 1 } else { 0 })),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("").trim();
                match s.to_ascii_uppercase().as_str() {
                    "1" | "TRUE" => Ok(Value::Integer(1)),
                    "0" | "FALSE" | "" => Ok(Value::Integer(0)),
                    _ => Err(format!(
                        "TSQL_ERR_245_16_1:Conversion failed when converting the nvarchar value '{s}' to data type bit."
                    )),
                }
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
            let out = match target_scale {
                Some(s) => d
                    .rescale(s)
                    .map_err(|e| format!("TSQL_ERR_8115_16_8:{}", e.message))?,
                None => d,
            };
            if let Some(p) = target_prec {
                let s_eff = target_scale.unwrap_or(0);
                let int_digits = out.unscaled.abs().checked_div(10_i128.pow(s_eff as u32)).unwrap_or(0);
                let max_int = 10_i128.checked_pow((p.saturating_sub(s_eff)) as u32).unwrap_or(i128::MAX);
                if int_digits >= max_int {
                    return Err(format!(
                        "TSQL_ERR_8115_16_8:Arithmetic overflow error converting expression to data type {base_lower}."
                    ));
                }
            }
            if is_sm && (out.unscaled < i32::MIN as i128 || out.unscaled > i32::MAX as i128) {
                return Err(
                    "TSQL_ERR_8115_16_8:Arithmetic overflow error converting expression to data type smallmoney."
                        .into(),
                );
            }
            if base == "MONEY" && (out.unscaled < i64::MIN as i128 || out.unscaled > i64::MAX as i128) {
                return Err(
                    "TSQL_ERR_8115_16_8:Arithmetic overflow error converting expression to data type money."
                        .into(),
                );
            }
            if numeric_roundabort
                && target_scale.is_some_and(|s| s < d.scale)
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
            match val {
                ValueRef::Integer(i) => Ok(Value::Real(i as f64)),
                ValueRef::Real(f) => Ok(Value::Real(f)),
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("").trim();
                    if s.is_empty() {
                        Ok(Value::Real(0.0))
                    } else {
                        s.parse::<f64>().map(Value::Real).map_err(|_| {
                            format!(
                                "TSQL_ERR_8114_16_5:Error converting data type nvarchar to {base_lower}."
                            )
                        })
                    }
                }
                _ => Err(format!(
                    "TSQL_ERR_8114_16_5:Error converting data type to {base_lower}."
                )),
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
                let cur_len = s.chars().count();
                if cur_len > n {
                    s = s.chars().take(n).collect();
                }
            }
            Ok(Value::Text(s))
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
            Ok(Value::Text(dt.date().format("%Y-%m-%d").to_string()))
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
            Ok(Value::Text(rounded.format("%Y-%m-%d %H:%M:%S").to_string()))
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
            Ok(Value::Text(rounded.format("%Y-%m-%d %H:%M:%S%.3f").to_string()))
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
            match explicit_scale {
                Some(s) if s <= 6 => {
                    let (rdt, frac) = crate::tz::format_subsec_fraction(dt, s);
                    Ok(Value::Text(format!("{}{}", rdt.format("%Y-%m-%d %H:%M:%S"), frac)))
                }
                _ => {
                    if dt.time().nanosecond() % 1_000_000 == 0 {
                        Ok(Value::Text(dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string()))
                    } else {
                        let (rdt, frac) = crate::tz::format_subsec_fraction(dt, 7);
                        Ok(Value::Text(format!("{}{}", rdt.format("%Y-%m-%d %H:%M:%S"), frac)))
                    }
                }
            }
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
        "VARBINARY" | "BINARY" | "IMAGE" | "ROWVERSION" | "TIMESTAMP" => match val {
            ValueRef::Blob(b) => Ok(Value::Blob(b.to_vec())),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("");
                if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))
                    && let Some(bytes) = decode_hex_bytes(hex)
                {
                    Ok(Value::Blob(bytes))
                } else {
                    Ok(Value::Blob(t.to_vec()))
                }
            }
            ValueRef::Integer(i) => Ok(Value::Blob(i.to_be_bytes().to_vec())),
            _ => Ok(Value::Blob(value_ref_to_string(val).into_bytes())),
        },
        _ => Ok(Value::Text(value_ref_to_string(val))),
    }
}

pub(super) fn format_message_template(template: &str, args: &[ValueRef<'_>]) -> String {
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::with_capacity(template.len());
    let mut i = 0usize;
    let mut arg_idx = 0usize;
    while i < chars.len() {
        if chars[i] == '%' && i + 1 < chars.len() {
            if chars[i + 1] == '%' {
                out.push('%');
                i += 2;
                continue;
            }
            let mut j = i + 1;
            while j < chars.len()
                && (chars[j].is_ascii_digit()
                    || matches!(chars[j], '-' | '+' | ' ' | '0' | '#' | '.' | '*' | 'l' | 'I'))
            {
                j += 1;
            }
            if j < chars.len()
                && matches!(chars[j], 'd' | 'i' | 'u' | 'o' | 'x' | 'X' | 's' | 'S')
            {
                let spec = chars[j];
                if let Some(raw) = args.get(arg_idx) {
                    arg_idx += 1;
                    if matches!(raw, ValueRef::Null) {
                        out.push_str("(null)");
                    } else {
                        match spec {
                            'o' => {
                                let n = match raw {
                                    ValueRef::Integer(v) => *v,
                                    ValueRef::Real(r) => *r as i64,
                                    _ => value_ref_to_string(*raw).trim().parse::<i64>().unwrap_or(0),
                                };
                                use std::fmt::Write;
                                let _ = write!(&mut out, "{n:o}");
                            }
                            'x' => {
                                let n = match raw {
                                    ValueRef::Integer(v) => *v,
                                    ValueRef::Real(r) => *r as i64,
                                    _ => value_ref_to_string(*raw).trim().parse::<i64>().unwrap_or(0),
                                };
                                use std::fmt::Write;
                                let _ = write!(&mut out, "{n:x}");
                            }
                            'X' => {
                                let n = match raw {
                                    ValueRef::Integer(v) => *v,
                                    ValueRef::Real(r) => *r as i64,
                                    _ => value_ref_to_string(*raw).trim().parse::<i64>().unwrap_or(0),
                                };
                                use std::fmt::Write;
                                let _ = write!(&mut out, "{n:X}");
                            }
                            _ => out.push_str(&value_ref_to_string(*raw)),
                        }
                    }
                }
                i = j + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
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

#[derive(Debug, Clone)]
enum LikeToken {
    Percent,
    AnyChar,
    Literal(char),
    CharClass { negated: bool, ranges: Vec<(char, char)> },
}

fn compile_tsql_pattern(pat: &str, escape: Option<char>) -> Vec<LikeToken> {
    let chars: Vec<char> = pat.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if Some(ch) == escape {
            if i + 1 < chars.len() {
                out.push(LikeToken::Literal(chars[i + 1].to_ascii_lowercase()));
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

fn match_like_tokens(text: &[char], pat: &[LikeToken], cs: bool) -> bool {
    let n = text.len();
    let m = pat.len();
    let mut dp = vec![false; m + 1];
    dp[0] = true;
    for j in 0..m {
        if matches!(pat[j], LikeToken::Percent) {
            dp[j + 1] = dp[j];
        }
    }
    for &tc in text {
        let tl = if cs { tc } else { tc.to_ascii_lowercase() };
        let mut next = vec![false; m + 1];
        for j in 0..m {
            match &pat[j] {
                LikeToken::Percent => {
                    next[j + 1] = dp[j + 1] || next[j];
                }
                LikeToken::AnyChar => {
                    next[j + 1] = dp[j];
                }
                LikeToken::Literal(c) => {
                    let pc = if cs { *c } else { c.to_ascii_lowercase() };
                    if tl == pc {
                        next[j + 1] = dp[j];
                    }
                }
                LikeToken::CharClass { negated, ranges } => {
                    let hit = ranges.iter().any(|&(lo, hi)| {
                        let a = if cs { lo } else { lo.to_ascii_lowercase() };
                        let b = if cs { hi } else { hi.to_ascii_lowercase() };
                        tl >= a && tl <= b
                    });
                    if (hit && !negated) || (!hit && *negated) {
                        next[j + 1] = dp[j];
                    }
                }
            }
        }
        dp = next;
        let _ = n;
    }
    dp[m]
}

pub(super) fn tsql_like_matches(text: &str, pat: &str, escape: Option<char>, cs: bool) -> bool {
    let t: Vec<char> = text.chars().collect();
    let tokens = compile_tsql_pattern(pat, escape);
    match_like_tokens(&t, &tokens, cs)
}

pub(super) fn tsql_patindex_pos(pat: &str, text: &str) -> i64 {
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
            if match_like_tokens(&t[start..], core, false) {
                return (start + 1) as i64;
            }
        } else {
            for end in start..=t.len() {
                if match_like_tokens(&t[start..end], core, false) {
                    return (start + 1) as i64;
                }
            }
        }
    }
    0
}

pub(super) fn replace_ci(haystack: &str, from: &str, to: &str) -> String {
    if from.is_empty() {
        return haystack.to_string();
    }
    let h_chars: Vec<char> = haystack.chars().collect();
    let f_chars: Vec<char> = from.chars().map(|c| c.to_ascii_lowercase()).collect();
    let flen = f_chars.len();
    let mut out = String::with_capacity(haystack.len());
    let mut i = 0;
    while i < h_chars.len() {
        if i + flen <= h_chars.len()
            && h_chars[i..i + flen]
                .iter()
                .zip(f_chars.iter())
                .all(|(hc, fc)| hc.to_ascii_lowercase() == *fc)
        {
            out.push_str(to);
            i += flen;
        } else {
            out.push(h_chars[i]);
            i += 1;
        }
    }
    out
}

pub(super) fn round_f64(f: f64, digits: i64, trunc: bool) -> f64 {
    let scale = 10_f64.powi(digits as i32);
    if !scale.is_finite() || scale == 0.0 {
        return if digits < 0 { 0.0 } else { f };
    }
    if trunc {
        (f * scale).trunc() / scale
    } else {
        let shifted = f * scale;
        let rounded = if shifted >= 0.0 {
            (shifted + 0.5).floor()
        } else {
            (shifted - 0.5).ceil()
        };
        rounded / scale
    }
}

pub(super) fn eval_greatest_or_least(
    ctx: &rusqlite::functions::Context<'_>,
    want_max: bool,
) -> rusqlite::Result<Value> {
    if ctx.is_empty() {
        return Ok(Value::Null);
    }
    let mut non_null: Vec<Value> = Vec::with_capacity(ctx.len());
    for i in 0..ctx.len() {
        let v = ctx.get_raw(i);
        if !matches!(v, ValueRef::Null) {
            non_null.push(value_ref_to_owned(v));
        }
    }
    if non_null.is_empty() {
        return Ok(Value::Null);
    }
    let all_int = non_null.iter().all(|v| matches!(v, Value::Integer(_)));
    if all_int {
        let mut best = match non_null[0] {
            Value::Integer(x) => x,
            _ => unreachable!(),
        };
        for v in &non_null[1..] {
            if let Value::Integer(x) = v
                && ((want_max && *x > best) || (!want_max && *x < best))
            {
                best = *x;
            }
        }
        return Ok(Value::Integer(best));
    }
    let all_num = non_null.iter().all(|v| match v {
        Value::Integer(_) | Value::Real(_) => true,
        Value::Text(s) => SqlDecimal::parse(s).is_ok(),
        _ => false,
    });
    if all_num {
        let as_dec = |v: &Value| -> SqlDecimal {
            match v {
                Value::Integer(i) => SqlDecimal::from_i64(*i),
                Value::Real(f) => SqlDecimal::parse(&f.to_string()).unwrap_or(SqlDecimal::zero(0)),
                Value::Text(s) => SqlDecimal::parse(s).unwrap_or(SqlDecimal::zero(0)),
                _ => SqlDecimal::zero(0),
            }
        };
        let mut best_idx = 0usize;
        let mut best_dec = as_dec(&non_null[0]);
        for (idx, v) in non_null.iter().enumerate().skip(1) {
            let d = as_dec(v);
            if (want_max && d > best_dec) || (!want_max && d < best_dec) {
                best_dec = d;
                best_idx = idx;
            }
        }
        return Ok(non_null.swap_remove(best_idx));
    }
    let as_str = |v: &Value| -> String {
        match v {
            Value::Text(s) => s.clone(),
            Value::Integer(i) => i.to_string(),
            Value::Real(f) => f.to_string(),
            _ => String::new(),
        }
    };
    let mut best_idx = 0usize;
    let mut best_str = as_str(&non_null[0]);
    for (idx, v) in non_null.iter().enumerate().skip(1) {
        let cur = as_str(v);
        let ord = compare_ci_as(&cur, &best_str);
        if (want_max && ord.is_gt()) || (!want_max && ord.is_lt()) {
            best_str = cur;
            best_idx = idx;
        }
    }
    Ok(non_null.swap_remove(best_idx))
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

pub(super) fn format_numeric_dotnet(val: ValueRef<'_>, val_s: &str, fmt: &str) -> Option<String> {
    let f = match val {
        ValueRef::Integer(i) => i as f64,
        ValueRef::Real(r) => r,
        ValueRef::Text(_) => val_s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    let ft = fmt.trim();
    if ft.is_empty() {
        return None;
    }
    let up = ft.to_ascii_uppercase();
    let kind = up.as_bytes()[0] as char;
    let prec_opt: Option<usize> = if up.len() == 1 {
        None
    } else {
        up[1..].parse::<usize>().ok()
    };
    if matches!(kind, 'N' | 'F' | 'C' | 'D') && (up.len() == 1 || prec_opt.is_some()) {
        return match kind {
            'N' => {
                let p = prec_opt.unwrap_or(2);
                Some(add_thousands_commas(&format!("{f:.p$}")))
            }
            'F' => {
                let p = prec_opt.unwrap_or(2);
                Some(format!("{f:.p$}"))
            }
            'C' => {
                let p = prec_opt.unwrap_or(2);
                if f < 0.0 {
                    Some(format!("-${}", add_thousands_commas(&format!("{:.p$}", f.abs()))))
                } else {
                    Some(format!("${}", add_thousands_commas(&format!("{f:.p$}"))))
                }
            }
            'D' => {
                let w = prec_opt.unwrap_or(1);
                let i = f.round() as i64;
                if i < 0 {
                    Some(format!("-{:0>w$}", i.unsigned_abs()))
                } else {
                    Some(format!("{i:0>w$}"))
                }
            }
            _ => None,
        };
    }
    if ft.bytes().all(|b| b == b'0') {
        let w = ft.len();
        let i = f.round() as i64;
        if i < 0 {
            return Some(format!("-{:0>w$}", i.unsigned_abs()));
        }
        return Some(format!("{i:0>w$}"));
    }
    if ft.chars().all(|c| matches!(c, '0' | '#' | ',' | '.')) && (ft.contains('0') || ft.contains('#')) {
        let (int_pat, dec_places) = match ft.split_once('.') {
            Some((ip, fp)) => (ip, fp.len()),
            None => (ft, 0),
        };
        let raw = format!("{f:.dec_places$}");
        return Some(if int_pat.contains(',') {
            add_thousands_commas(&raw)
        } else {
            raw
        });
    }
    None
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

pub(super) fn compute_soundex(s: &str) -> String {
    let mut chars = s.chars().filter(|c| c.is_ascii_alphabetic());
    let Some(first) = chars.next() else {
        return "0000".into();
    };
    let mut out = String::with_capacity(4);
    out.push(first.to_ascii_uppercase());
    let mut prev = soundex_code_char(first);
    for c in s.chars().skip_while(|ch| !ch.is_ascii_alphabetic()).skip(1) {
        if !c.is_ascii_alphabetic() {
            prev = '0';
            continue;
        }
        let uc = c.to_ascii_uppercase();
        if matches!(uc, 'H' | 'W') {
            continue;
        }
        let code = soundex_code_char(uc);
        if code != '0' && code != prev {
            out.push(code);
            if out.len() == 4 {
                break;
            }
        }
        prev = code;
    }
    while out.len() < 4 {
        out.push('0');
    }
    out
}

