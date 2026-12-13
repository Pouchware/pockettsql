use std::collections::HashMap;
use std::sync::Arc;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Timelike, Utc};
use pockettsql_types::{
    SqlDecimal, SqlServerVersion, SqlType, SqlValue, compare_bin2, compare_ci_as, compare_cs_as,
    compare_turkish_ci_as, compare_turkish_cs_as, format_guid_upper, parse_guid_str,
    trim_trailing_spaces,
};
use parking_lot::RwLock;
use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Type, Value, ValueRef};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct SessionRuntimeInfo {
    pub db_name: String,
    pub login_name: String,
    pub session_context: HashMap<String, String>,
    pub server_version: SqlServerVersion,
    pub compat_level: i32,
}

impl Default for SessionRuntimeInfo {
    fn default() -> Self {
        Self {
            db_name: "master".into(),
            login_name: "sa".into(),
            session_context: HashMap::new(),
            server_version: SqlServerVersion::Sql2022,
            compat_level: 160,
        }
    }
}

impl SessionRuntimeInfo {
    pub fn new(db_name: impl Into<String>, login_name: impl Into<String>) -> Self {
        Self {
            db_name: db_name.into(),
            login_name: login_name.into(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct SequenceState {
    pub current: i64,
    pub increment: i64,
    pub min_val: i64,
    pub max_val: i64,
    pub cycle: bool,
    pub started: bool,
}

impl SequenceState {
    pub fn next_val(&mut self) -> Result<i64, String> {
        if !self.started {
            self.started = true;
            return Ok(self.current);
        }
        let next = self.current.checked_add(self.increment);
        let in_bounds = match next {
            Some(v) => v >= self.min_val && v <= self.max_val,
            None => false,
        };
        if in_bounds {
            self.current = next.unwrap();
            Ok(self.current)
        } else if self.cycle {
            self.current = if self.increment >= 0 {
                self.min_val
            } else {
                self.max_val
            };
            Ok(self.current)
        } else {
            Err("The sequence object has reached its minimum or maximum value.".into())
        }
    }
}

pub fn register_sqlite_extensions(
    conn: &Connection,
    runtime: Arc<RwLock<SessionRuntimeInfo>>,
) -> rusqlite::Result<()> {
    // 1. Collations
    conn.create_collation("SQL_Latin1_General_CP1_CI_AS", compare_ci_as)?;
    conn.create_collation("Latin1_General_CI_AS", compare_ci_as)?;
    conn.create_collation("Latin1_General_100_CI_AS_UTF8", compare_ci_as)?;
    conn.create_collation("DATABASE_DEFAULT", compare_ci_as)?;
    conn.create_collation("SQL_Latin1_General_CP1_CS_AS", compare_cs_as)?;
    conn.create_collation("Latin1_General_CS_AS", compare_cs_as)?;
    conn.create_collation("Latin1_General_BIN2", compare_bin2)?;
    conn.create_collation("Latin1_General_100_BIN2", compare_bin2)?;
    conn.create_collation("Turkish_CI_AS", compare_turkish_ci_as)?;
    conn.create_collation("Turkish_CS_AS", compare_turkish_cs_as)?;
    conn.create_collation("TSQL_DECIMAL", compare_decimal_collation)?;
    conn.create_collation("DateTimeOffset_UTC", |a, b| {
        match (
            crate::tz::parse_datetimeoffset_any(a),
            crate::tz::parse_datetimeoffset_any(b),
        ) {
            (Some((da, oa)), Some((db, ob))) => {
                let ua = da - chrono::Duration::minutes(oa as i64);
                let ub = db - chrono::Duration::minutes(ob as i64);
                ua.cmp(&ub)
            }
            _ => a.cmp(b),
        }
    })?;

    // 2. Date/Time functions
    conn.create_scalar_function(
        "tsql_getdate",
        0,
        FunctionFlags::SQLITE_UTF8,
        |_ctx| Ok(Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string()),
    )?;
    conn.create_scalar_function(
        "tsql_getutcdate",
        0,
        FunctionFlags::SQLITE_UTF8,
        |_ctx| Ok(Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string()),
    )?;
    conn.create_scalar_function(
        "tsql_sysdatetimeoffset",
        0,
        FunctionFlags::SQLITE_UTF8,
        |_ctx| Ok(Utc::now().format("%Y-%m-%d %H:%M:%S%.6f +00:00").to_string()),
    )?;
    conn.create_scalar_function("tsql_dateadd", 3, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let part: String = ctx.get(0)?;
        let n: i64 = ctx.get(1)?;
        let dt_val = ctx.get_raw(2);
        if matches!(dt_val, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(dt_val);
        let st = s.trim();
        let has_off = st.ends_with('Z')
            || st.ends_with('z')
            || (st.len() >= 6
                && (st[st.len() - 6..].starts_with('+') || st[st.len() - 6..].starts_with('-'))
                && st.as_bytes()[st.len() - 3] == b':');
        let date_only = !s.contains(':');
        let (dt, off) = crate::tz::parse_datetimeoffset_any(&s).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let out = apply_dateadd(&part, n, dt).ok_or_else(|| {
            tsql_udf_err(155, 15, 1, format!("'{part}' is not a recognized dateadd option."))
        })?;
        let p_low = part.trim().to_ascii_lowercase();
        let date_unit = matches!(
            p_low.as_str(),
            "year" | "yy" | "yyyy" | "quarter" | "qq" | "q" | "month" | "mm" | "m" | "day" | "dd" | "d" | "dayofyear" | "dy" | "y" | "week" | "wk" | "ww"
        );
        if has_off {
            Ok(Value::Text(crate::tz::format_datetimeoffset(out, off)))
        } else if date_only && date_unit {
            Ok(Value::Text(out.date().format("%Y-%m-%d").to_string()))
        } else {
            Ok(Value::Text(out.format("%Y-%m-%d %H:%M:%S%.3f").to_string()))
        }
    })?;
    conn.create_scalar_function("tsql_datediff", 3, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let part: String = ctx.get(0)?;
        let v1 = ctx.get_raw(1);
        let v2 = ctx.get_raw(2);
        if matches!(v1, ValueRef::Null) || matches!(v2, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let (d1, o1) = crate::tz::parse_datetimeoffset_any(&value_ref_to_string(v1)).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let (d2, o2) = crate::tz::parse_datetimeoffset_any(&value_ref_to_string(v2)).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let u1 = d1 - chrono::Duration::minutes(o1 as i64);
        let u2 = d2 - chrono::Duration::minutes(o2 as i64);
        let diff = apply_datediff(&part, u1, u2).ok_or_else(|| {
            tsql_udf_err(155, 15, 1, format!("'{part}' is not a recognized datediff option."))
        })?;
        Ok(Value::Integer(diff))
    })?;
    conn.create_scalar_function("tsql_datepart", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let part: String = ctx.get(0)?;
        let v = ctx.get_raw(1);
        if matches!(v, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(v);
        if matches!(part.trim().to_ascii_lowercase().as_str(), "tzoffset" | "tz") {
            let (_, off) = crate::tz::parse_datetimeoffset_any(&s).ok_or_else(|| {
                tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
            })?;
            return Ok(Value::Integer(off as i64));
        }
        let (dt, _) = crate::tz::parse_datetimeoffset_any(&s).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let val = apply_datepart(&part, dt).ok_or_else(|| {
            tsql_udf_err(155, 15, 1, format!("'{part}' is not a recognized datepart option."))
        })?;
        Ok(Value::Integer(val))
    })?;
    conn.create_scalar_function("tsql_datename", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let part: String = ctx.get(0)?;
        let v = ctx.get_raw(1);
        if matches!(v, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let dt = parse_datetime_any(&value_ref_to_string(v)).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let val = apply_datename(&part, dt).ok_or_else(|| {
            tsql_udf_err(155, 15, 1, format!("'{part}' is not a recognized datename option."))
        })?;
        Ok(Value::Text(val))
    })?;
    conn.create_scalar_function("tsql_datefromparts", 3, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) || matches!(ctx.get_raw(2), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let y: i32 = ctx.get(0)?;
        let m: u32 = ctx.get::<i64>(1)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type date, some of the arguments have values which are not valid.")
        })?;
        let d: u32 = ctx.get::<i64>(2)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type date, some of the arguments have values which are not valid.")
        })?;
        let dt = NaiveDate::from_ymd_opt(y, m, d).ok_or_else(|| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type date, some of the arguments have values which are not valid.")
        })?;
        Ok(Value::Text(dt.format("%Y-%m-%d").to_string()))
    })?;
    conn.create_scalar_function("tsql_timefromparts", 5, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        for i in 0..5 {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Ok(Value::Null);
            }
        }
        let h: u32 = ctx.get::<i64>(0)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type time, some of the arguments have values which are not valid.")
        })?;
        let m: u32 = ctx.get::<i64>(1)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type time, some of the arguments have values which are not valid.")
        })?;
        let s: u32 = ctx.get::<i64>(2)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type time, some of the arguments have values which are not valid.")
        })?;
        let frac: i64 = ctx.get(3)?;
        let prec: i64 = ctx.get(4)?;
        if h > 23 || m > 59 || s > 59 {
            return Err(tsql_udf_err(289, 16, 1, "Cannot construct data type time, some of the arguments have values which are not valid."));
        }
        if prec <= 0 {
            Ok(Value::Text(format!("{h:02}:{m:02}:{s:02}")))
        } else {
            let width = (prec as usize).min(7);
            let frac_str = format!("{frac:0>width$}");
            Ok(Value::Text(format!("{h:02}:{m:02}:{s:02}.{}", &frac_str[..width])))
        }
    })?;
    conn.create_scalar_function("tsql_datetime2fromparts", 8, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        for i in 0..8 {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Ok(Value::Null);
            }
        }
        let y: i32 = ctx.get(0)?;
        let mo: u32 = ctx.get::<i64>(1)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let d: u32 = ctx.get::<i64>(2)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let h: u32 = ctx.get::<i64>(3)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let mi: u32 = ctx.get::<i64>(4)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let s: u32 = ctx.get::<i64>(5)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let frac: i64 = ctx.get(6)?;
        let prec: i64 = ctx.get(7)?;
        let nd = NaiveDate::from_ymd_opt(y, mo, d).ok_or_else(|| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let nt = chrono::NaiveTime::from_hms_opt(h, mi, s).ok_or_else(|| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let dt = NaiveDateTime::new(nd, nt);
        if prec <= 0 {
            Ok(Value::Text(dt.format("%Y-%m-%d %H:%M:%S").to_string()))
        } else {
            let width = (prec as usize).min(7);
            let frac_str = format!("{frac:0>width$}");
            Ok(Value::Text(format!("{}.{}", dt.format("%Y-%m-%d %H:%M:%S"), &frac_str[..width])))
        }
    })?;
    conn.create_scalar_function("tsql_isdate", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Integer(0));
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        Ok(Value::Integer(if parse_datetime_any(&s).is_some() { 1 } else { 0 }))
    })?;
    conn.create_scalar_function("tsql_isnumeric", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Integer(0));
        }
        let s = value_ref_to_string(ctx.get_raw(0)).trim().to_string();
        if s.is_empty() {
            return Ok(Value::Integer(0));
        }
        let ok = s.parse::<f64>().is_ok() && !s.eq_ignore_ascii_case("nan") && !s.eq_ignore_ascii_case("inf") && !s.eq_ignore_ascii_case("-inf") && !s.eq_ignore_ascii_case("infinity");
        Ok(Value::Integer(if ok { 1 } else { 0 }))
    })?;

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
        Ok(Value::Integer(if tsql_like_matches(&s, &pat, esc) { 1 } else { 0 }))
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
        let code: i64 = ctx.get(0)?;
        if !(0..=255).contains(&code) {
            return Ok(Value::Null);
        }
        Ok(Value::Text(((code as u8) as char).to_string()))
    })?;
    conn.create_scalar_function("tsql_nchar", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let code: i64 = ctx.get(0)?;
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
    conn.create_scalar_function("tsql_convert", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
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
        match convert_value_with_style(&target, val, style) {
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
    conn.create_scalar_function("tsql_dec_div", 2, FunctionFlags::SQLITE_UTF8, |ctx| {
        dec_bin_op(ctx.get_raw(0), ctx.get_raw(1), |a, b| a.checked_div(b))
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

    conn.create_scalar_function("tsql_imod", 2, FunctionFlags::SQLITE_UTF8, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a: i64 = ctx.get(0)?;
        let b: i64 = ctx.get(1)?;
        if b == 0 {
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

    // 7. Runtime / Metadata Context Functions
    let rt_db = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_db_name", 0, FunctionFlags::SQLITE_UTF8, move |_ctx| {
        Ok(rt_db.read().db_name.clone())
    })?;
    let rt_login1 = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_original_login", 0, FunctionFlags::SQLITE_UTF8, move |_ctx| {
        Ok(rt_login1.read().login_name.clone())
    })?;
    let rt_login2 = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_suser_sname", 0, FunctionFlags::SQLITE_UTF8, move |_ctx| {
        Ok(rt_login2.read().login_name.clone())
    })?;
    let rt_sc = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_session_context", 1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let key = value_ref_to_string(ctx.get_raw(0));
        let guard = rt_sc.read();
        if let Some(val) = guard.session_context.get(&key) {
            Ok(Value::Text(val.clone()))
        } else {
            Ok(Value::Null)
        }
    })?;

    // 8. OBJECT_ID lookup against __sys_tables in the current connection
    // Note: in SQLite scalar functions we cannot directly query the same connection without a separate handle or DB,
    // so we handle OBJECT_ID via a correlated scalar subquery lowering in Binder when possible, and register a stub fallback here.
    conn.create_scalar_function("tsql_object_id", -1, FunctionFlags::SQLITE_UTF8, |_ctx| {
        Ok(Value::Null)
    })?;

    // 9. Exact integer division guard (omits DETERMINISTIC so SQLite doesn't hoist div-by-zero out of CASE/IIF)
    conn.create_scalar_function("tsql_idiv", 2, FunctionFlags::SQLITE_UTF8, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a: i64 = ctx.get(0)?;
        let b: i64 = ctx.get(1)?;
        if b == 0 {
            return Err(rusqlite::Error::UserFunctionError("TSQL_ERR_8134:Divide by zero error encountered.".into()));
        }
        Ok(Value::Integer(a / b))
    })?;

    // 10. JSON, FORMAT, ROWVERSION, STRING_SPLIT helpers
    conn.create_scalar_function("tsql_json_value", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let json_str = value_ref_to_string(ctx.get_raw(0));
        let path = value_ref_to_string(ctx.get_raw(1));
        let Ok(root) = serde_json::from_str::<serde_json::Value>(&json_str) else {
            return Ok(Value::Null);
        };
        let Some(target) = resolve_json_path(&root, &path) else {
            return Ok(Value::Null);
        };
        match target {
            serde_json::Value::Null => Ok(Value::Null),
            serde_json::Value::Bool(b) => Ok(Value::Text(if *b { "true" } else { "false" }.into())),
            serde_json::Value::Number(n) => Ok(Value::Text(n.to_string())),
            serde_json::Value::String(s) => Ok(Value::Text(s.clone())),
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => Ok(Value::Null),
        }
    })?;

    conn.create_scalar_function("tsql_json_query", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let json_str = value_ref_to_string(ctx.get_raw(0));
        let path = value_ref_to_string(ctx.get_raw(1));
        let Ok(root) = serde_json::from_str::<serde_json::Value>(&json_str) else {
            return Ok(Value::Null);
        };
        let Some(target) = resolve_json_path(&root, &path) else {
            return Ok(Value::Null);
        };
        match target {
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                Ok(Value::Text(target.to_string()))
            }
            _ => Ok(Value::Null),
        }
    })?;

    conn.create_scalar_function("tsql_isjson", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let valid = matches!(
            serde_json::from_str::<serde_json::Value>(&s),
            Ok(serde_json::Value::Object(_) | serde_json::Value::Array(_))
        );
        Ok(Value::Integer(if valid { 1 } else { 0 }))
    })?;

    conn.create_scalar_function("tsql_format", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let val = ctx.get_raw(0);
        let fmt = value_ref_to_string(ctx.get_raw(1));
        if let Some(dt) = parse_datetime_any(&value_ref_to_string(val)) {
            let chrono_fmt = fmt
                .replace("yyyy", "%Y")
                .replace("MM", "%m")
                .replace("dd", "%d")
                .replace("HH", "%H")
                .replace("mm", "%M")
                .replace("ss", "%S");
            return Ok(Value::Text(dt.format(&chrono_fmt).to_string()));
        }
        Ok(Value::Text(value_ref_to_string(val)))
    })?;

    conn.create_scalar_function("tsql_rowversion_bytes", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let v: i64 = ctx.get(0)?;
        Ok(Value::Blob((v as u64).to_be_bytes().to_vec()))
    })?;

    conn.create_scalar_function("tsql_split_json", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Text("[]".into()));
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let sep = value_ref_to_string(ctx.get_raw(1));
        let parts: Vec<serde_json::Value> = if sep.is_empty() {
            vec![serde_json::Value::String(s)]
        } else {
            s.split(&sep).map(|p| serde_json::Value::String(p.to_string())).collect()
        };
        Ok(Value::Text(serde_json::Value::Array(parts).to_string()))
    })?;

    conn.create_scalar_function("tsql_openjson_iter", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Text("[]".into()));
        }
        let json_str = value_ref_to_string(ctx.get_raw(0));
        let Ok(root) = serde_json::from_str::<serde_json::Value>(&json_str) else {
            return Ok(Value::Text("[]".into()));
        };
        let target = if ctx.len() >= 2 && !matches!(ctx.get_raw(1), ValueRef::Null) {
            let path = value_ref_to_string(ctx.get_raw(1));
            match resolve_json_path(&root, &path) {
                Some(v) => v,
                None => return Ok(Value::Text("[]".into())),
            }
        } else {
            &root
        };
        let out = match target {
            serde_json::Value::Array(_) => target.to_string(),
            serde_json::Value::Object(_) => serde_json::Value::Array(vec![target.clone()]).to_string(),
            _ => "[]".to_string(),
        };
        Ok(Value::Text(out))
    })?;

    conn.create_scalar_function("tsql_openjson_raw", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Text("[]".into()));
        }
        let json_str = value_ref_to_string(ctx.get_raw(0));
        let Ok(root) = serde_json::from_str::<serde_json::Value>(&json_str) else {
            return Ok(Value::Text("[]".into()));
        };
        let target = if ctx.len() >= 2 && !matches!(ctx.get_raw(1), ValueRef::Null) {
            let path = value_ref_to_string(ctx.get_raw(1));
            match resolve_json_path(&root, &path) {
                Some(v) => v,
                None => return Ok(Value::Text("[]".into())),
            }
        } else {
            &root
        };
        let out = match target {
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => target.to_string(),
            _ => "[]".to_string(),
        };
        Ok(Value::Text(out))
    })?;

    conn.create_scalar_function("tsql_eomonth", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let Some(dt) = parse_datetime_any(&s) else {
            return Err(rusqlite::Error::UserFunctionError(format!("Invalid date '{s}'").into()));
        };
        let offset = if ctx.len() >= 2 && !matches!(ctx.get_raw(1), ValueRef::Null) {
            ctx.get::<i64>(1).unwrap_or(0)
        } else {
            0
        };
        let shifted = apply_dateadd("month", offset, dt)
            .ok_or_else(|| rusqlite::Error::UserFunctionError("Date overflow in EOMONTH".into()))?;
        let d = shifted.date();
        let last_day = days_in_month(d.year(), d.month());
        let eo = NaiveDate::from_ymd_opt(d.year(), d.month(), last_day)
            .ok_or_else(|| rusqlite::Error::UserFunctionError("Invalid date in EOMONTH".into()))?;
        Ok(Value::Text(eo.format("%Y-%m-%d").to_string()))
    })?;

    conn.create_scalar_function("tsql_datetrunc", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let part = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        let s = value_ref_to_string(ctx.get_raw(1));
        let date_only = !s.contains(':');
        let Some(dt) = parse_datetime_any(&s) else {
            return Err(rusqlite::Error::UserFunctionError(format!("Invalid date '{s}'").into()));
        };
        let d = dt.date();
        let t = dt.time();
        let truncated = match part.as_str() {
            "year" | "yy" | "yyyy" => NaiveDate::from_ymd_opt(d.year(), 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap(),
            "quarter" | "qq" | "q" => {
                let qm = ((d.month() - 1) / 3) * 3 + 1;
                NaiveDate::from_ymd_opt(d.year(), qm, 1).unwrap().and_hms_opt(0, 0, 0).unwrap()
            }
            "month" | "mm" | "m" => NaiveDate::from_ymd_opt(d.year(), d.month(), 1).unwrap().and_hms_opt(0, 0, 0).unwrap(),
            "day" | "dd" | "d" => d.and_hms_opt(0, 0, 0).unwrap(),
            "hour" | "hh" => d.and_hms_opt(t.hour(), 0, 0).unwrap(),
            "minute" | "mi" | "n" => d.and_hms_opt(t.hour(), t.minute(), 0).unwrap(),
            "second" | "ss" | "s" => d.and_hms_opt(t.hour(), t.minute(), t.second()).unwrap(),
            _ => dt,
        };
        if date_only && matches!(part.as_str(), "year" | "yy" | "yyyy" | "quarter" | "qq" | "q" | "month" | "mm" | "m" | "day" | "dd" | "d") {
            Ok(Value::Text(truncated.date().format("%Y-%m-%d").to_string()))
        } else {
            Ok(Value::Text(truncated.format("%Y-%m-%d %H:%M:%S%.3f").to_string()))
        }
    })?;

    let rt_sp = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_serverproperty", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let ver = rt_sp.read().server_version;
        let prop = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        let val = match prop.as_str() {
            "productversion" => Value::Text(ver.product_version().into()),
            "productmajorversion" => Value::Text(ver.product_major_version().into()),
            "productminorversion" => Value::Text(ver.product_minor_version().into()),
            "productbuild" => Value::Text(ver.product_build().into()),
            "productlevel" => Value::Text(ver.product_level().into()),
            "edition" => Value::Text(ver.edition().into()),
            "engineedition" => Value::Integer(ver.engine_edition()),
            "servername" | "machinename" => Value::Text("pockettsql".into()),
            "instancename" => Value::Null,
            "collation" => Value::Text("SQL_Latin1_General_CP1_CI_AS".into()),
            "collationid" => Value::Integer(872_468_488),
            "comparisonstyle" => Value::Integer(196_609),
            "sqlsortorder" => Value::Integer(52),
            "isfulltextinstalled" => Value::Integer(0),
            "isintegratedsecurityonly" => Value::Integer(0),
            "ishadrenabled" => Value::Integer(0),
            "islocaldb" => Value::Integer(0),
            "buildclrversion" => Value::Text("v4.0.30319".into()),
            "resourceversion" => Value::Text(ver.resource_version().into()),
            _ => Value::Null,
        };
        Ok(val)
    })?;

    let rt_dbp = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_databasepropertyex", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let ver = rt_dbp.read().server_version;
        let prop = value_ref_to_string(ctx.get_raw(1)).trim().to_ascii_lowercase();
        let val = match prop.as_str() {
            "collation" => Value::Text("SQL_Latin1_General_CP1_CI_AS".into()),
            "status" => Value::Text("ONLINE".into()),
            "updateability" => Value::Text("READ_WRITE".into()),
            "useraccess" => Value::Text("MULTI_USER".into()),
            "recovery" => Value::Text("SIMPLE".into()),
            "isautoshrink" | "isautoclose" | "isansinullsenabled" | "isquotedidentifiersenabled" => Value::Integer(0),
            "isfulltextenabled" => Value::Integer(1),
            "version" => Value::Integer(ver.db_internal_version()),
            "sqlsortorder" => Value::Integer(52),
            _ => Value::Null,
        };
        Ok(val)
    })?;

    conn.create_scalar_function("tsql_checksum", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let mut h: u32 = 2_166_136_261;
        for i in 0..ctx.len() {
            match ctx.get_raw(i) {
                ValueRef::Null => h ^= 0x9E37_79B9,
                ValueRef::Integer(n) => {
                    for b in n.to_le_bytes() {
                        h = (h ^ b as u32).wrapping_mul(16_777_619);
                    }
                }
                ValueRef::Real(f) => {
                    for b in f.to_bits().to_le_bytes() {
                        h = (h ^ b as u32).wrapping_mul(16_777_619);
                    }
                }
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("").trim_end_matches(' ');
                    for ch in s.to_uppercase().as_bytes() {
                        h = (h ^ *ch as u32).wrapping_mul(16_777_619);
                    }
                }
                ValueRef::Blob(b) => {
                    for byte in b {
                        h = (h ^ *byte as u32).wrapping_mul(16_777_619);
                    }
                }
            }
        }
        Ok(Value::Integer((h as i32) as i64))
    })?;

    struct ChecksumAgg;
    impl rusqlite::functions::Aggregate<Option<i32>, Option<i64>> for ChecksumAgg {
        fn init(&self, _ctx: &mut rusqlite::functions::Context<'_>) -> rusqlite::Result<Option<i32>> {
            Ok(None)
        }
        fn step(&self, ctx: &mut rusqlite::functions::Context<'_>, acc: &mut Option<i32>) -> rusqlite::Result<()> {
            if let Ok(Some(v)) = ctx.get::<Option<i64>>(0) {
                let v32 = v as i32;
                *acc = Some(acc.unwrap_or(0) ^ v32);
            }
            Ok(())
        }
        fn finalize(&self, _ctx: &mut rusqlite::functions::Context<'_>, acc: Option<Option<i32>>) -> rusqlite::Result<Option<i64>> {
            Ok(Some(acc.flatten().unwrap_or(0) as i64))
        }
    }
    conn.create_aggregate_function(
        "tsql_checksum_agg",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        ChecksumAgg,
    )?;

    conn.create_scalar_function("tsql_type_name", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let Ok(Some(id)) = ctx.get::<Option<i64>>(0) else {
            return Ok(Value::Null);
        };
        let name = match id {
            34 => "image",
            35 => "text",
            36 => "uniqueidentifier",
            40 => "date",
            41 => "time",
            42 => "datetime2",
            43 => "datetimeoffset",
            48 => "tinyint",
            52 => "smallint",
            56 => "int",
            58 => "smalldatetime",
            59 => "real",
            60 => "money",
            61 => "datetime",
            62 => "float",
            99 => "ntext",
            104 => "bit",
            106 => "decimal",
            108 => "numeric",
            122 => "smallmoney",
            127 => "bigint",
            165 => "varbinary",
            167 => "varchar",
            173 => "binary",
            175 => "char",
            189 => "timestamp",
            231 => "nvarchar",
            239 => "nchar",
            241 => "xml",
            _ => return Ok(Value::Null),
        };
        Ok(Value::Text(name.into()))
    })?;

    conn.create_scalar_function("tsql_json_modify", 3, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let json_str = value_ref_to_string(ctx.get_raw(0));
        let path_raw = value_ref_to_string(ctx.get_raw(1));
        let new_val = match ctx.get_raw(2) {
            ValueRef::Null => None,
            ValueRef::Integer(i) => Some(serde_json::Value::Number(i.into())),
            ValueRef::Real(f) => Some(
                serde_json::Number::from_f64(f)
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::Null),
            ),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("");
                if (s.starts_with('{') && s.ends_with('}')) || (s.starts_with('[') && s.ends_with(']')) {
                    serde_json::from_str::<serde_json::Value>(s)
                        .ok()
                        .or_else(|| Some(serde_json::Value::String(s.to_string())))
                } else {
                    Some(serde_json::Value::String(s.to_string()))
                }
            }
            ValueRef::Blob(_) => Some(serde_json::Value::String(value_ref_to_string(ctx.get_raw(2)))),
        };
        let mut root = serde_json::from_str::<serde_json::Value>(&json_str).map_err(|_| {
            tsql_udf_err(13609, 16, 4, "JSON text is not properly formatted. Unexpected character is found.")
        })?;
        apply_json_modify(&mut root, &path_raw, new_val)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Text(root.to_string()))
    })?;

    conn.create_scalar_function("tsql_split_json_ord", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Text("[]".into()));
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let sep = value_ref_to_string(ctx.get_raw(1));
        let raw_parts: Vec<&str> = if sep.is_empty() {
            vec![s.as_str()]
        } else {
            s.split(&sep).collect()
        };
        let arr: Vec<serde_json::Value> = raw_parts
            .into_iter()
            .enumerate()
            .map(|(i, p)| serde_json::json!({ "value": p, "ordinal": (i + 1) as i64 }))
            .collect();
        Ok(Value::Text(serde_json::Value::Array(arr).to_string()))
    })?;

    conn.create_scalar_function("tsql_greatest", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        eval_greatest_or_least(ctx, true)
    })?;

    conn.create_scalar_function("tsql_least", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        eval_greatest_or_least(ctx, false)
    })?;

    conn.create_scalar_function("tsql_date_bucket", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 3 {
            return Err(rusqlite::Error::UserFunctionError("DATE_BUCKET requires at least 3 arguments.".into()));
        }
        if matches!(ctx.get_raw(1), ValueRef::Null) || matches!(ctx.get_raw(2), ValueRef::Null) {
            return Ok(Value::Null);
        }
        if ctx.len() >= 4 && matches!(ctx.get_raw(3), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let part = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        let num = match ctx.get_raw(1) {
            ValueRef::Integer(i) => i,
            other => value_ref_to_string(other).trim().parse::<i64>().unwrap_or(0),
        };
        if num <= 0 {
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_9834_16_1:Invalid parameter 2 specified for date_bucket.".into(),
            ));
        }
        let date_str = value_ref_to_string(ctx.get_raw(2));
        let date_only = !date_str.contains(':');
        let Some(dt) = parse_datetime_any(&date_str) else {
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string.".into(),
            ));
        };
        let (origin, origin_date_only) = if ctx.len() >= 4 {
            let os = value_ref_to_string(ctx.get_raw(3));
            let Some(odt) = parse_datetime_any(&os) else {
                return Err(rusqlite::Error::UserFunctionError(
                    "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string.".into(),
                ));
            };
            (odt, !os.contains(':'))
        } else {
            (
                NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
                true,
            )
        };
        let total_months = || {
            let mut m = (dt.year() as i64 - origin.year() as i64) * 12
                + (dt.month() as i64 - origin.month() as i64);
            if (dt.day(), dt.time()) < (origin.day(), origin.time()) {
                m -= 1;
            }
            m
        };
        let ms_diff = (dt - origin).num_milliseconds();
        let res = match part.as_str() {
            "year" | "yy" | "yyyy" => {
                let b = total_months().div_euclid(12 * num) * (12 * num);
                apply_dateadd("month", b, origin).unwrap_or(origin)
            }
            "quarter" | "qq" | "q" => {
                let b = total_months().div_euclid(3 * num) * (3 * num);
                apply_dateadd("month", b, origin).unwrap_or(origin)
            }
            "month" | "mm" | "m" => {
                let b = total_months().div_euclid(num) * num;
                apply_dateadd("month", b, origin).unwrap_or(origin)
            }
            "week" | "wk" | "ww" => {
                let mut d = (dt.date() - origin.date()).num_days();
                if dt.time() < origin.time() {
                    d -= 1;
                }
                let b = d.div_euclid(7 * num) * (7 * num);
                origin + Duration::days(b)
            }
            "day" | "dd" | "d" => {
                let mut d = (dt.date() - origin.date()).num_days();
                if dt.time() < origin.time() {
                    d -= 1;
                }
                let b = d.div_euclid(num) * num;
                origin + Duration::days(b)
            }
            "hour" | "hh" => {
                let u = ms_diff.div_euclid(3_600_000);
                origin + Duration::milliseconds(u.div_euclid(num) * num * 3_600_000)
            }
            "minute" | "mi" | "n" => {
                let u = ms_diff.div_euclid(60_000);
                origin + Duration::milliseconds(u.div_euclid(num) * num * 60_000)
            }
            "second" | "ss" | "s" => {
                let u = ms_diff.div_euclid(1_000);
                origin + Duration::milliseconds(u.div_euclid(num) * num * 1_000)
            }
            "millisecond" | "ms" => origin + Duration::milliseconds(ms_diff.div_euclid(num) * num),
            _ => {
                return Err(rusqlite::Error::UserFunctionError(
                    format!("TSQL_ERR_9810_16_10:The datepart {part} is not supported by date function date_bucket for data type date.").into(),
                ));
            }
        };
        if date_only && origin_date_only {
            Ok(Value::Text(res.date().format("%Y-%m-%d").to_string()))
        } else {
            Ok(Value::Text(res.format("%Y-%m-%d %H:%M:%S%.3f").to_string()))
        }
    })?;

    conn.create_scalar_function("tsql_json_path_exists", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let json_str = value_ref_to_string(ctx.get_raw(0));
        let path = value_ref_to_string(ctx.get_raw(1));
        let root = serde_json::from_str::<serde_json::Value>(&json_str).map_err(|_| {
            rusqlite::Error::UserFunctionError(
                "TSQL_ERR_13609_16_4:JSON text is not properly formatted. Unexpected character is found.".into(),
            )
        })?;
        Ok(Value::Integer(if resolve_json_path(&root, &path).is_some() { 1 } else { 0 }))
    })?;

    conn.create_scalar_function("tsql_json_object", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let absent_on_null = ctx.get::<i64>(0).unwrap_or(0) != 0;
        let mut map = serde_json::Map::new();
        let mut i = 1;
        while i + 1 < ctx.len() {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Err(rusqlite::Error::UserFunctionError(
                    "TSQL_ERR_13641_16_1:The key name in JSON_OBJECT cannot be NULL.".into(),
                ));
            }
            let key = value_ref_to_string(ctx.get_raw(i));
            let raw_val = ctx.get_raw(i + 1);
            if matches!(raw_val, ValueRef::Null) {
                if !absent_on_null {
                    map.insert(key, serde_json::Value::Null);
                }
            } else {
                map.insert(key, value_ref_to_serde_json(raw_val));
            }
            i += 2;
        }
        Ok(Value::Text(serde_json::Value::Object(map).to_string()))
    })?;

    conn.create_scalar_function("tsql_json_array", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let absent_on_null = ctx.get::<i64>(0).unwrap_or(1) != 0;
        let mut arr = Vec::new();
        for i in 1..ctx.len() {
            let raw_val = ctx.get_raw(i);
            if matches!(raw_val, ValueRef::Null) {
                if !absent_on_null {
                    arr.push(serde_json::Value::Null);
                }
            } else {
                arr.push(value_ref_to_serde_json(raw_val));
            }
        }
        Ok(Value::Text(serde_json::Value::Array(arr).to_string()))
    })?;

    // 11. SQL Server 2025 functions (CURRENT_DATE, REGEXP_*, JSON/VECTOR, JSON_*AGG)
    conn.create_scalar_function("tsql_current_date", 0, FunctionFlags::SQLITE_UTF8, |_ctx| {
        Ok(Value::Text(Utc::now().date_naive().format("%Y-%m-%d").to_string()))
    })?;

    conn.create_scalar_function("tsql_regexp_like", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let pat = value_ref_to_string(ctx.get_raw(1));
        let flags = if ctx.len() >= 3 && !matches!(ctx.get_raw(2), ValueRef::Null) {
            value_ref_to_string(ctx.get_raw(2))
        } else {
            "c".into()
        };
        let re = build_tsql_regex(&pat, &flags)?;
        Ok(Value::Integer(if re.is_match(&s) { 1 } else { 0 }))
    })?;

    conn.create_scalar_function("tsql_regexp_replace", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 3 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) || matches!(ctx.get_raw(2), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let pat = value_ref_to_string(ctx.get_raw(1));
        let repl = value_ref_to_string(ctx.get_raw(2));
        let start = if ctx.len() >= 4 && !matches!(ctx.get_raw(3), ValueRef::Null) {
            ctx.get::<i64>(3).unwrap_or(1)
        } else {
            1
        };
        let occurrence = if ctx.len() >= 5 && !matches!(ctx.get_raw(4), ValueRef::Null) {
            ctx.get::<i64>(4).unwrap_or(0)
        } else {
            0
        };
        let flags = if ctx.len() >= 6 && !matches!(ctx.get_raw(5), ValueRef::Null) {
            value_ref_to_string(ctx.get_raw(5))
        } else {
            "c".into()
        };
        let re = build_tsql_regex(&pat, &flags)?;
        let (byte_off, tail) = slice_from_1based(&s, start);
        let prefix = &s[..byte_off];
        if occurrence <= 0 {
            let replaced = re.replace_all(tail, repl.as_str());
            Ok(Value::Text(format!("{prefix}{replaced}")))
        } else {
            let target_idx = (occurrence - 1) as usize;
            let mut m_iter = re.captures_iter(tail);
            if let Some(caps) = m_iter.nth(target_idx) {
                let m = caps.get(0).unwrap();
                let mut exp = String::new();
                caps.expand(&repl, &mut exp);
                Ok(Value::Text(format!("{prefix}{}{}{}", &tail[..m.start()], exp, &tail[m.end()..])))
            } else {
                Ok(Value::Text(s))
            }
        }
    })?;

    conn.create_scalar_function("tsql_regexp_substr", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let pat = value_ref_to_string(ctx.get_raw(1));
        let start = if ctx.len() >= 3 && !matches!(ctx.get_raw(2), ValueRef::Null) { ctx.get::<i64>(2).unwrap_or(1) } else { 1 };
        let occurrence = if ctx.len() >= 4 && !matches!(ctx.get_raw(3), ValueRef::Null) { ctx.get::<i64>(3).unwrap_or(1) } else { 1 };
        let flags = if ctx.len() >= 5 && !matches!(ctx.get_raw(4), ValueRef::Null) { value_ref_to_string(ctx.get_raw(4)) } else { "c".into() };
        let group = if ctx.len() >= 6 && !matches!(ctx.get_raw(5), ValueRef::Null) { ctx.get::<i64>(5).unwrap_or(0).max(0) as usize } else { 0 };
        let re = build_tsql_regex(&pat, &flags)?;
        let (_off, tail) = slice_from_1based(&s, start);
        let idx = (occurrence.max(1) - 1) as usize;
        if let Some(caps) = re.captures_iter(tail).nth(idx)
            && let Some(m) = caps.get(group)
        {
            return Ok(Value::Text(m.as_str().to_string()));
        }
        Ok(Value::Null)
    })?;

    conn.create_scalar_function("tsql_regexp_instr", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let pat = value_ref_to_string(ctx.get_raw(1));
        let start = if ctx.len() >= 3 && !matches!(ctx.get_raw(2), ValueRef::Null) { ctx.get::<i64>(2).unwrap_or(1) } else { 1 };
        let occurrence = if ctx.len() >= 4 && !matches!(ctx.get_raw(3), ValueRef::Null) { ctx.get::<i64>(3).unwrap_or(1) } else { 1 };
        let return_opt = if ctx.len() >= 5 && !matches!(ctx.get_raw(4), ValueRef::Null) { ctx.get::<i64>(4).unwrap_or(0) } else { 0 };
        let flags = if ctx.len() >= 6 && !matches!(ctx.get_raw(5), ValueRef::Null) { value_ref_to_string(ctx.get_raw(5)) } else { "c".into() };
        let group = if ctx.len() >= 7 && !matches!(ctx.get_raw(6), ValueRef::Null) { ctx.get::<i64>(6).unwrap_or(0).max(0) as usize } else { 0 };
        let re = build_tsql_regex(&pat, &flags)?;
        let (byte_off, tail) = slice_from_1based(&s, start);
        let idx = (occurrence.max(1) - 1) as usize;
        if let Some(caps) = re.captures_iter(tail).nth(idx)
            && let Some(m) = caps.get(group)
        {
            let pos = if return_opt == 1 {
                s[..byte_off + m.end()].chars().count() as i64 + 1
            } else {
                s[..byte_off + m.start()].chars().count() as i64 + 1
            };
            return Ok(Value::Integer(pos));
        }
        Ok(Value::Integer(0))
    })?;

    conn.create_scalar_function("tsql_regexp_count", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let pat = value_ref_to_string(ctx.get_raw(1));
        let start = if ctx.len() >= 3 && !matches!(ctx.get_raw(2), ValueRef::Null) { ctx.get::<i64>(2).unwrap_or(1) } else { 1 };
        let flags = if ctx.len() >= 4 && !matches!(ctx.get_raw(3), ValueRef::Null) { value_ref_to_string(ctx.get_raw(3)) } else { "c".into() };
        let re = build_tsql_regex(&pat, &flags)?;
        let (_off, tail) = slice_from_1based(&s, start);
        Ok(Value::Integer(re.find_iter(tail).count() as i64))
    })?;

    conn.create_scalar_function("tsql_json_validate", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let val = serde_json::from_str::<serde_json::Value>(&s).map_err(|_| {
            rusqlite::Error::UserFunctionError(
                "TSQL_ERR_13609_16_4:JSON text is not properly formatted. Unexpected character is found.".into(),
            )
        })?;
        Ok(Value::Text(val.to_string()))
    })?;

    conn.create_scalar_function("tsql_vector_cast", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let dims = ctx.get::<i64>(1)? as usize;
        let v = parse_vector_f32(&s, Some(dims))?;
        Ok(Value::Text(serde_json::to_string(&v).unwrap_or_else(|_| "[]".into())))
    })?;

    conn.create_scalar_function("tsql_vector_distance", 3, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null)
            || matches!(ctx.get_raw(1), ValueRef::Null)
            || matches!(ctx.get_raw(2), ValueRef::Null)
        {
            return Ok(Value::Null);
        }
        let metric = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        let v1 = parse_vector_f32(&value_ref_to_string(ctx.get_raw(1)), None)?;
        let v2 = parse_vector_f32(&value_ref_to_string(ctx.get_raw(2)), Some(v1.len()))?;
        let d: f64 = match metric.as_str() {
            "cosine" => {
                let mut dot = 0.0_f64;
                let mut n1 = 0.0_f64;
                let mut n2 = 0.0_f64;
                for (a, b) in v1.iter().zip(v2.iter()) {
                    let (a, b) = (*a as f64, *b as f64);
                    dot += a * b;
                    n1 += a * a;
                    n2 += b * b;
                }
                let denom = n1.sqrt() * n2.sqrt();
                if denom == 0.0 { 1.0 } else { 1.0 - (dot / denom) }
            }
            "euclidean" => {
                let sum_sq: f64 = v1
                    .iter()
                    .zip(v2.iter())
                    .map(|(a, b)| {
                        let diff = (*a as f64) - (*b as f64);
                        diff * diff
                    })
                    .sum();
                sum_sq.sqrt()
            }
            "dot" => {
                let dot: f64 = v1.iter().zip(v2.iter()).map(|(a, b)| (*a as f64) * (*b as f64)).sum();
                -dot
            }
            _ => {
                return Err(rusqlite::Error::UserFunctionError(
                    format!("TSQL_ERR_42209_16_1:The distance metric '{metric}' is not valid.").into(),
                ));
            }
        };
        Ok(Value::Real(d))
    })?;

    conn.create_scalar_function("tsql_json_agg_pack_val", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let jv = value_ref_to_serde_json(ctx.get_raw(0));
        Ok(Value::Text(serde_json::to_string(&jv).unwrap_or_else(|_| "null".into())))
    })?;

    conn.create_scalar_function("tsql_json_agg_pack_kv", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_13641_16_1:The key name in JSON_OBJECTAGG cannot be NULL.".into(),
            ));
        }
        let k = value_ref_to_string(ctx.get_raw(0));
        let v = value_ref_to_serde_json(ctx.get_raw(1));
        Ok(Value::Text(serde_json::to_string(&(k, v)).unwrap_or_else(|_| r#"["",null]"#.into())))
    })?;

    conn.create_scalar_function("tsql_json_arrayagg_finalize", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let absent_on_null = ctx.get::<i64>(0).unwrap_or(1) != 0;
        if matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let packed = value_ref_to_string(ctx.get_raw(1));
        let mut arr = Vec::new();
        for line in packed.split('\n') {
            if line.is_empty() {
                continue;
            }
            let v = serde_json::from_str::<serde_json::Value>(line).unwrap_or(serde_json::Value::Null);
            if v.is_null() && absent_on_null {
                continue;
            }
            arr.push(v);
        }
        if arr.is_empty() && absent_on_null {
            return Ok(Value::Null);
        }
        Ok(Value::Text(serde_json::Value::Array(arr).to_string()))
    })?;

    conn.create_scalar_function("tsql_json_objectagg_finalize", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let absent_on_null = ctx.get::<i64>(0).unwrap_or(0) != 0;
        if matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let packed = value_ref_to_string(ctx.get_raw(1));
        let mut map = serde_json::Map::new();
        for line in packed.split('\n') {
            if line.is_empty() {
                continue;
            }
            if let Ok((k, v)) = serde_json::from_str::<(String, serde_json::Value)>(line) {
                if v.is_null() && absent_on_null {
                    continue;
                }
                map.insert(k, v);
            }
        }
        if map.is_empty() && absent_on_null {
            return Ok(Value::Null);
        }
        Ok(Value::Text(serde_json::Value::Object(map).to_string()))
    })?;

    crate::fts::register_fts_udfs(conn)?;
    crate::xml::register_xml_udfs(conn)?;
    crate::hierarchy::register_hierarchy_udfs(conn)?;
    crate::spatial::register_spatial_udfs(conn)?;
    crate::spatial::register_spatial_ops_udfs(conn)?;
    crate::tz::register_timezone_udfs(conn)?;
    register_variant_udfs(conn)?;
    register_ddm_udf(conn)?;
    crate::cdc_ct::register_ct_cdc_functions(conn)?;

    Ok(())
}

fn register_ddm_udf(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "tsql_mask_value",
        3,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let v_raw = ctx.get_raw(0);
            if matches!(v_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let mask_fn: String = ctx.get(1)?;
            let type_spec: String = ctx.get(2)?;
            let m_trim = mask_fn.trim();
            let m_low = m_trim.to_ascii_lowercase();

            if m_low.starts_with("default") {
                let ty_low = type_spec.to_ascii_lowercase();
                if ty_low.starts_with("int")
                    || ty_low.starts_with("bigint")
                    || ty_low.starts_with("smallint")
                    || ty_low.starts_with("tinyint")
                    || ty_low == "bit"
                {
                    return Ok(Value::Integer(0));
                }
                if ty_low.starts_with("float") || ty_low == "real" {
                    return Ok(Value::Real(0.0));
                }
                if ty_low.starts_with("decimal") || ty_low.starts_with("numeric") || ty_low == "money" {
                    return Ok(Value::Text("0".into()));
                }
                if ty_low.starts_with("date") {
                    return Ok(Value::Text("1900-01-01 00:00:00.000".into()));
                }
                return Ok(Value::Text("xxxx".into()));
            }

            if m_low.starts_with("email") {
                let s = value_ref_to_string(v_raw);
                let first = s.chars().next().unwrap_or('a');
                return Ok(Value::Text(format!("{first}XXX@XXXX.com")));
            }

            if let Some(inner) = m_trim
                .strip_prefix("partial(")
                .or_else(|| m_trim.strip_prefix("PARTIAL("))
                .and_then(|r| r.strip_suffix(')'))
            {
                let parts: Vec<&str> = inner.split(',').collect();
                if parts.len() >= 3 {
                    let p: usize = parts[0].trim().parse().unwrap_or(0);
                    let pad = parts[1].trim().trim_matches('"').trim_matches('\'');
                    let suf_n: usize = parts[2].trim().parse().unwrap_or(0);
                    let s = value_ref_to_string(v_raw);
                    let chars: Vec<char> = s.chars().collect();
                    let pre: String = chars.iter().take(p).collect();
                    let suf: String = if suf_n > 0 && chars.len() > p + suf_n {
                        chars[chars.len() - suf_n..].iter().collect()
                    } else {
                        String::new()
                    };
                    return Ok(Value::Text(format!("{pre}{pad}{suf}")));
                }
            }

            if let Some(inner) = m_trim
                .strip_prefix("random(")
                .or_else(|| m_trim.strip_prefix("RANDOM("))
                .and_then(|r| r.strip_suffix(')'))
                && let Some((a, b)) = inner.split_once(',')
            {
                let lo: i64 = a.trim().parse().unwrap_or(0);
                let hi: i64 = b.trim().parse().unwrap_or(lo + 100);
                let span = (hi - lo).max(1);
                let seed = value_ref_to_string(v_raw)
                    .bytes()
                    .fold(17i64, |acc, c| acc.wrapping_mul(31).wrapping_add(c as i64));
                return Ok(Value::Integer(lo + seed.rem_euclid(span)));
            }

            Ok(Value::Text("xxxx".into()))
        },
    )
}

fn register_variant_udfs(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "tsql_variant_pack",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let raw = ctx.get_raw(1);
            if matches!(raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            if let ValueRef::Text(t) = raw {
                let s = String::from_utf8_lossy(t);
                if SqlValue::decode_variant_json(&s).is_some() {
                    return Ok(Value::Text(s.into_owned()));
                }
            }
            let spec = value_ref_to_string(ctx.get_raw(0));
            let base_ty = SqlType::deserialize_spec(&spec).unwrap_or_else(|| match raw {
                ValueRef::Integer(_) => SqlType::Int,
                ValueRef::Real(_) => SqlType::Float,
                ValueRef::Blob(b) => SqlType::VarBinary(Some(b.len().clamp(1, 8000) as u16)),
                _ => SqlType::NVarChar(Some(4000)),
            });
            let inner = match raw {
                ValueRef::Integer(i) => match base_ty {
                    SqlType::Bit => SqlValue::Bit(i != 0),
                    SqlType::TinyInt => SqlValue::TinyInt(i as u8),
                    SqlType::SmallInt => SqlValue::SmallInt(i as i16),
                    SqlType::BigInt => SqlValue::BigInt(i),
                    _ => SqlValue::Int(i as i32),
                },
                ValueRef::Real(f) => match base_ty {
                    SqlType::Real => SqlValue::Real(f as f32),
                    _ => SqlValue::Float(f),
                },
                ValueRef::Text(t) => {
                    let s = String::from_utf8_lossy(t).into_owned();
                    match base_ty {
                        SqlType::Decimal { scale, .. } => SqlDecimal::parse(&s)
                            .and_then(|d| d.rescale(scale))
                            .map(SqlValue::Decimal)
                            .unwrap_or(SqlValue::String(s)),
                        SqlType::Money => SqlDecimal::parse(&s)
                            .and_then(|d| d.rescale(4))
                            .map(SqlValue::Decimal)
                            .unwrap_or(SqlValue::String(s)),
                        _ => SqlValue::String(s),
                    }
                }
                ValueRef::Blob(b) => SqlValue::Binary(b.to_vec()),
                ValueRef::Null => SqlValue::Null,
            };
            Ok(Value::Text(SqlValue::encode_variant_json(&base_ty, &inner)))
        },
    )?;

    conn.create_scalar_function(
        "tsql_variant_property",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let v_raw = ctx.get_raw(0);
            let prop_raw = ctx.get_raw(1);
            if matches!(v_raw, ValueRef::Null) || matches!(prop_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let prop = value_ref_to_string(prop_raw).to_ascii_uppercase();
            let (bt, val) = match v_raw {
                ValueRef::Text(t) => {
                    let s = String::from_utf8_lossy(t);
                    SqlValue::decode_variant_json(&s).unwrap_or_else(|| {
                        (
                            SqlType::NVarChar(Some(s.chars().count().clamp(1, 4000) as u16)),
                            SqlValue::String(s.into_owned()),
                        )
                    })
                }
                ValueRef::Integer(i) => (SqlType::Int, SqlValue::Int(i as i32)),
                ValueRef::Real(f) => (SqlType::Float, SqlValue::Float(f)),
                ValueRef::Blob(b) => (
                    SqlType::VarBinary(Some(b.len().clamp(1, 8000) as u16)),
                    SqlValue::Binary(b.to_vec()),
                ),
                ValueRef::Null => return Ok(Value::Null),
            };
            let out = match prop.as_str() {
                "BASETYPE" => Value::Text(bt.sql_server_name().to_string()),
                "PRECISION" => Value::Integer(match bt {
                    SqlType::Bit => 1,
                    SqlType::TinyInt => 3,
                    SqlType::SmallInt => 5,
                    SqlType::Int => 10,
                    SqlType::BigInt => 19,
                    SqlType::Real => 24,
                    SqlType::Float => 53,
                    SqlType::Decimal { precision, .. } => precision as i64,
                    SqlType::Money => 19,
                    SqlType::Date => 10,
                    SqlType::Time(_) => 16,
                    SqlType::DateTime => 23,
                    SqlType::DateTime2(_) => 27,
                    SqlType::DateTimeOffset(_) => 34,
                    _ => 0,
                }),
                "SCALE" => Value::Integer(match bt {
                    SqlType::Decimal { scale, .. } => scale as i64,
                    SqlType::Money => 4,
                    SqlType::Time(s) | SqlType::DateTime2(s) | SqlType::DateTimeOffset(s) => s as i64,
                    SqlType::DateTime => 3,
                    _ => 0,
                }),
                "MAXLENGTH" => Value::Integer(bt.max_length_bytes() as i64),
                "TOTALBYTES" => Value::Integer(2 + val.to_display_string().len() as i64),
                "COLLATION" => {
                    if bt.is_string() {
                        Value::Text("SQL_Latin1_General_CP1_CI_AS".into())
                    } else {
                        Value::Null
                    }
                }
                _ => Value::Null,
            };
            Ok(out)
        },
    )?;

    conn.create_scalar_function(
        "tsql_variant_unwrap",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let v_raw = ctx.get_raw(0);
            match v_raw {
                ValueRef::Null => Ok(Value::Null),
                ValueRef::Integer(i) => Ok(Value::Integer(i)),
                ValueRef::Real(f) => Ok(Value::Real(f)),
                ValueRef::Blob(b) => Ok(Value::Blob(b.to_vec())),
                ValueRef::Text(t) => {
                    let s = String::from_utf8_lossy(t);
                    if let Some((bt, inner)) = SqlValue::decode_variant_json(&s) {
                        Ok(match inner {
                            SqlValue::Null => Value::Null,
                            SqlValue::Bit(b) => Value::Integer(if b { 1 } else { 0 }),
                            SqlValue::TinyInt(v) => Value::Integer(v as i64),
                            SqlValue::SmallInt(v) => Value::Integer(v as i64),
                            SqlValue::Int(v) => Value::Integer(v as i64),
                            SqlValue::BigInt(v) => Value::Integer(v),
                            SqlValue::Real(f) => Value::Real(f as f64),
                            SqlValue::Float(f) => Value::Real(f),
                            SqlValue::Binary(b) => Value::Blob(b),
                            _ if matches!(bt, SqlType::Decimal { .. } | SqlType::Money) => {
                                Value::Text(inner.to_display_string())
                            }
                            _ => Value::Text(inner.to_display_string()),
                        })
                    } else {
                        Ok(Value::Text(s.into_owned()))
                    }
                }
            }
        },
    )?;

    Ok(())
}

fn apply_json_modify(
    root: &mut serde_json::Value,
    path_raw: &str,
    new_val: Option<serde_json::Value>,
) -> Result<(), String> {
    let trimmed = path_raw.trim();
    let (append_mode, strict_mode, path_only) = if let Some(rest) = trimmed.strip_prefix("append ").or_else(|| trimmed.strip_prefix("APPEND ")) {
        (true, false, rest.trim())
    } else if let Some(rest) = trimmed.strip_prefix("strict ").or_else(|| trimmed.strip_prefix("STRICT ")) {
        (false, true, rest.trim())
    } else {
        (false, false, trimmed)
    };
    let rest = path_only.strip_prefix('$').unwrap_or(path_only);
    if rest.is_empty() {
        if let Some(v) = new_val {
            if append_mode {
                if let serde_json::Value::Array(arr) = root {
                    arr.push(v);
                }
            } else {
                *root = v;
            }
        }
        return Ok(());
    }

    #[derive(Debug)]
    enum Seg {
        Key(String),
        Idx(usize),
    }
    let mut segs = Vec::new();
    let mut chars = rest.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c == '.' {
            chars.next();
            let mut key = String::new();
            while let Some(&nc) = chars.peek() {
                if nc == '.' || nc == '[' {
                    break;
                }
                key.push(nc);
                chars.next();
            }
            segs.push(Seg::Key(key));
        } else if c == '[' {
            chars.next();
            let mut idx_s = String::new();
            while let Some(&nc) = chars.peek() {
                chars.next();
                if nc == ']' {
                    break;
                }
                idx_s.push(nc);
            }
            let idx: usize = idx_s.trim().parse().map_err(|_| "Invalid array index in JSON_MODIFY".to_string())?;
            segs.push(Seg::Idx(idx));
        } else {
            return Err(format!("Invalid JSON path '{path_raw}'"));
        }
    }
    if segs.is_empty() {
        return Ok(());
    }

    let mut cur = root;
    for seg in &segs[..segs.len() - 1] {
        cur = match seg {
            Seg::Key(k) => match cur {
                serde_json::Value::Object(map) => map.get_mut(k).ok_or_else(|| "Path missing in JSON_MODIFY".to_string())?,
                _ => return Ok(()),
            },
            Seg::Idx(i) => match cur {
                serde_json::Value::Array(arr) => arr.get_mut(*i).ok_or_else(|| "Index missing in JSON_MODIFY".to_string())?,
                _ => return Ok(()),
            },
        };
    }

    let last = segs.last().unwrap();
    if append_mode {
        if let Some(v) = new_val {
            let target = match last {
                Seg::Key(k) => cur.as_object_mut().and_then(|m| m.get_mut(k)),
                Seg::Idx(i) => cur.as_array_mut().and_then(|a| a.get_mut(*i)),
            };
            if let Some(serde_json::Value::Array(arr)) = target {
                arr.push(v);
            }
        }
        return Ok(());
    }

    match last {
        Seg::Key(k) => {
            let Some(map) = cur.as_object_mut() else {
                return Ok(());
            };
            match new_val {
                None => {
                    if strict_mode {
                        if map.contains_key(k) {
                            map.insert(k.clone(), serde_json::Value::Null);
                        } else {
                            return Err(format!("Strict path '{path_raw}' not found"));
                        }
                    } else {
                        map.remove(k);
                    }
                }
                Some(v) => {
                    if strict_mode && !map.contains_key(k) {
                        return Err(format!("Strict path '{path_raw}' not found"));
                    }
                    map.insert(k.clone(), v);
                }
            }
        }
        Seg::Idx(i) => {
            let Some(arr) = cur.as_array_mut() else {
                return Ok(());
            };
            if *i < arr.len() {
                arr[*i] = new_val.unwrap_or(serde_json::Value::Null);
            } else if strict_mode {
                return Err(format!("Strict index '{path_raw}' out of bounds"));
            }
        }
    }
    Ok(())
}

fn resolve_json_path<'a>(mut cur: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let trimmed = path.trim();
    let rest = trimmed.strip_prefix('$').unwrap_or(trimmed);
    if rest.is_empty() {
        return Some(cur);
    }
    let mut chars = rest.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c == '.' {
            chars.next();
            let mut key = String::new();
            while let Some(&nc) = chars.peek() {
                if nc == '.' || nc == '[' {
                    break;
                }
                key.push(nc);
                chars.next();
            }
            cur = cur.get(&key)?;
        } else if c == '[' {
            chars.next();
            let mut idx_str = String::new();
            while let Some(&nc) = chars.peek() {
                chars.next();
                if nc == ']' {
                    break;
                }
                idx_str.push(nc);
            }
            let idx: usize = idx_str.trim().parse().ok()?;
            cur = cur.get(idx)?;
        } else {
            return None;
        }
    }
    Some(cur)
}

fn compare_decimal_collation(a: &str, b: &str) -> std::cmp::Ordering {
    match (SqlDecimal::parse(a), SqlDecimal::parse(b)) {
        (Ok(da), Ok(db)) => da.cmp(&db),
        _ => a.cmp(b),
    }
}

fn value_ref_to_string(v: ValueRef<'_>) -> String {
    match v {
        ValueRef::Null => String::new(),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => f.to_string(),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        ValueRef::Blob(b) => {
            if b.len() == 16 {
                let arr: [u8; 16] = b.try_into().unwrap();
                format_guid_upper(&arr)
            } else {
                format!("0x{}", hex_bytes(b))
            }
        }
    }
}

fn hex_bytes(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for byte in b {
        use std::fmt::Write;
        let _ = write!(&mut s, "{byte:02X}");
    }
    s
}

fn value_ref_to_decimal(v: ValueRef<'_>) -> rusqlite::Result<SqlDecimal> {
    match v {
        ValueRef::Integer(i) => Ok(SqlDecimal::from_i64(i)),
        ValueRef::Real(f) => SqlDecimal::parse(&f.to_string())
            .map_err(|e| rusqlite::Error::UserFunctionError(e.message.into())),
        ValueRef::Text(t) => {
            let s = std::str::from_utf8(t).unwrap_or("");
            SqlDecimal::parse(s).map_err(|e| rusqlite::Error::UserFunctionError(e.message.into()))
        }
        _ => Err(rusqlite::Error::InvalidColumnType(0, "decimal".into(), Type::Text)),
    }
}

fn dec_bin_op<F>(v1: ValueRef<'_>, v2: ValueRef<'_>, f: F) -> rusqlite::Result<Value>
where
    F: FnOnce(SqlDecimal, SqlDecimal) -> Result<SqlDecimal, pockettsql_types::SqlError>,
{
    if matches!(v1, ValueRef::Null) || matches!(v2, ValueRef::Null) {
        return Ok(Value::Null);
    }
    let d1 = value_ref_to_decimal(v1)?;
    let d2 = value_ref_to_decimal(v2)?;
    let res = f(d1, d2).map_err(|e| {
        rusqlite::Error::UserFunctionError(format!("TSQL_ERR_{}:{}", e.number, e.message).into())
    })?;
    Ok(Value::Text(res.to_string()))
}

fn convert_value_with_style(target: &str, val: ValueRef<'_>, style: i64) -> Result<Value, String> {
    let upper = target.trim().to_ascii_uppercase();
    let base = upper.split('(').next().unwrap_or(&upper).trim();
    if matches!(base, "NVARCHAR" | "VARCHAR" | "NCHAR" | "CHAR") && style != 0 {
        let s = value_ref_to_string(val);
        let st = s.trim();
        let has_offset = st.ends_with('Z')
            || st.ends_with('z')
            || (st.len() >= 6
                && (st[st.len() - 6..].starts_with('+') || st[st.len() - 6..].starts_with('-'))
                && st.as_bytes()[st.len() - 3] == b':');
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
                20 | 120 => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
                21 | 121 => dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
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
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("").trim();
                    if let Ok(i) = s.parse::<i64>() {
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
                    "0" | "FALSE" => Ok(Value::Integer(0)),
                    _ => Err(format!(
                        "TSQL_ERR_245_16_1:Conversion failed when converting the nvarchar value '{s}' to data type bit."
                    )),
                }
            }
            _ => Err("TSQL_ERR_245_16_1:Conversion failed when converting value to data type bit.".into()),
        },
        "DECIMAL" | "NUMERIC" | "MONEY" => {
            let base_lower = if base == "MONEY" { "money" } else { "numeric" };
            let d = value_ref_to_decimal(val).map_err(|_| {
                format!("TSQL_ERR_8114_16_5:Error converting data type nvarchar to {base_lower}.")
            })?;
            let target_scale = if base == "MONEY" {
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
            Ok(Value::Text(out.to_string()))
        }
        "FLOAT" | "REAL" => {
            let base_lower = if base == "REAL" { "real" } else { "float" };
            match val {
                ValueRef::Integer(i) => Ok(Value::Real(i as f64)),
                ValueRef::Real(f) => Ok(Value::Real(f)),
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("").trim();
                    s.parse::<f64>().map(Value::Real).map_err(|_| {
                        format!(
                            "TSQL_ERR_8114_16_5:Error converting data type nvarchar to {base_lower}."
                        )
                    })
                }
                _ => Err(format!(
                    "TSQL_ERR_8114_16_5:Error converting data type to {base_lower}."
                )),
            }
        }
        "NVARCHAR" | "VARCHAR" | "NCHAR" | "CHAR" | "TEXT" | "NTEXT" => {
            Ok(Value::Text(value_ref_to_string(val)))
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
            let s = value_ref_to_string(val);
            let dt = parse_datetime_any(&s).ok_or_else(|| {
                "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string."
                    .to_string()
            })?;
            Ok(Value::Text(dt.date().format("%Y-%m-%d").to_string()))
        }
        "DATETIME" | "DATETIME2" => {
            let s = value_ref_to_string(val);
            let (dt, _) = crate::tz::parse_datetimeoffset_any(&s).ok_or_else(|| {
                "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string."
                    .to_string()
            })?;
            let scale_opt = upper
                .split('(')
                .nth(1)
                .and_then(|rest| rest.trim_end_matches(')').trim().parse::<u32>().ok());
            if base == "DATETIME2" && scale_opt == Some(0) {
                Ok(Value::Text(dt.format("%Y-%m-%d %H:%M:%S").to_string()))
            } else {
                Ok(Value::Text(dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string()))
            }
        }
        "DATETIMEOFFSET" => {
            let s = value_ref_to_string(val);
            let (dt, off) = crate::tz::parse_datetimeoffset_any(&s).ok_or_else(|| {
                "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string."
                    .to_string()
            })?;
            Ok(Value::Text(crate::tz::format_datetimeoffset(dt, off)))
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
        _ => Ok(Value::Text(value_ref_to_string(val))),
    }
}

fn build_tsql_regex(pattern: &str, flags: &str) -> rusqlite::Result<regex::Regex> {
    let mut b = regex::RegexBuilder::new(pattern);
    for ch in flags.chars() {
        match ch {
            'i' => {
                b.case_insensitive(true);
            }
            'c' => {
                b.case_insensitive(false);
            }
            'm' => {
                b.multi_line(true);
            }
            's' => {
                b.dot_matches_new_line(true);
            }
            _ => {}
        }
    }
    b.build().map_err(|e| {
        rusqlite::Error::UserFunctionError(
            format!("TSQL_ERR_10796_16_1:Invalid regular expression '{pattern}': {e}").into(),
        )
    })
}

fn slice_from_1based(s: &str, start: i64) -> (usize, &str) {
    let skip_chars = (start.max(1) - 1) as usize;
    let byte_off = s
        .char_indices()
        .nth(skip_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len());
    (byte_off, &s[byte_off..])
}

fn parse_vector_f32(s: &str, expected_dims: Option<usize>) -> rusqlite::Result<Vec<f32>> {
    let parsed = serde_json::from_str::<Vec<f32>>(s.trim()).map_err(|e| {
        rusqlite::Error::UserFunctionError(
            format!("TSQL_ERR_42202_16_1:JSON text is not a valid VECTOR array: {e}").into(),
        )
    })?;
    if let Some(dims) = expected_dims
        && parsed.len() != dims
    {
        return Err(rusqlite::Error::UserFunctionError(
            format!(
                "TSQL_ERR_42204_16_1:Vector dimensions {} do not match expected {dims}.",
                parsed.len()
            )
            .into(),
        ));
    }
    Ok(parsed)
}

pub fn parse_datetime_any(s: &str) -> Option<NaiveDateTime> {
    let t = s.trim();
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d",
        "%Y%m%d",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(t, fmt) {
            return Some(dt);
        }
        if let Ok(d) = NaiveDate::parse_from_str(t, fmt) {
            return d.and_hms_opt(0, 0, 0);
        }
    }
    None
}

fn apply_dateadd(part: &str, n: i64, dt: NaiveDateTime) -> Option<NaiveDateTime> {
    match part.trim().to_ascii_lowercase().as_str() {
        "year" | "yy" | "yyyy" => {
            let d = dt.date();
            let new_y = d.year() + n as i32;
            let new_d = NaiveDate::from_ymd_opt(new_y, d.month(), d.day().min(days_in_month(new_y, d.month())))?;
            Some(NaiveDateTime::new(new_d, dt.time()))
        }
        "quarter" | "qq" | "q" => apply_dateadd("month", n * 3, dt),
        "month" | "mm" | "m" => {
            let d = dt.date();
            let total_months = (d.year() as i64) * 12 + (d.month() as i64 - 1) + n;
            let new_y = total_months.div_euclid(12) as i32;
            let new_m = (total_months.rem_euclid(12) + 1) as u32;
            let new_d = NaiveDate::from_ymd_opt(new_y, new_m, d.day().min(days_in_month(new_y, new_m)))?;
            Some(NaiveDateTime::new(new_d, dt.time()))
        }
        "day" | "dd" | "d" | "dayofyear" | "dy" | "y" => Some(dt + Duration::days(n)),
        "week" | "wk" | "ww" => Some(dt + Duration::weeks(n)),
        "hour" | "hh" => Some(dt + Duration::hours(n)),
        "minute" | "mi" | "n" => Some(dt + Duration::minutes(n)),
        "second" | "ss" | "s" => Some(dt + Duration::seconds(n)),
        "millisecond" | "ms" => Some(dt + Duration::milliseconds(n)),
        _ => None,
    }
}

fn apply_datediff(part: &str, d1: NaiveDateTime, d2: NaiveDateTime) -> Option<i64> {
    match part.trim().to_ascii_lowercase().as_str() {
        "year" | "yy" | "yyyy" => Some((d2.year() - d1.year()) as i64),
        "quarter" | "qq" | "q" => {
            let q1 = d1.year() * 4 + (d1.month() as i32 - 1) / 3;
            let q2 = d2.year() * 4 + (d2.month() as i32 - 1) / 3;
            Some((q2 - q1) as i64)
        }
        "month" | "mm" | "m" => {
            Some(((d2.year() - d1.year()) * 12 + (d2.month() as i32 - d1.month() as i32)) as i64)
        }
        "week" | "wk" | "ww" => {
            let epoch = NaiveDate::from_ymd_opt(1970, 1, 4).unwrap(); // Sunday
            let w1 = (d1.date() - epoch).num_days().div_euclid(7);
            let w2 = (d2.date() - epoch).num_days().div_euclid(7);
            Some(w2 - w1)
        }
        "day" | "dd" | "d" => Some((d2.date() - d1.date()).num_days()),
        "hour" | "hh" => {
            let t1 = d1.date().and_hms_opt(d1.time().hour(), 0, 0).unwrap();
            let t2 = d2.date().and_hms_opt(d2.time().hour(), 0, 0).unwrap();
            Some((t2 - t1).num_hours())
        }
        "minute" | "mi" | "n" => {
            let t1 = d1.date().and_hms_opt(d1.time().hour(), d1.time().minute(), 0).unwrap();
            let t2 = d2.date().and_hms_opt(d2.time().hour(), d2.time().minute(), 0).unwrap();
            Some((t2 - t1).num_minutes())
        }
        "second" | "ss" | "s" => {
            let t1 = d1.date().and_hms_opt(d1.time().hour(), d1.time().minute(), d1.time().second()).unwrap();
            let t2 = d2.date().and_hms_opt(d2.time().hour(), d2.time().minute(), d2.time().second()).unwrap();
            Some((t2 - t1).num_seconds())
        }
        "millisecond" | "ms" => Some((d2 - d1).num_milliseconds()),
        _ => None,
    }
}

fn apply_datepart(part: &str, dt: NaiveDateTime) -> Option<i64> {
    match part.trim().to_ascii_lowercase().as_str() {
        "year" | "yy" | "yyyy" => Some(dt.year() as i64),
        "quarter" | "qq" | "q" => Some(((dt.month() - 1) / 3 + 1) as i64),
        "month" | "mm" | "m" => Some(dt.month() as i64),
        "day" | "dd" | "d" => Some(dt.day() as i64),
        "hour" | "hh" => Some(dt.hour() as i64),
        "minute" | "mi" | "n" => Some(dt.minute() as i64),
        "second" | "ss" | "s" => Some(dt.second() as i64),
        "dayofyear" | "dy" | "y" => Some(dt.ordinal() as i64),
        "weekday" | "dw" => Some(dt.weekday().number_from_sunday() as i64),
        _ => None,
    }
}

fn apply_datename(part: &str, dt: NaiveDateTime) -> Option<String> {
    match part.trim().to_ascii_lowercase().as_str() {
        "month" | "mm" | "m" => Some(
            match dt.month() {
                1 => "January",
                2 => "February",
                3 => "March",
                4 => "April",
                5 => "May",
                6 => "June",
                7 => "July",
                8 => "August",
                9 => "September",
                10 => "October",
                11 => "November",
                _ => "December",
            }
            .to_string(),
        ),
        "weekday" | "dw" => Some(
            match dt.weekday() {
                chrono::Weekday::Sun => "Sunday",
                chrono::Weekday::Mon => "Monday",
                chrono::Weekday::Tue => "Tuesday",
                chrono::Weekday::Wed => "Wednesday",
                chrono::Weekday::Thu => "Thursday",
                chrono::Weekday::Fri => "Friday",
                chrono::Weekday::Sat => "Saturday",
            }
            .to_string(),
        ),
        other => apply_datepart(other, dt).map(|v| v.to_string()),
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
            out.push(LikeToken::Literal(ch.to_ascii_lowercase()));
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
                            let a = inner[k].to_ascii_lowercase();
                            let b = inner[k + 2].to_ascii_lowercase();
                            ranges.push((a.min(b), a.max(b)));
                            k += 3;
                        } else {
                            let a = inner[k].to_ascii_lowercase();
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
                out.push(LikeToken::Literal(other.to_ascii_lowercase()));
                i += 1;
            }
        }
    }
    out
}

fn match_like_tokens(text: &[char], pat: &[LikeToken]) -> bool {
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
        let tl = tc.to_ascii_lowercase();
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
                    if tl == *c {
                        next[j + 1] = dp[j];
                    }
                }
                LikeToken::CharClass { negated, ranges } => {
                    let hit = ranges.iter().any(|&(lo, hi)| tl >= lo && tl <= hi);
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

fn tsql_like_matches(text: &str, pat: &str, escape: Option<char>) -> bool {
    let t: Vec<char> = text.chars().collect();
    let tokens = compile_tsql_pattern(pat, escape);
    match_like_tokens(&t, &tokens)
}

fn tsql_patindex_pos(pat: &str, text: &str) -> i64 {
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
            if match_like_tokens(&t[start..], core) {
                return (start + 1) as i64;
            }
        } else {
            for end in start..=t.len() {
                if match_like_tokens(&t[start..end], core) {
                    return (start + 1) as i64;
                }
            }
        }
    }
    0
}

fn replace_ci(haystack: &str, from: &str, to: &str) -> String {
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

fn round_f64(f: f64, digits: i64, trunc: bool) -> f64 {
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

fn get_f64_arg(v: ValueRef<'_>) -> rusqlite::Result<Option<f64>> {
    match v {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(i) => Ok(Some(i as f64)),
        ValueRef::Real(f) => Ok(Some(f)),
        ValueRef::Text(t) => {
            let s = std::str::from_utf8(t).unwrap_or("").trim();
            let f = s.parse::<f64>().map_err(|_| {
                rusqlite::Error::UserFunctionError(format!("Invalid float '{s}'").into())
            })?;
            Ok(Some(f))
        }
        _ => Ok(None),
    }
}

fn get_f64_pair(v1: ValueRef<'_>, v2: ValueRef<'_>) -> rusqlite::Result<Option<(f64, f64)>> {
    let Some(a) = get_f64_arg(v1)? else {
        return Ok(None);
    };
    let Some(b) = get_f64_arg(v2)? else {
        return Ok(None);
    };
    Ok(Some((a, b)))
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

fn value_ref_to_serde_json(v: ValueRef<'_>) -> serde_json::Value {
    match v {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(i) => serde_json::json!(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        ValueRef::Text(t) => serde_json::Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(_) => serde_json::Value::String(value_ref_to_string(v)),
    }
}

fn value_ref_to_owned(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::Integer(i),
        ValueRef::Real(f) => Value::Real(f),
        ValueRef::Text(t) => Value::Text(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::Blob(b.to_vec()),
    }
}

fn eval_greatest_or_least(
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

fn tsql_udf_err(
    number: i32,
    severity: u8,
    state: u8,
    msg: impl std::fmt::Display,
) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(format!("TSQL_ERR_{number}_{severity}_{state}:{msg}").into())
}
