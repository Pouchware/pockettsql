use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use pockettsql_types::{
    SqlDecimal, SqlServerVersion, SqlType, SqlValue, compare_bin2, compare_ci_ai, compare_ci_as,
    compare_cs_as, compare_turkish_ci_as, compare_turkish_cs_as, format_guid_upper, parse_guid_str,
    trim_trailing_spaces,
};
use parking_lot::RwLock;
use rusqlite::Connection;
use rusqlite::functions::{Aggregate, Context as FnContext, FunctionFlags, WindowAggregate};
use rusqlite::types::{Type, Value, ValueRef};
use sha2::{Digest, Sha256, Sha512};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct SessionRuntimeInfo {
    pub db_name: String,
    pub login_name: String,
    pub spid: u64,
    pub session_context: HashMap<String, String>,
    pub server_version: SqlServerVersion,
    pub compat_level: i32,
    pub datefirst: i32,
    pub dateformat: String,
    pub arithabort: bool,
    pub arithignore: bool,
    pub ansi_warnings: bool,
    pub context_info: Option<Vec<u8>>,
    pub last_catch_procedure: Option<String>,
    pub trigger_nestlevel: i32,
    pub trigger_stack: Vec<(i64, bool)>,
    pub trigger_updated_cols: Vec<(Vec<u8>, Vec<String>)>,
    pub host_id: String,
    pub proc_id: i64,
    pub cursor_rows: i64,
    pub textsize: i64,
    pub numeric_roundabort: bool,
    pub cursor_status: HashMap<(String, String), i32>,
    pub client_net_address: String,
    pub local_net_address: String,
    pub local_tcp_port: i32,
    pub current_tx_id: i64,
    pub ansi_nulls: bool,
    pub ansi_padding: bool,
    pub concat_null_yields_null: bool,
    pub quoted_identifier: bool,
    pub principals: Arc<RwLock<ServerPrincipalsSnapshot>>,
    pub app_locks: Option<Arc<crate::AppLockRegistry>>,
    pub eventdata_xml: Option<String>,
    pub open_symmetric_keys: HashMap<[u8; 16], [u8; 32]>,
    pub current_user_name: String,
    pub isolation_level: i32,
    pub lock_timeout_ms: i64,
    pub deadlock_priority: i8,
    pub row_count: i64,
    pub prev_error: i32,
    pub ansi_null_dflt_on: bool,
    pub ansi_defaults: bool,
    pub language: String,
    pub options_bitmask: i32,
}

#[derive(Debug, Clone)]
pub struct ServerPrincipalsSnapshot {
    pub roles: Vec<String>,
    pub memberships: Vec<(String, String)>,
    pub logins: Vec<(i32, String, Vec<u8>)>,
}

impl Default for ServerPrincipalsSnapshot {
    fn default() -> Self {
        Self {
            roles: vec![
                "public".into(),
                "sysadmin".into(),
                "securityadmin".into(),
                "serveradmin".into(),
                "setupadmin".into(),
                "processadmin".into(),
                "diskadmin".into(),
                "dbcreator".into(),
                "bulkadmin".into(),
            ],
            memberships: vec![("sysadmin".into(), "sa".into())],
            logins: vec![(1, "sa".into(), vec![0x01])],
        }
    }
}

impl Default for SessionRuntimeInfo {
    fn default() -> Self {
        Self {
            db_name: "master".into(),
            login_name: "sa".into(),
            spid: 51,
            session_context: HashMap::new(),
            server_version: SqlServerVersion::Sql2022,
            compat_level: 160,
            datefirst: 7,
            dateformat: "mdy".into(),
            arithabort: true,
            arithignore: false,
            ansi_warnings: true,
            context_info: None,
            last_catch_procedure: None,
            trigger_nestlevel: 0,
            trigger_stack: Vec::new(),
            trigger_updated_cols: Vec::new(),
            host_id: std::process::id().to_string(),
            proc_id: 0,
            cursor_rows: 0,
            textsize: 2_147_483_647,
            numeric_roundabort: false,
            cursor_status: HashMap::new(),
            client_net_address: "127.0.0.1".into(),
            local_net_address: "127.0.0.1".into(),
            local_tcp_port: 1433,
            current_tx_id: 100,
            ansi_nulls: true,
            ansi_padding: true,
            concat_null_yields_null: true,
            quoted_identifier: true,
            principals: Arc::new(RwLock::new(ServerPrincipalsSnapshot::default())),
            app_locks: None,
            eventdata_xml: None,
            open_symmetric_keys: HashMap::new(),
            current_user_name: "dbo".into(),
            isolation_level: 2,
            lock_timeout_ms: -1,
            deadlock_priority: 0,
            row_count: 0,
            prev_error: 0,
            ansi_null_dflt_on: true,
            ansi_defaults: false,
            language: "us_english".into(),
            options_bitmask: 8 | 16 | 32 | 64 | 256 | 1024 | 4096,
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
    conn.create_collation("SQL_Latin1_General_CP1_CI_AI", compare_ci_ai)?;
    conn.create_collation("Latin1_General_CI_AI", compare_ci_ai)?;
    conn.create_collation("Latin1_General_100_CI_AI", compare_ci_ai)?;
    conn.create_collation("Latin1_General_100_CI_AI_UTF8", compare_ci_ai)?;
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
    let rt_dateadd = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_dateadd", 3, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        let part: String = ctx.get(0)?;
        let n: i64 = ctx.get(1)?;
        let dt_val = ctx.get_raw(2);
        if matches!(dt_val, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let dfmt = rt_dateadd.read().dateformat.clone();
        let (dt, off, has_off, date_only) = parse_datetime_val_fmt(dt_val, &dfmt).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let p_low = part.trim().to_ascii_lowercase();
        if !matches!(
            p_low.as_str(),
            "year" | "yy" | "yyyy"
                | "quarter" | "qq" | "q"
                | "month" | "mm" | "m"
                | "day" | "dd" | "d" | "dayofyear" | "dy" | "y"
                | "week" | "wk" | "ww"
                | "hour" | "hh"
                | "minute" | "mi" | "n"
                | "second" | "ss" | "s"
                | "millisecond" | "ms"
                | "microsecond" | "mcs"
                | "nanosecond" | "ns"
        ) {
            return Err(tsql_udf_err(
                155,
                15,
                1,
                format!("'{part}' is not a recognized dateadd option."),
            ));
        }
        let out = apply_dateadd(&part, n, dt).ok_or_else(|| {
            tsql_udf_err(
                517,
                16,
                1,
                "Adding a value to a 'datetime' column caused an overflow.",
            )
        })?;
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
    let rt_datediff = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_datediff", 3, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        let part: String = ctx.get(0)?;
        let v1 = ctx.get_raw(1);
        let v2 = ctx.get_raw(2);
        if matches!(v1, ValueRef::Null) || matches!(v2, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let dfmt = rt_datediff.read().dateformat.clone();
        let (d1, o1, _, _) = parse_datetime_val_fmt(v1, &dfmt).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let (d2, o2, _, _) = parse_datetime_val_fmt(v2, &dfmt).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let u1 = d1 - chrono::Duration::minutes(o1 as i64);
        let u2 = d2 - chrono::Duration::minutes(o2 as i64);
        let diff = apply_datediff(&part, u1, u2).ok_or_else(|| {
            tsql_udf_err(155, 15, 1, format!("'{part}' is not a recognized datediff option."))
        })?;
        if diff < i32::MIN as i64 || diff > i32::MAX as i64 {
            return Err(tsql_udf_err(
                535,
                16,
                0,
                "The datediff function resulted in an overflow. The number of dateparts separating two date/time instances is too large. Try to use datediff with a less precise datepart.",
            ));
        }
        Ok(Value::Integer(diff))
    })?;
    let rt_datediff_big = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_datediff_big", 3, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        let part: String = ctx.get(0)?;
        let v1 = ctx.get_raw(1);
        let v2 = ctx.get_raw(2);
        if matches!(v1, ValueRef::Null) || matches!(v2, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let dfmt = rt_datediff_big.read().dateformat.clone();
        let (d1, o1, _, _) = parse_datetime_val_fmt(v1, &dfmt).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let (d2, o2, _, _) = parse_datetime_val_fmt(v2, &dfmt).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let u1 = d1 - chrono::Duration::minutes(o1 as i64);
        let u2 = d2 - chrono::Duration::minutes(o2 as i64);
        let diff = apply_datediff_big(&part, u1, u2).ok_or_else(|| {
            tsql_udf_err(155, 15, 1, format!("'{part}' is not a recognized datediff_big option."))
        })?;
        Ok(Value::Integer(diff))
    })?;
    let rt_dp = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_datepart", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        let part: String = ctx.get(0)?;
        let v = ctx.get_raw(1);
        if matches!(v, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let (datefirst, dfmt) = {
            let g = rt_dp.read();
            (g.datefirst, g.dateformat.clone())
        };
        let (dt, off, _, _) = parse_datetime_val_fmt(v, &dfmt).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let part_low = part.trim().to_ascii_lowercase();
        if matches!(part_low.as_str(), "tzoffset" | "tz") {
            return Ok(Value::Integer(off as i64));
        }
        if matches!(part_low.as_str(), "weekday" | "dw") {
            let iso = dt.weekday().number_from_monday() as i64;
            let df = (datefirst.clamp(1, 7)) as i64;
            return Ok(Value::Integer(((iso - df + 7) % 7) + 1));
        }
        let val = apply_datepart(&part, dt).ok_or_else(|| {
            tsql_udf_err(155, 15, 1, format!("'{part}' is not a recognized datepart option."))
        })?;
        Ok(Value::Integer(val))
    })?;
    let rt_dn = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_datename", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        let part: String = ctx.get(0)?;
        let v = ctx.get_raw(1);
        if matches!(v, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let dfmt = rt_dn.read().dateformat.clone();
        let (dt, _, _, _) = parse_datetime_val_fmt(v, &dfmt).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let val = apply_datename(&part, dt).ok_or_else(|| {
            tsql_udf_err(155, 15, 1, format!("'{part}' is not a recognized datename option."))
        })?;
        Ok(Value::Text(val))
    })?;
    conn.create_scalar_function("tsql_date_arith", 3, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let lhs = ctx.get_raw(0);
        let rhs = ctx.get_raw(1);
        if matches!(lhs, ValueRef::Null) || matches!(rhs, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let sign: i64 = ctx.get(2)?;
        let err = || tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.");
        let epoch_1900 = NaiveDate::from_ymd_opt(1900, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let out_str = |dt: NaiveDateTime, off: i16, has_off: bool| -> Value {
            if has_off {
                Value::Text(crate::tz::format_datetimeoffset(dt, off))
            } else {
                Value::Text(dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string())
            }
        };
        let as_num = |v: ValueRef<'_>| -> Option<f64> {
            match v {
                ValueRef::Integer(i) => Some(i as f64),
                ValueRef::Real(f) => Some(f),
                ValueRef::Text(t) => std::str::from_utf8(t).ok()?.trim().parse::<f64>().ok(),
                _ => None,
            }
        };
        if !matches!(lhs, ValueRef::Integer(_) | ValueRef::Real(_))
            && let Some((dt, off, has_off, _)) = parse_datetime_val(lhs)
        {
            if let Some(days) = as_num(rhs) {
                let ms_f = (days * 86_400_000.0).round();
                if !ms_f.is_finite() || ms_f < (i64::MIN as f64) || ms_f > (i64::MAX as f64) {
                    return Err(err());
                }
                let ms = (ms_f as i64).checked_mul(sign).ok_or_else(err)?;
                let delta = Duration::try_milliseconds(ms).ok_or_else(err)?;
                let res = dt.checked_add_signed(delta).ok_or_else(err)?;
                return Ok(out_str(res, off, has_off));
            }
            if let Some((dt2, _, _, _)) = parse_datetime_val(rhs) {
                let res = if sign < 0 {
                    let diff = dt - dt2;
                    epoch_1900.checked_add_signed(diff).ok_or_else(err)?
                } else {
                    let diff = dt2 - epoch_1900;
                    dt.checked_add_signed(diff).ok_or_else(err)?
                };
                return Ok(out_str(res, off, has_off));
            }
        }
        if sign >= 0
            && let Some(days) = as_num(lhs)
            && !matches!(rhs, ValueRef::Integer(_) | ValueRef::Real(_))
            && let Some((dt, off, has_off, _)) = parse_datetime_val(rhs)
        {
            let ms_f = (days * 86_400_000.0).round();
            if !ms_f.is_finite() || ms_f < (i64::MIN as f64) || ms_f > (i64::MAX as f64) {
                return Err(err());
            }
            let delta = Duration::try_milliseconds(ms_f as i64).ok_or_else(err)?;
            let res = dt.checked_add_signed(delta).ok_or_else(err)?;
            return Ok(out_str(res, off, has_off));
        }
        Err(err())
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
    conn.create_scalar_function("tsql_datetimefromparts", 7, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        for i in 0..7 {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Ok(Value::Null);
            }
        }
        let y: i32 = ctx.get(0)?;
        let mo: u32 = ctx.get::<i64>(1)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let d: u32 = ctx.get::<i64>(2)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let h: u32 = ctx.get::<i64>(3)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let mi: u32 = ctx.get::<i64>(4)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let s: u32 = ctx.get::<i64>(5)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let ms: i64 = ctx.get(6)?;
        if !(1753..=9999).contains(&y) || !(0..=999).contains(&ms) {
            return Err(tsql_udf_err(289, 16, 1, "Cannot construct data type datetime, some of the arguments have values which are not valid."));
        }
        let nd = NaiveDate::from_ymd_opt(y, mo, d).ok_or_else(|| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let nt = chrono::NaiveTime::from_hms_milli_opt(h, mi, s, ms as u32).ok_or_else(|| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let dt = NaiveDateTime::new(nd, nt);
        Ok(Value::Text(dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string()))
    })?;
    conn.create_scalar_function("tsql_smalldatetimefromparts", 5, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        for i in 0..5 {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Ok(Value::Null);
            }
        }
        let y: i32 = ctx.get(0)?;
        let mo: u32 = ctx.get::<i64>(1)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.")
        })?;
        let d: u32 = ctx.get::<i64>(2)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.")
        })?;
        let h: u32 = ctx.get::<i64>(3)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.")
        })?;
        let mi: u32 = ctx.get::<i64>(4)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.")
        })?;
        if !(1900..=2079).contains(&y) || (y == 2079 && (mo > 6 || (mo == 6 && d > 6))) {
            return Err(tsql_udf_err(289, 16, 1, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid."));
        }
        let nd = NaiveDate::from_ymd_opt(y, mo, d).ok_or_else(|| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.")
        })?;
        let nt = chrono::NaiveTime::from_hms_opt(h, mi, 0).ok_or_else(|| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.")
        })?;
        let dt = NaiveDateTime::new(nd, nt);
        Ok(Value::Text(dt.format("%Y-%m-%d %H:%M:%S").to_string()))
    })?;
    conn.create_scalar_function("tsql_datetimeoffsetfromparts", 10, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        for i in 0..10 {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Ok(Value::Null);
            }
        }
        let y: i32 = ctx.get(0)?;
        let mo: u32 = ctx.get::<i64>(1)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let d: u32 = ctx.get::<i64>(2)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let h: u32 = ctx.get::<i64>(3)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let mi: u32 = ctx.get::<i64>(4)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let s: u32 = ctx.get::<i64>(5)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let frac: i64 = ctx.get(6)?;
        let h_off: i32 = ctx.get(7)?;
        let m_off: i32 = ctx.get(8)?;
        let prec: i64 = ctx.get(9)?;
        if !(1..=9999).contains(&y)
            || !(0..=7).contains(&prec)
            || frac < 0
            || !(-14..=14).contains(&h_off)
            || !(-59..=59).contains(&m_off)
            || (h_off != 0 && m_off != 0 && h_off.signum() != m_off.signum())
        {
            return Err(tsql_udf_err(289, 16, 1, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid."));
        }
        let total_off = h_off * 60 + m_off;
        if !(-840..=840).contains(&total_off) {
            return Err(tsql_udf_err(289, 16, 1, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid."));
        }
        let max_frac = 10_i64.pow(prec as u32);
        if frac >= max_frac {
            return Err(tsql_udf_err(289, 16, 1, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid."));
        }
        let nd = NaiveDate::from_ymd_opt(y, mo, d).ok_or_else(|| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let nt = chrono::NaiveTime::from_hms_opt(h, mi, s).ok_or_else(|| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let dt = NaiveDateTime::new(nd, nt);
        let sign = if total_off < 0 { '-' } else { '+' };
        let abs_off = total_off.abs();
        let off_str = format!("{sign}{:02}:{:02}", abs_off / 60, abs_off % 60);
        if prec == 0 {
            Ok(Value::Text(format!("{} {off_str}", dt.format("%Y-%m-%d %H:%M:%S"))))
        } else {
            let width = prec as usize;
            let frac_str = format!("{frac:0>width$}");
            Ok(Value::Text(format!("{}.{} {off_str}", dt.format("%Y-%m-%d %H:%M:%S"), &frac_str[..width])))
        }
    })?;
    let rt_isdate = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_isdate", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Integer(0));
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let dfmt = rt_isdate.read().dateformat.clone();
        Ok(Value::Integer(if parse_datetime_with_dateformat(&s, &dfmt).is_some() { 1 } else { 0 }))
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

    // 7. Runtime / Metadata Context Functions
    let rt_db = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_db_name", 0, FunctionFlags::SQLITE_UTF8, move |_ctx| {
        Ok(rt_db.read().db_name.clone())
    })?;
    let rt_login1 = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_original_login", 0, FunctionFlags::SQLITE_UTF8, move |_ctx| {
        Ok(rt_login1.read().login_name.clone())
    })?;
    let rt_user = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_user_name", 0, FunctionFlags::SQLITE_UTF8, move |_ctx| {
        Ok(rt_user.read().current_user_name.clone())
    })?;
    let rt_login2 = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_suser_sname", -1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        let rt = rt_login2.read();
        if ctx.is_empty() {
            return Ok(Value::Text(rt.login_name.clone()));
        }
        match ctx.get_raw(0) {
            ValueRef::Null => Ok(Value::Null),
            ValueRef::Blob(sid) => {
                let p = rt.principals.read();
                if let Some((_, name, _)) = p.logins.iter().find(|(_, _, s)| s.as_slice() == sid) {
                    Ok(Value::Text(name.clone()))
                } else {
                    Ok(Value::Null)
                }
            }
            _ => Ok(Value::Null),
        }
    })?;
    let rt_spid = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_spid", 0, FunctionFlags::SQLITE_UTF8, move |_ctx| {
        Ok(rt_spid.read().spid as i64)
    })?;
    let rt_sess_prop = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_session_prop", 1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        let key = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        let rt = rt_sess_prop.read();
        let val = match key.as_str() {
            "language" => Value::Text(rt.language.clone()),
            "date_format" => Value::Text(rt.dateformat.clone()),
            "date_first" => Value::Integer(rt.datefirst as i64),
            "text_size" => Value::Integer(rt.textsize),
            "quoted_identifier" => Value::Integer(i64::from(rt.quoted_identifier)),
            "arithabort" => Value::Integer(i64::from(rt.arithabort)),
            "ansi_null_dflt_on" => Value::Integer(i64::from(rt.ansi_null_dflt_on)),
            "ansi_defaults" => Value::Integer(i64::from(rt.ansi_defaults)),
            "ansi_warnings" => Value::Integer(i64::from(rt.ansi_warnings)),
            "ansi_padding" => Value::Integer(i64::from(rt.ansi_padding)),
            "ansi_nulls" => Value::Integer(i64::from(rt.ansi_nulls)),
            "concat_null_yields_null" => Value::Integer(i64::from(rt.concat_null_yields_null)),
            "transaction_isolation_level" => Value::Integer(rt.isolation_level as i64),
            "lock_timeout" => Value::Integer(rt.lock_timeout_ms),
            "deadlock_priority" => Value::Integer(rt.deadlock_priority as i64),
            "row_count" => Value::Integer(rt.row_count),
            "prev_error" => Value::Integer(rt.prev_error as i64),
            _ => Value::Null,
        };
        Ok(val)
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

    let rt_ci = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_context_info", 0, FunctionFlags::SQLITE_UTF8, move |_ctx| {
        match &rt_ci.read().context_info {
            Some(bytes) => Ok(Value::Blob(bytes.clone())),
            None => Ok(Value::Null),
        }
    })?;
    let rt_hid = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_host_id", 0, FunctionFlags::SQLITE_UTF8, move |_ctx| {
        Ok(Value::Text(rt_hid.read().host_id.clone()))
    })?;
    let rt_tn = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_trigger_nestlevel", -1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        let stack = rt_tn.read().trigger_stack.clone();
        let oid_filter: Option<i64> = if !ctx.is_empty() && !matches!(ctx.get_raw(0), ValueRef::Null) {
            Some(ctx.get::<i64>(0)?)
        } else {
            None
        };
        let type_filter: Option<bool> = if ctx.len() >= 2 && !matches!(ctx.get_raw(1), ValueRef::Null) {
            let s = value_ref_to_string(ctx.get_raw(1)).trim().to_ascii_uppercase();
            if s == "INSTEAD OF" {
                Some(true)
            } else if s == "AFTER" {
                Some(false)
            } else {
                None
            }
        } else {
            None
        };
        if ctx.len() >= 3 && !matches!(ctx.get_raw(2), ValueRef::Null) {
            let s = value_ref_to_string(ctx.get_raw(2)).trim().to_ascii_uppercase();
            if s == "DDL" {
                return Ok(Value::Integer(0));
            }
        }
        let count = stack
            .iter()
            .filter(|(oid, is_io)| {
                oid_filter.is_none_or(|f| *oid == f) && type_filter.is_none_or(|io| *is_io == io)
            })
            .count();
        Ok(Value::Integer(count as i64))
    })?;

    let rt_cu = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_columns_updated", 0, FunctionFlags::SQLITE_UTF8, move |_ctx| {
        let guard = rt_cu.read();
        let Some((mask, _)) = guard.trigger_updated_cols.last() else {
            return Ok(Value::Null);
        };
        Ok(Value::Blob(mask.clone()))
    })?;
    let rt_upd = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_trigger_update_col", 1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        let guard = rt_upd.read();
        if guard.trigger_updated_cols.is_empty() {
            return Err(tsql_udf_err(
                140,
                15,
                1,
                "Can only use IF UPDATE within a CREATE TRIGGER statement.",
            ));
        }
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Integer(0));
        }
        let col_name = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        let matched = guard
            .trigger_updated_cols
            .last()
            .is_some_and(|(_, cols)| cols.iter().any(|c| c == &col_name));
        Ok(Value::Integer(if matched { 1 } else { 0 }))
    })?;
    let rt_cs = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_cursor_status", 2, FunctionFlags::SQLITE_UTF8, move |ctx| {
        let s_raw = ctx.get_raw(0);
        let n_raw = ctx.get_raw(1);
        if matches!(s_raw, ValueRef::Null) || matches!(n_raw, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let scope = value_ref_to_string(s_raw).trim().to_ascii_lowercase();
        let name = value_ref_to_string(n_raw).trim().to_ascii_lowercase();
        let status = rt_cs
            .read()
            .cursor_status
            .get(&(scope, name))
            .copied()
            .unwrap_or(-3);
        Ok(Value::Integer(status as i64))
    })?;
    let rt_cp = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_connectionproperty", 1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let prop = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        let rt = rt_cp.read();
        match prop.as_str() {
            "net_transport" | "physical_net_transport" => Ok(Value::Text("TCP".into())),
            "protocol_type" => Ok(Value::Text("TSQL".into())),
            "auth_scheme" => Ok(Value::Text("SQL".into())),
            "local_net_address" => Ok(Value::Text(rt.local_net_address.clone())),
            "local_tcp_port" => Ok(Value::Integer(rt.local_tcp_port as i64)),
            "client_net_address" => Ok(Value::Text(rt.client_net_address.clone())),
            _ => Ok(Value::Null),
        }
    })?;
    let rt_sp = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_sessionproperty", 1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let opt = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_uppercase();
        let rt = rt_sp.read();
        let flag = match opt.as_str() {
            "ANSI_NULLS" => Some(rt.ansi_nulls),
            "ANSI_PADDING" => Some(rt.ansi_padding),
            "ANSI_WARNINGS" => Some(rt.ansi_warnings),
            "ARITHABORT" => Some(rt.arithabort),
            "CONCAT_NULL_YIELDS_NULL" => Some(rt.concat_null_yields_null),
            "NUMERIC_ROUNDABORT" => Some(rt.numeric_roundabort),
            "QUOTED_IDENTIFIER" => Some(rt.quoted_identifier),
            _ => None,
        };
        Ok(match flag {
            Some(b) => Value::Integer(if b { 1 } else { 0 }),
            None => Value::Null,
        })
    })?;
    let rt_sid = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_suser_id", -1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        let rt = rt_sid.read();
        let target = if ctx.is_empty() {
            rt.login_name.to_ascii_lowercase()
        } else if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        } else {
            value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase()
        };
        let p = rt.principals.read();
        if let Some((id, _, _)) = p.logins.iter().find(|(_, n, _)| n == &target) {
            Ok(Value::Integer(*id as i64))
        } else {
            Ok(Value::Null)
        }
    })?;
    let rt_ssid = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_suser_sid", -1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        let rt = rt_ssid.read();
        let target = if ctx.is_empty() {
            rt.login_name.to_ascii_lowercase()
        } else if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        } else {
            value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase()
        };
        let p = rt.principals.read();
        if let Some((_, _, sid)) = p.logins.iter().find(|(_, n, _)| n == &target) {
            Ok(Value::Blob(sid.clone()))
        } else {
            Ok(Value::Null)
        }
    })?;
    let rt_srv = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_is_srvrolemember", -1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let role = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        let rt = rt_srv.read();
        let cur_user = if ctx.len() >= 2 && !matches!(ctx.get_raw(1), ValueRef::Null) {
            Some(value_ref_to_string(ctx.get_raw(1)).trim().to_ascii_lowercase())
        } else {
            None
        };
        let explicit = ctx.len() >= 3 && ctx.get::<i64>(2).unwrap_or(1) != 0;
        if explicit && cur_user.is_none() {
            return Ok(Value::Null);
        }
        let login = if explicit {
            cur_user.unwrap_or_default()
        } else {
            match cur_user.as_deref() {
                Some("dbo") | None => rt.login_name.to_ascii_lowercase(),
                Some(u) => u.to_string(),
            }
        };
        let p = rt.principals.read();
        if !p.roles.iter().any(|r| r == &role) {
            return Ok(Value::Null);
        }
        if explicit && !p.logins.iter().any(|(_, n, _)| n == &login) && login != "dbo" {
            return Ok(Value::Null);
        }
        if role == "public" {
            return Ok(Value::Integer(1));
        }
        let is_mem = (login == "dbo" && role == "sysadmin")
            || p.memberships.iter().any(|(r, m)| r == &role && m == &login);
        Ok(Value::Integer(if is_mem { 1 } else { 0 }))
    })?;
    conn.create_scalar_function("tsql_fulltextserviceproperty", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let prop = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        Ok(match prop.as_str() {
            "isfulltextinstalled" => Value::Integer(1),
            "resourceusage" => Value::Integer(3),
            "verifysignature" | "loadosresourcesenabled" => Value::Integer(0),
            "connecttimeout" => Value::Integer(20),
            _ => Value::Null,
        })
    })?;
    conn.create_scalar_function("tsql_current_request_id", 0, FunctionFlags::SQLITE_UTF8, |_ctx| {
        Ok(Value::Integer(1))
    })?;
    conn.create_scalar_function(
        "tsql_square",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let v = ctx.get_raw(0);
            let f = match v {
                ValueRef::Null => return Ok(Value::Null),
                ValueRef::Integer(i) => i as f64,
                ValueRef::Real(r) => r,
                ValueRef::Text(s) => std::str::from_utf8(s)
                    .ok()
                    .and_then(|t| t.trim().parse::<f64>().ok())
                    .unwrap_or(0.0),
                ValueRef::Blob(_) => return Ok(Value::Null),
            };
            Ok(Value::Real(f * f))
        },
    )?;
    conn.create_scalar_function(
        "tsql_formatmessage",
        -1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
                return Ok(Value::Null);
            }
            let tmpl = value_ref_to_string(ctx.get_raw(0));
            let mut arg_vals = Vec::with_capacity(ctx.len().saturating_sub(1));
            for i in 1..ctx.len() {
                arg_vals.push(ctx.get_raw(i));
            }
            Ok(Value::Text(format_message_template(&tmpl, &arg_vals)))
        },
    )?;
    let rt_evdata = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_eventdata", 0, FunctionFlags::SQLITE_UTF8, move |_ctx| {
        match &rt_evdata.read().eventdata_xml {
            Some(xml) => Ok(Value::Text(xml.clone())),
            None => Ok(Value::Null),
        }
    })?;
    let rt_appm = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_applock_mode", 3, FunctionFlags::SQLITE_UTF8, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null)
            || matches!(ctx.get_raw(1), ValueRef::Null)
            || matches!(ctx.get_raw(2), ValueRef::Null)
        {
            return Ok(Value::Null);
        }
        let _principal = value_ref_to_string(ctx.get_raw(0));
        let resource = value_ref_to_string(ctx.get_raw(1));
        let owner_s = value_ref_to_string(ctx.get_raw(2));
        let g = rt_appm.read();
        let Some(ref locks) = g.app_locks else {
            return Ok(Value::Text("NoLock".into()));
        };
        let owner = if owner_s.trim().eq_ignore_ascii_case("Session") {
            crate::LockOwner::Session(g.spid)
        } else {
            crate::LockOwner::Transaction(g.spid)
        };
        Ok(Value::Text(locks.applock_mode(&g.db_name, &resource, owner).into()))
    })?;
    let rt_appt = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_applock_test", 4, FunctionFlags::SQLITE_UTF8, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null)
            || matches!(ctx.get_raw(1), ValueRef::Null)
            || matches!(ctx.get_raw(2), ValueRef::Null)
            || matches!(ctx.get_raw(3), ValueRef::Null)
        {
            return Ok(Value::Null);
        }
        let _principal = value_ref_to_string(ctx.get_raw(0));
        let resource = value_ref_to_string(ctx.get_raw(1));
        let mode_s = value_ref_to_string(ctx.get_raw(2));
        let owner_s = value_ref_to_string(ctx.get_raw(3));
        let g = rt_appt.read();
        let Some(ref locks) = g.app_locks else {
            return Ok(Value::Integer(1));
        };
        let owner = if owner_s.trim().eq_ignore_ascii_case("Session") {
            crate::LockOwner::Session(g.spid)
        } else {
            crate::LockOwner::Transaction(g.spid)
        };
        Ok(Value::Integer(i64::from(locks.applock_test(
            &g.db_name,
            &resource,
            &mode_s,
            owner,
        ))))
    })?;
    conn.create_scalar_function("tsql_crypt_gen_random", -1, FunctionFlags::SQLITE_UTF8, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let len = match ctx.get_raw(0) {
            ValueRef::Integer(i) => i,
            ValueRef::Real(r) => r as i64,
            ValueRef::Text(t) => std::str::from_utf8(t).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0),
            _ => return Ok(Value::Null),
        };
        if !(1..=8000).contains(&len) {
            return Ok(Value::Null);
        }
        let mut buf = vec![0u8; len as usize];
        aes_gcm::aead::rand_core::RngCore::fill_bytes(&mut aes_gcm::aead::OsRng, &mut buf);
        if ctx.len() >= 2
            && let ValueRef::Blob(seed) = ctx.get_raw(1)
            && !seed.is_empty()
        {
            for (i, b) in buf.iter_mut().enumerate() {
                *b ^= seed[i % seed.len()];
            }
        }
        Ok(Value::Blob(buf))
    })?;
    let rt_enc = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_encryptbykey", -1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let key_guid: [u8; 16] = match ctx.get_raw(0) {
            ValueRef::Blob(b) if b.len() == 16 => b.try_into().unwrap(),
            ValueRef::Text(t) => {
                let Ok(s) = std::str::from_utf8(t) else { return Ok(Value::Null); };
                let Ok(u) = Uuid::parse_str(s.trim()) else { return Ok(Value::Null); };
                *u.as_bytes()
            }
            _ => return Ok(Value::Null),
        };
        let raw_key = {
            let g = rt_enc.read();
            g.open_symmetric_keys.get(&key_guid).copied()
        };
        let Some(key_bytes) = raw_key else {
            return Ok(Value::Null);
        };
        let plaintext = match ctx.get_raw(1) {
            ValueRef::Blob(b) => b.to_vec(),
            ValueRef::Text(t) => t.to_vec(),
            other => value_ref_to_string(other).into_bytes(),
        };
        let aad: Option<Vec<u8>> = if ctx.len() >= 4
            && ctx.get::<i64>(2).unwrap_or(0) != 0
            && !matches!(ctx.get_raw(3), ValueRef::Null)
        {
            Some(match ctx.get_raw(3) {
                ValueRef::Blob(b) => b.to_vec(),
                ValueRef::Text(t) => t.to_vec(),
                other => value_ref_to_string(other).into_bytes(),
            })
        } else {
            None
        };
        let ct = crate::tde::encrypt_by_sym_key(&key_guid, &key_bytes, &plaintext, aad.as_deref())
            .map_err(|e| rusqlite::Error::UserFunctionError(e.to_string().into()))?;
        Ok(Value::Blob(ct))
    })?;
    let rt_dec = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_decryptbykey", -1, FunctionFlags::SQLITE_UTF8, move |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let ValueRef::Blob(ct) = ctx.get_raw(0) else {
            return Ok(Value::Null);
        };
        let aad: Option<Vec<u8>> = if ctx.len() >= 3
            && ctx.get::<i64>(1).unwrap_or(0) != 0
            && !matches!(ctx.get_raw(2), ValueRef::Null)
        {
            Some(match ctx.get_raw(2) {
                ValueRef::Blob(b) => b.to_vec(),
                ValueRef::Text(t) => t.to_vec(),
                other => value_ref_to_string(other).into_bytes(),
            })
        } else {
            None
        };
        let g = rt_dec.read();
        match crate::tde::decrypt_by_sym_key(&g.open_symmetric_keys, ct, aad.as_deref()) {
            Some(pt) => Ok(Value::Blob(pt)),
            None => Ok(Value::Null),
        }
    })?;
    conn.create_scalar_function("tsql_signbycert", -1, FunctionFlags::SQLITE_UTF8, |ctx| {
        if ctx.len() < 3
            || matches!(ctx.get_raw(0), ValueRef::Null)
            || matches!(ctx.get_raw(1), ValueRef::Null)
            || matches!(ctx.get_raw(2), ValueRef::Null)
        {
            return Ok(Value::Null);
        }
        let ValueRef::Blob(thumb) = ctx.get_raw(0) else {
            return Ok(Value::Null);
        };
        let cert_id = ctx.get::<i64>(1).unwrap_or(0);
        let data = match ctx.get_raw(2) {
            ValueRef::Blob(b) => b.to_vec(),
            ValueRef::Text(t) => t.to_vec(),
            other => value_ref_to_string(other).into_bytes(),
        };
        let pwd = if ctx.len() >= 4 && !matches!(ctx.get_raw(3), ValueRef::Null) {
            Some(value_ref_to_string(ctx.get_raw(3)))
        } else {
            None
        };
        Ok(Value::Blob(crate::tde::sign_by_cert_mac(
            thumb,
            cert_id,
            &data,
            pwd.as_deref(),
        )))
    })?;
    conn.create_scalar_function("tsql_verifysignedbycert", 4, FunctionFlags::SQLITE_UTF8, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null)
            || matches!(ctx.get_raw(1), ValueRef::Null)
            || matches!(ctx.get_raw(2), ValueRef::Null)
            || matches!(ctx.get_raw(3), ValueRef::Null)
        {
            return Ok(Value::Null);
        }
        let ValueRef::Blob(thumb) = ctx.get_raw(0) else {
            return Ok(Value::Integer(0));
        };
        let cert_id = ctx.get::<i64>(1).unwrap_or(0);
        let data = match ctx.get_raw(2) {
            ValueRef::Blob(b) => b.to_vec(),
            ValueRef::Text(t) => t.to_vec(),
            other => value_ref_to_string(other).into_bytes(),
        };
        let ValueRef::Blob(sig) = ctx.get_raw(3) else {
            return Ok(Value::Integer(0));
        };
        let ok = crate::tde::verify_signed_by_cert_mac(thumb, cert_id, &data, sig);
        Ok(Value::Integer(if ok { 1 } else { 0 }))
    })?;
    let rt_txid = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_current_transaction_id", 0, FunctionFlags::SQLITE_UTF8, move |_ctx| {
        Ok(Value::Integer(rt_txid.read().current_tx_id))
    })?;

    conn.create_scalar_function(
        "tsql_string_escape",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let v_raw = ctx.get_raw(0);
            let t_raw = ctx.get_raw(1);
            if matches!(v_raw, ValueRef::Null) || matches!(t_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let esc_type = value_ref_to_string(t_raw);
            if !esc_type.trim().eq_ignore_ascii_case("json") {
                return Ok(Value::Null);
            }
            let s = value_ref_to_string(v_raw);
            let mut out = String::with_capacity(s.len() + 8);
            for ch in s.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '/' => out.push_str("\\/"),
                    '\x08' => out.push_str("\\b"),
                    '\x0c' => out.push_str("\\f"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => {
                        use std::fmt::Write;
                        let _ = write!(&mut out, "\\u{:04x}", c as u32);
                    }
                    c => out.push(c),
                }
            }
            Ok(Value::Text(out))
        },
    )?;

    conn.create_scalar_function(
        "tsql_varbintohexstr",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let v = ctx.get_raw(0);
            let bytes = match v {
                ValueRef::Null => return Ok(Value::Null),
                ValueRef::Blob(b) => b.to_vec(),
                ValueRef::Text(t) => t.to_vec(),
                ValueRef::Integer(i) => i.to_be_bytes().to_vec(),
                ValueRef::Real(f) => f.to_be_bytes().to_vec(),
            };
            let mut s = String::with_capacity(2 + bytes.len() * 2);
            s.push_str("0x");
            for b in bytes {
                use std::fmt::Write;
                let _ = write!(&mut s, "{b:02x}");
            }
            Ok(Value::Text(s))
        },
    )?;

    conn.create_scalar_function(
        "tsql_varbintohexsubstring",
        4,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let f_prefix: i64 = match ctx.get_raw(0) {
                ValueRef::Null => return Ok(Value::Null),
                _ => ctx.get(0)?,
            };
            let bytes = match ctx.get_raw(1) {
                ValueRef::Null => return Ok(Value::Null),
                ValueRef::Blob(b) => b.to_vec(),
                ValueRef::Text(t) => t.to_vec(),
                ValueRef::Integer(i) => i.to_be_bytes().to_vec(),
                ValueRef::Real(f) => f.to_be_bytes().to_vec(),
            };
            let start = match ctx.get_raw(2) {
                ValueRef::Null => return Ok(Value::Null),
                _ => ctx.get::<i64>(2)?,
            };
            let cbytes = match ctx.get_raw(3) {
                ValueRef::Null => return Ok(Value::Null),
                _ => ctx.get::<i64>(3)?,
            };
            let start_idx = (start.max(1) - 1) as usize;
            let slice: &[u8] = if start_idx >= bytes.len() {
                &[]
            } else if cbytes <= 0 {
                &bytes[start_idx..]
            } else {
                let end = start_idx.saturating_add(cbytes as usize).min(bytes.len());
                &bytes[start_idx..end]
            };
            let mut s = String::with_capacity(2 + slice.len() * 2);
            if f_prefix != 0 {
                s.push_str("0x");
            }
            for b in slice {
                use std::fmt::Write;
                let _ = write!(&mut s, "{b:02x}");
            }
            Ok(Value::Text(s))
        },
    )?;

    conn.create_scalar_function("tsql_encryptbypassphrase", -1, FunctionFlags::SQLITE_UTF8, |ctx| {
        if ctx.len() < 2 {
            return Ok(Value::Null);
        }
        let pass_raw = ctx.get_raw(0);
        let clear_raw = ctx.get_raw(1);
        if matches!(pass_raw, ValueRef::Null) || matches!(clear_raw, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let pass_bytes = value_ref_raw_bytes(pass_raw);
        let clear_bytes = value_ref_raw_bytes(clear_raw);
        let add_auth = ctx.len() >= 3
            && !matches!(ctx.get_raw(2), ValueRef::Null)
            && ctx.get::<i64>(2).unwrap_or(0) != 0;
        let auth_bytes = if add_auth && ctx.len() >= 4 && !matches!(ctx.get_raw(3), ValueRef::Null) {
            value_ref_raw_bytes(ctx.get_raw(3))
        } else {
            Vec::new()
        };
        let key: [u8; 32] = Sha256::digest(&pass_bytes).into();
        let cipher = Aes256Gcm::new_from_slice(&key)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.to_string().into()))?;
        let nonce_uuid = Uuid::new_v4();
        let nonce_bytes = &nonce_uuid.as_bytes()[..12];
        let nonce = Nonce::from_slice(nonce_bytes);
        let ct = cipher
            .encrypt(
                nonce,
                Payload {
                    msg: &clear_bytes,
                    aad: &auth_bytes,
                },
            )
            .map_err(|e| rusqlite::Error::UserFunctionError(e.to_string().into()))?;
        let mut out = Vec::with_capacity(3 + 12 + ct.len());
        out.extend_from_slice(&[0x01, 0x00, u8::from(add_auth)]);
        out.extend_from_slice(nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(Value::Blob(out))
    })?;

    conn.create_scalar_function("tsql_decryptbypassphrase", -1, FunctionFlags::SQLITE_UTF8, |ctx| {
        if ctx.len() < 2 {
            return Ok(Value::Null);
        }
        let pass_raw = ctx.get_raw(0);
        let ct_raw = ctx.get_raw(1);
        if matches!(pass_raw, ValueRef::Null) || matches!(ct_raw, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let ValueRef::Blob(blob) = ct_raw else {
            return Ok(Value::Null);
        };
        if blob.len() < 15 || blob[0] != 0x01 || blob[1] != 0x00 {
            return Ok(Value::Null);
        }
        let expected_auth = blob[2] != 0;
        let add_auth = ctx.len() >= 3
            && !matches!(ctx.get_raw(2), ValueRef::Null)
            && ctx.get::<i64>(2).unwrap_or(0) != 0;
        if expected_auth != add_auth {
            return Ok(Value::Null);
        }
        let auth_bytes = if add_auth && ctx.len() >= 4 && !matches!(ctx.get_raw(3), ValueRef::Null) {
            value_ref_raw_bytes(ctx.get_raw(3))
        } else {
            Vec::new()
        };
        let pass_bytes = value_ref_raw_bytes(pass_raw);
        let key: [u8; 32] = Sha256::digest(&pass_bytes).into();
        let Ok(cipher) = Aes256Gcm::new_from_slice(&key) else {
            return Ok(Value::Null);
        };
        let nonce = Nonce::from_slice(&blob[3..15]);
        match cipher.decrypt(
            nonce,
            Payload {
                msg: &blob[15..],
                aad: &auth_bytes,
            },
        ) {
            Ok(pt) => Ok(Value::Blob(pt)),
            Err(_) => Ok(Value::Null),
        }
    })?;

    conn.create_scalar_function(
        "tsql_collationproperty",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let c_raw = ctx.get_raw(0);
            let p_raw = ctx.get_raw(1);
            if matches!(c_raw, ValueRef::Null) || matches!(p_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let coll = value_ref_to_string(c_raw).trim().to_ascii_uppercase();
            let prop = value_ref_to_string(p_raw).trim().to_ascii_uppercase();
            let (cp, lcid) = if coll.contains("UTF8") {
                (65001i64, 1033i64)
            } else if coll.contains("TURKISH") {
                (1254i64, 1055i64)
            } else if coll.contains("CYRILLIC") {
                (1251i64, 1049i64)
            } else if coll.contains("JAPANESE") {
                (932i64, 1041i64)
            } else if coll.contains("LATIN1")
                || coll.contains("CP1")
                || pockettsql_types::collation::canonical_collation_name(&coll).is_some()
            {
                (1252i64, 1033i64)
            } else {
                return Ok(Value::Null);
            };
            let comp_style = if coll.contains("_BIN") {
                0i64
            } else if coll.contains("_CS_") {
                if coll.contains("_AI") { 196610 } else { 196608 }
            } else if coll.contains("_AI") {
                196611
            } else {
                196609
            };
            let out = match prop.as_str() {
                "CODEPAGE" => Value::Integer(cp),
                "LCID" => Value::Integer(lcid),
                "COMPARISONSTYLE" => Value::Integer(comp_style),
                "VERSION" => Value::Integer(if coll.contains("_100_") || coll.contains("_140_") { 2 } else { 0 }),
                "TDSCOLLATION" => {
                    if coll == "SQL_LATIN1_GENERAL_CP1_CI_AS" {
                        Value::Blob(vec![0x09, 0x04, 0xD0, 0x00, 0x34])
                    } else {
                        let lcid_u16 = lcid as u16;
                        let ver = if coll.contains("_100_") || coll.contains("_140_") { 2u8 } else { 0u8 };
                        let f_case: u8 = if coll.contains("_CI_") { 0x10 } else { 0x00 };
                        let f_accent: u8 = if coll.contains("_AI") { 0x20 } else { 0x00 };
                        let f_bin: u8 = if coll.contains("_BIN2") {
                            0x02
                        } else if coll.contains("_BIN") {
                            0x01
                        } else {
                            0x00
                        };
                        let b0 = (lcid_u16 & 0xFF) as u8;
                        let b1 = ((lcid_u16 >> 8) & 0x0F) as u8;
                        let b2 = f_case | f_accent | f_bin | 0xC0;
                        let b3 = ver << 4;
                        let b4 = if coll.starts_with("SQL_") && coll.contains("CI_AS") { 0x34 } else { 0x00 };
                        Value::Blob(vec![b0, b1, b2, b3, b4])
                    }
                }
                _ => Value::Null,
            };
            Ok(out)
        },
    )?;

    conn.create_scalar_function(
        "tsql_typeproperty",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let t_raw = ctx.get_raw(0);
            let p_raw = ctx.get_raw(1);
            if matches!(t_raw, ValueRef::Null) || matches!(p_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let typ = value_ref_to_string(t_raw)
                .trim()
                .split('.')
                .next_back()
                .unwrap_or("")
                .to_ascii_uppercase();
            let prop = value_ref_to_string(p_raw).trim().to_ascii_uppercase();
            let info: Option<(i64, i64, i64, i64)> = match typ.as_str() {
                "BIT" => Some((1, 0, 1, 0)),
                "TINYINT" => Some((3, 0, 1, 0)),
                "SMALLINT" => Some((5, 0, 1, 0)),
                "INT" | "INTEGER" => Some((10, 0, 1, 0)),
                "BIGINT" => Some((19, 0, 1, 0)),
                "DECIMAL" | "NUMERIC" => Some((38, 0, 1, 0)),
                "MONEY" => Some((19, 4, 1, 0)),
                "SMALLMONEY" => Some((10, 4, 1, 0)),
                "FLOAT" => Some((53, 0, 1, 0)),
                "REAL" => Some((24, 0, 1, 0)),
                "DATE" => Some((10, 0, 1, 0)),
                "TIME" => Some((16, 7, 1, 0)),
                "DATETIME" => Some((23, 3, 1, 0)),
                "DATETIME2" => Some((27, 7, 1, 0)),
                "DATETIMEOFFSET" => Some((34, 7, 1, 0)),
                "CHAR" | "VARCHAR" | "NCHAR" | "NVARCHAR" => Some((0, 0, 1, 1)),
                "BINARY" | "VARBINARY" => Some((0, 0, 1, 1)),
                "UNIQUEIDENTIFIER" => Some((36, 0, 1, 0)),
                _ => None,
            };
            let Some((prec, scale, allows_null, ansi_trim)) = info else {
                return Ok(Value::Null);
            };
            let out = match prop.as_str() {
                "PRECISION" => Value::Integer(prec),
                "SCALE" => Value::Integer(scale),
                "ALLOWSNULL" => Value::Integer(allows_null),
                "USESANSITRIM" => Value::Integer(ansi_trim),
                "OWNERID" => Value::Integer(4), // sys schema owner_id
                _ => Value::Null,
            };
            Ok(out)
        },
    )?;

    conn.create_scalar_function(
        "tsql_assemblyproperty",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |_ctx| Ok(Value::Null),
    )?;

    // 9. Exact integer division guard (omits DETERMINISTIC so SQLite doesn't hoist div-by-zero out of CASE/IIF)
    let rt_idiv = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_idiv", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a: i64 = ctx.get(0)?;
        let b: i64 = ctx.get(1)?;
        if b == 0 {
            let g = rt_idiv.read();
            if g.arithignore || (!g.arithabort && !g.ansi_warnings) {
                return Ok(Value::Null);
            }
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
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_13609_16_1:JSON text is not properly formatted.".into(),
            ));
        };
        let (target_opt, is_strict) = resolve_json_path_mode(&root, &path)
            .map_err(|m| rusqlite::Error::UserFunctionError(m.into()))?;
        let Some(target) = target_opt else {
            if is_strict {
                return Err(rusqlite::Error::UserFunctionError(
                    "TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into(),
                ));
            }
            return Ok(Value::Null);
        };
        match target {
            serde_json::Value::Null => Ok(Value::Null),
            serde_json::Value::Bool(b) => Ok(Value::Text(if *b { "true" } else { "false" }.into())),
            serde_json::Value::Number(n) => Ok(Value::Text(n.to_string())),
            serde_json::Value::String(s) => Ok(Value::Text(s.clone())),
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                if is_strict {
                    Err(rusqlite::Error::UserFunctionError(
                        "TSQL_ERR_13607_16_1:JSON path cannot extract a scalar value from object or array.".into(),
                    ))
                } else {
                    Ok(Value::Null)
                }
            }
        }
    })?;

    conn.create_scalar_function("tsql_json_query", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.is_empty() || ctx.len() > 2 {
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_174_15_1:The json_query function requires 1 to 2 arguments.".into(),
            ));
        }
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let path = if ctx.len() == 2 {
            if matches!(ctx.get_raw(1), ValueRef::Null) {
                return Ok(Value::Null);
            }
            value_ref_to_string(ctx.get_raw(1))
        } else {
            "$".to_string()
        };
        let json_str = value_ref_to_string(ctx.get_raw(0));
        let Ok(root) = serde_json::from_str::<serde_json::Value>(&json_str) else {
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_13609_16_1:JSON text is not properly formatted.".into(),
            ));
        };
        let (target_opt, is_strict) = resolve_json_path_mode(&root, &path)
            .map_err(|m| rusqlite::Error::UserFunctionError(m.into()))?;
        let Some(target) = target_opt else {
            if is_strict {
                return Err(rusqlite::Error::UserFunctionError(
                    "TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into(),
                ));
            }
            return Ok(Value::Null);
        };
        match target {
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                Ok(Value::Text(target.to_string()))
            }
            _ => {
                if is_strict {
                    Err(rusqlite::Error::UserFunctionError(
                        "TSQL_ERR_13607_16_1:Object or array cannot be found on the specified JSON path.".into(),
                    ))
                } else {
                    Ok(Value::Null)
                }
            }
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
        let val_s = value_ref_to_string(val);
        if let Some(formatted) = format_numeric_dotnet(val, &val_s, &fmt) {
            return Ok(Value::Text(formatted));
        }
        if let Some((dt, _, _, _)) = parse_datetime_val(val) {
            let escaped = fmt.replace('%', "%%");
            let chrono_fmt = escaped
                .replace("yyyy", "%Y")
                .replace("MM", "%m")
                .replace("dd", "%d")
                .replace("HH", "%H")
                .replace("mm", "%M")
                .replace("ss", "%S");
            let mut out = String::new();
            if std::fmt::Write::write_fmt(&mut out, format_args!("{}", dt.format(&chrono_fmt)))
                .is_ok()
            {
                return Ok(Value::Text(out));
            }
            return Ok(Value::Text(val_s));
        }
        Ok(Value::Text(val_s))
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
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_13609_16_1:JSON text is not properly formatted.".into(),
            ));
        };
        let target = if ctx.len() >= 2 && !matches!(ctx.get_raw(1), ValueRef::Null) {
            let path = value_ref_to_string(ctx.get_raw(1));
            let (found, is_strict) = resolve_json_path_mode(&root, &path)
                .map_err(|m| rusqlite::Error::UserFunctionError(m.into()))?;
            match found {
                Some(v) => v,
                None if is_strict => {
                    return Err(rusqlite::Error::UserFunctionError(
                        "TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into(),
                    ));
                }
                None => return Ok(Value::Text("[]".into())),
            }
        } else {
            &root
        };
        let strict_path = ctx.len() >= 2
            && !matches!(ctx.get_raw(1), ValueRef::Null)
            && value_ref_to_string(ctx.get_raw(1)).trim().to_ascii_lowercase().starts_with("strict ");
        let out = match target {
            serde_json::Value::Array(_) => target.to_string(),
            serde_json::Value::Object(_) => serde_json::Value::Array(vec![target.clone()]).to_string(),
            _ if strict_path => {
                return Err(rusqlite::Error::UserFunctionError(
                    "TSQL_ERR_13607_16_1:Object or array cannot be found on the specified JSON path.".into(),
                ));
            }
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
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_13609_16_1:JSON text is not properly formatted.".into(),
            ));
        };
        let target = if ctx.len() >= 2 && !matches!(ctx.get_raw(1), ValueRef::Null) {
            let path = value_ref_to_string(ctx.get_raw(1));
            let (found, is_strict) = resolve_json_path_mode(&root, &path)
                .map_err(|m| rusqlite::Error::UserFunctionError(m.into()))?;
            match found {
                Some(v) => v,
                None if is_strict => {
                    return Err(rusqlite::Error::UserFunctionError(
                        "TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into(),
                    ));
                }
                None => return Ok(Value::Text("[]".into())),
            }
        } else {
            &root
        };
        let strict_path = ctx.len() >= 2
            && !matches!(ctx.get_raw(1), ValueRef::Null)
            && value_ref_to_string(ctx.get_raw(1)).trim().to_ascii_lowercase().starts_with("strict ");
        let out = match target {
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => target.to_string(),
            _ if strict_path => {
                return Err(rusqlite::Error::UserFunctionError(
                    "TSQL_ERR_13607_16_1:Object or array cannot be found on the specified JSON path.".into(),
                ));
            }
            _ => "[]".to_string(),
        };
        Ok(Value::Text(out))
    })?;

    let rt_ojcol = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_openjson_col", 5, FunctionFlags::SQLITE_UTF8, move |ctx| {
        let raw_val = ctx.get_raw(0);
        if matches!(raw_val, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let elem_type = value_ref_to_string(ctx.get_raw(1));
        let path = value_ref_to_string(ctx.get_raw(2));
        let target_spec = value_ref_to_string(ctx.get_raw(3));
        let as_json = ctx.get::<i64>(4).unwrap_or(0) != 0;

        let parsed: serde_json::Value = match elem_type.as_str() {
            "object" | "array" => {
                let s = value_ref_to_string(raw_val);
                serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s))
            }
            "true" => serde_json::Value::Bool(true),
            "false" => serde_json::Value::Bool(false),
            "null" => serde_json::Value::Null,
            "integer" => match raw_val {
                ValueRef::Integer(i) => serde_json::Value::Number(i.into()),
                _ => serde_json::Value::String(value_ref_to_string(raw_val)),
            },
            "real" => match raw_val {
                ValueRef::Real(r) => serde_json::Number::from_f64(r)
                    .map(serde_json::Value::Number)
                    .unwrap_or_else(|| serde_json::Value::String(value_ref_to_string(raw_val))),
                _ => serde_json::Value::String(value_ref_to_string(raw_val)),
            },
            _ => serde_json::Value::String(value_ref_to_string(raw_val)),
        };

        let (found_opt, is_strict) = resolve_json_path_mode(&parsed, &path)
            .map_err(|m| rusqlite::Error::UserFunctionError(m.into()))?;
        let Some(target) = found_opt else {
            if is_strict {
                return Err(rusqlite::Error::UserFunctionError(
                    "TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into(),
                ));
            }
            return Ok(Value::Null);
        };
        if as_json {
            return match target {
                serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                    Ok(Value::Text(target.to_string()))
                }
                _ if is_strict => Err(rusqlite::Error::UserFunctionError(
                    "TSQL_ERR_13607_16_1:Object or array cannot be found on the specified JSON path.".into(),
                )),
                _ => Ok(Value::Null),
            };
        }
        let scalar_str: String = match target {
            serde_json::Value::Null => return Ok(Value::Null),
            serde_json::Value::Bool(b) => if *b { "true" } else { "false" }.into(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                if is_strict {
                    return Err(rusqlite::Error::UserFunctionError(
                        "TSQL_ERR_13607_16_1:JSON path cannot extract a scalar value from object or array.".into(),
                    ));
                }
                return Ok(Value::Null);
            }
        };
        let (dfmt, num_ra) = {
            let guard = rt_ojcol.read();
            (guard.dateformat.clone(), guard.numeric_roundabort)
        };
        let vr = ValueRef::Text(scalar_str.as_bytes());
        convert_value_with_style_fmt(&target_spec, vr, 0, &dfmt, num_ra)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))
    })?;

    conn.create_scalar_function("tsql_eomonth", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let v = ctx.get_raw(0);
        let Some((dt, _, _, _)) = parse_datetime_val(v) else {
            let s = value_ref_to_string(v);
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

    let rt_dt = Arc::clone(&runtime);
    conn.create_scalar_function("tsql_datetrunc", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, move |ctx| {
        if ctx.len() < 2
            || matches!(ctx.get_raw(0), ValueRef::Null)
            || matches!(ctx.get_raw(1), ValueRef::Null)
        {
            return Ok(Value::Null);
        }
        let part = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        let v = ctx.get_raw(1);
        let type_tag = if ctx.len() >= 3 && !matches!(ctx.get_raw(2), ValueRef::Null) {
            value_ref_to_string(ctx.get_raw(2)).trim().to_ascii_lowercase()
        } else {
            String::new()
        };
        let is_date_part = matches!(
            part.as_str(),
            "year"
                | "yy"
                | "yyyy"
                | "quarter"
                | "qq"
                | "q"
                | "month"
                | "mm"
                | "m"
                | "week"
                | "wk"
                | "ww"
                | "iso_week"
                | "isowk"
                | "isoww"
                | "dayofyear"
                | "dy"
                | "y"
                | "day"
                | "dd"
                | "d"
        );
        let is_time_part = matches!(
            part.as_str(),
            "hour"
                | "hh"
                | "minute"
                | "mi"
                | "n"
                | "second"
                | "ss"
                | "s"
                | "millisecond"
                | "ms"
                | "microsecond"
                | "mcs"
        );
        if !is_date_part && !is_time_part {
            return Err(tsql_udf_err(
                9810,
                16,
                1,
                format!("The datepart {part} is not supported by date function datetrunc."),
            ));
        }
        match type_tag.as_str() {
            "date" if is_time_part => {
                return Err(tsql_udf_err(
                    9810,
                    16,
                    1,
                    format!("The datepart '{part}' is not supported by date function datetrunc for data type 'date'."),
                ));
            }
            "time" if is_date_part => {
                return Err(tsql_udf_err(
                    9810,
                    16,
                    1,
                    format!("The datepart '{part}' is not supported by date function datetrunc for data type 'time'."),
                ));
            }
            "smalldatetime" if matches!(part.as_str(), "millisecond" | "ms" | "microsecond" | "mcs") => {
                return Err(tsql_udf_err(
                    9810,
                    16,
                    1,
                    format!("The datepart '{part}' is not supported by date function datetrunc for data type 'smalldatetime'."),
                ));
            }
            "datetime" if matches!(part.as_str(), "microsecond" | "mcs") => {
                return Err(tsql_udf_err(
                    9810,
                    16,
                    1,
                    format!("The datepart '{part}' is not supported by date function datetrunc for data type 'datetime'."),
                ));
            }
            _ => {}
        }
        let (datefirst, dfmt) = {
            let r = rt_dt.read();
            (r.datefirst, r.dateformat.clone())
        };
        let is_time_only = if let ValueRef::Text(b) = v {
            let s = std::str::from_utf8(b).unwrap_or("").trim();
            s.contains(':') && !s.contains('-') && !s.contains('/') && parse_tsql_time_flex(s).is_some()
        } else {
            false
        };
        if type_tag == "time" || (type_tag.is_empty() && is_time_only) {
            if is_date_part {
                return Err(tsql_udf_err(
                    9810,
                    16,
                    1,
                    format!("The datepart '{part}' is not supported by date function datetrunc for data type 'time'."),
                ));
            }
            let t = if is_time_only {
                let s = value_ref_to_string(v);
                parse_tsql_time_flex(&s).unwrap()
            } else if let Some((dt, _, _, _)) = parse_datetime_val_fmt(v, &dfmt) {
                dt.time()
            } else {
                let s = value_ref_to_string(v);
                return Err(rusqlite::Error::UserFunctionError(format!("Invalid time '{s}'").into()));
            };
            let trunc_t = match part.as_str() {
                "hour" | "hh" => NaiveTime::from_hms_opt(t.hour(), 0, 0).unwrap(),
                "minute" | "mi" | "n" => NaiveTime::from_hms_opt(t.hour(), t.minute(), 0).unwrap(),
                "second" | "ss" | "s" => NaiveTime::from_hms_opt(t.hour(), t.minute(), t.second()).unwrap(),
                "millisecond" | "ms" => NaiveTime::from_hms_nano_opt(
                    t.hour(),
                    t.minute(),
                    t.second(),
                    (t.nanosecond() / 1_000_000) * 1_000_000,
                )
                .unwrap_or(t),
                "microsecond" | "mcs" => NaiveTime::from_hms_nano_opt(
                    t.hour(),
                    t.minute(),
                    t.second(),
                    (t.nanosecond() / 1_000) * 1_000,
                )
                .unwrap_or(t),
                _ => unreachable!(),
            };
            let formatted = if matches!(part.as_str(), "microsecond" | "mcs") {
                trunc_t.format("%H:%M:%S%.6f").to_string()
            } else if matches!(part.as_str(), "millisecond" | "ms") {
                trunc_t.format("%H:%M:%S%.3f").to_string()
            } else {
                trunc_t.format("%H:%M:%S").to_string()
            };
            return Ok(Value::Text(formatted));
        }

        let dto_parsed: Option<(chrono::NaiveDateTime, i16)> = if type_tag == "datetimeoffset" {
            let s = value_ref_to_string(v);
            crate::tz::parse_datetimeoffset_any(&s)
        } else {
            None
        };
        let (dt, dto_offset, date_only) = if let Some((d, off)) = dto_parsed {
            (d, Some(off), false)
        } else if is_time_only {
            let s = value_ref_to_string(v);
            let t = parse_tsql_time_flex(&s).unwrap();
            (NaiveDate::from_ymd_opt(1900, 1, 1).unwrap().and_time(t), None, false)
        } else {
            let Some((dt, _, _, date_only)) = parse_datetime_val_fmt(v, &dfmt) else {
                let s = value_ref_to_string(v);
                return Err(rusqlite::Error::UserFunctionError(format!("Invalid date '{s}'").into()));
            };
            (dt, None, date_only)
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
            "week" | "wk" | "ww" => {
                let dow = d.weekday().num_days_from_monday() as i64 + 1;
                let offset = (dow - datefirst as i64).rem_euclid(7);
                d.checked_sub_signed(Duration::days(offset))
                    .unwrap_or(d)
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            }
            "iso_week" | "isowk" | "isoww" => {
                let offset = d.weekday().num_days_from_monday() as i64;
                d.checked_sub_signed(Duration::days(offset))
                    .unwrap_or(d)
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            }
            "dayofyear" | "dy" | "y" | "day" | "dd" | "d" => d.and_hms_opt(0, 0, 0).unwrap(),
            "hour" | "hh" => d.and_hms_opt(t.hour(), 0, 0).unwrap(),
            "minute" | "mi" | "n" => d.and_hms_opt(t.hour(), t.minute(), 0).unwrap(),
            "second" | "ss" | "s" => d.and_hms_opt(t.hour(), t.minute(), t.second()).unwrap(),
            "millisecond" | "ms" => d
                .and_hms_nano_opt(
                    t.hour(),
                    t.minute(),
                    t.second(),
                    (t.nanosecond() / 1_000_000) * 1_000_000,
                )
                .unwrap_or(dt),
            "microsecond" | "mcs" => d
                .and_hms_nano_opt(
                    t.hour(),
                    t.minute(),
                    t.second(),
                    (t.nanosecond() / 1_000) * 1_000,
                )
                .unwrap_or(dt),
            _ => unreachable!(),
        };
        let subsec7 = truncated.time().nanosecond() / 100;
        if let Some(off) = dto_offset {
            let sign = if off >= 0 { '+' } else { '-' };
            let abs = off.abs();
            return Ok(Value::Text(format!(
                "{}.{subsec7:07} {}{:02}:{:02}",
                truncated.format("%Y-%m-%d %H:%M:%S"),
                sign,
                abs / 60,
                abs % 60
            )));
        }
        if type_tag == "date" || (type_tag.is_empty() && date_only && is_date_part) {
            Ok(Value::Text(truncated.date().format("%Y-%m-%d").to_string()))
        } else if matches!(type_tag.as_str(), "datetime2") {
            Ok(Value::Text(format!(
                "{}.{subsec7:07}",
                truncated.format("%Y-%m-%d %H:%M:%S")
            )))
        } else if matches!(part.as_str(), "microsecond" | "mcs") {
            Ok(Value::Text(truncated.format("%Y-%m-%d %H:%M:%S%.6f").to_string()))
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

    conn.create_scalar_function("tsql_binary_checksum", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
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
                    for &ch in t {
                        h = (h ^ ch as u32).wrapping_mul(16_777_619);
                    }
                }
                ValueRef::Blob(b) => {
                    for &byte in b {
                        h = (h ^ byte as u32).wrapping_mul(16_777_619);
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

    conn.create_scalar_function("tsql_json_modify", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 3 || ctx.len() > 4 {
            return Err(tsql_udf_err(
                174,
                15,
                1,
                "The json_modify function requires 3 arguments.",
            ));
        }
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let is_raw = ctx.len() >= 4 && ctx.get::<i64>(3).unwrap_or(0) != 0;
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
                if is_raw && !s.is_empty() {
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

    conn.create_scalar_function("tsql_json_object_typed", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let absent_on_null = ctx.get::<i64>(0).unwrap_or(0) != 0;
        let mut entries: Vec<(String, String)> = Vec::new();
        let mut i = 1;
        while i + 2 < ctx.len() {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Err(rusqlite::Error::UserFunctionError(
                    "TSQL_ERR_13641_16_1:The key name in JSON_OBJECT cannot be NULL.".into(),
                ));
            }
            let key = value_ref_to_string(ctx.get_raw(i));
            let raw_val = ctx.get_raw(i + 1);
            let is_raw = ctx.get::<i64>(i + 2).unwrap_or(0) != 0;
            if matches!(raw_val, ValueRef::Null) {
                if !absent_on_null {
                    entries.push((key, "null".into()));
                }
            } else if is_raw {
                let rs = value_ref_to_string(raw_val);
                let val_json = if serde_json::from_str::<serde_json::Value>(&rs).is_ok() {
                    rs
                } else {
                    value_ref_to_serde_json(raw_val).to_string()
                };
                entries.push((key, val_json));
            } else {
                entries.push((key, value_ref_to_serde_json(raw_val).to_string()));
            }
            i += 3;
        }
        let mut out = String::from("{");
        for (idx, (k, v)) in entries.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
            out.push(':');
            out.push_str(v);
        }
        out.push('}');
        Ok(Value::Text(out))
    })?;

    conn.create_scalar_function("tsql_percentile_eval", 4, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let arr_str = value_ref_to_string(ctx.get_raw(0));
        let p = match ctx.get_raw(1) {
            ValueRef::Integer(i) => i as f64,
            ValueRef::Real(r) => r,
            _ => value_ref_to_string(ctx.get_raw(1)).trim().parse::<f64>().unwrap_or(f64::NAN),
        };
        if p.is_nan() || !(0.0..=1.0).contains(&p) {
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_10760_16_1:The argument passed to the percentile function must be within the range of 0.0 to 1.0.".into(),
            ));
        }
        let is_desc = ctx.get::<i64>(2).unwrap_or(0) != 0;
        let is_cont = ctx.get::<i64>(3).unwrap_or(0) != 0;

        let parsed: serde_json::Value = serde_json::from_str(&arr_str).unwrap_or(serde_json::Value::Array(Vec::new()));
        let serde_json::Value::Array(raw_items) = parsed else {
            return Ok(Value::Null);
        };
        let items: Vec<serde_json::Value> = raw_items.into_iter().filter(|v| !v.is_null()).collect();
        if items.is_empty() {
            return Ok(Value::Null);
        }

        if is_cont {
            let mut nums = Vec::with_capacity(items.len());
            for item in &items {
                if let Some(f) = json_as_f64(item) {
                    nums.push(f);
                } else {
                    return Err(rusqlite::Error::UserFunctionError(
                        "TSQL_ERR_8117_16_1:Operand data type is invalid for percentile_cont.".into(),
                    ));
                }
            }
            nums.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            if is_desc {
                nums.reverse();
            }
            let n = nums.len();
            if n == 1 {
                return Ok(Value::Real(nums[0]));
            }
            let pos = p * ((n - 1) as f64);
            let lo = (pos.floor() as usize).min(n - 1);
            let hi = (pos.ceil() as usize).min(n - 1);
            let frac = pos - (lo as f64);
            return Ok(Value::Real(nums[lo] + frac * (nums[hi] - nums[lo])));
        }

        // PERCENTILE_DISC / APPROX_PERCENTILE_DISC
        let all_nums: Option<Vec<(serde_json::Value, f64)>> = items
            .iter()
            .map(|v| json_as_f64(v).map(|f| (v.clone(), f)))
            .collect();
        let chosen = if let Some(mut pairs) = all_nums {
            pairs.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            if is_desc {
                pairs.reverse();
            }
            let n = pairs.len();
            let idx = if p == 0.0 {
                0
            } else {
                ((p * (n as f64)).ceil() as usize).saturating_sub(1).min(n - 1)
            };
            pairs.swap_remove(idx).0
        } else {
            let mut strs: Vec<(serde_json::Value, String)> = items
                .into_iter()
                .map(|v| {
                    let s = match &v {
                        serde_json::Value::String(st) => st.clone(),
                        other => other.to_string(),
                    };
                    (v, s)
                })
                .collect();
            strs.sort_by(|a, b| a.1.cmp(&b.1));
            if is_desc {
                strs.reverse();
            }
            let n = strs.len();
            let idx = if p == 0.0 {
                0
            } else {
                ((p * (n as f64)).ceil() as usize).saturating_sub(1).min(n - 1)
            };
            strs.swap_remove(idx).0
        };
        Ok(match chosen {
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Value::Integer(i)
                } else {
                    Value::Real(n.as_f64().unwrap_or(0.0))
                }
            }
            serde_json::Value::Bool(b) => Value::Integer(i64::from(b)),
            serde_json::Value::String(s) => Value::Text(s),
            other => Value::Text(other.to_string()),
        })
    })?;

    conn.create_scalar_function("tsql_json_contains", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let target_raw = value_ref_to_string(ctx.get_raw(0));
        let candidate_raw = value_ref_to_string(ctx.get_raw(1));
        let target: serde_json::Value = match serde_json::from_str(&target_raw) {
            Ok(v) => v,
            Err(_) => return Ok(Value::Integer(0)),
        };
        let candidate: serde_json::Value = match serde_json::from_str(&candidate_raw) {
            Ok(v) => v,
            Err(_) => match ctx.get_raw(1) {
                ValueRef::Integer(i) => serde_json::Value::Number(i.into()),
                ValueRef::Real(r) => serde_json::Number::from_f64(r).map(serde_json::Value::Number).unwrap_or(serde_json::Value::Null),
                _ => serde_json::Value::String(candidate_raw),
            },
        };
            if ctx.len() >= 3 && !matches!(ctx.get_raw(2), ValueRef::Null) {
                let path = value_ref_to_string(ctx.get_raw(2));
                let Some(sub) = resolve_json_path(&target, &path) else {
                    return Ok(Value::Integer(0));
                };
                return Ok(Value::Integer(if json_value_contains(sub, &candidate) { 1 } else { 0 }));
            }
            Ok(Value::Integer(if json_value_contains(&target, &candidate) { 1 } else { 0 }))
    })?;

    conn.create_scalar_function("tsql_vector_norm", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let v = parse_vector_f32(&value_ref_to_string(ctx.get_raw(0)), None)?;
        let norm_ty = value_ref_to_string(ctx.get_raw(1)).trim().to_ascii_lowercase();
        let val = compute_vector_norm(&v, &norm_ty)?;
        Ok(Value::Real(val))
    })?;

    conn.create_scalar_function("tsql_vector_normalize", 2, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let v = parse_vector_f32(&value_ref_to_string(ctx.get_raw(0)), None)?;
        let norm_ty = value_ref_to_string(ctx.get_raw(1)).trim().to_ascii_lowercase();
        let n = compute_vector_norm(&v, &norm_ty)?;
        let out: Vec<f32> = if n == 0.0 {
            vec![0.0; v.len()]
        } else {
            v.into_iter().map(|x| ((x as f64) / n) as f32).collect()
        };
        Ok(Value::Text(serde_json::to_string(&out).unwrap_or_else(|_| "[]".into())))
    })?;

    conn.create_scalar_function("tsql_regexp_matches_json", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Text("[]".into()));
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let pat = value_ref_to_string(ctx.get_raw(1));
        let flags = if ctx.len() >= 3 && !matches!(ctx.get_raw(2), ValueRef::Null) {
            value_ref_to_string(ctx.get_raw(2))
        } else {
            "c".into()
        };
        let re = build_tsql_regex(&pat, &flags)?;
        let mut arr = Vec::new();
        for (idx, caps) in re.captures_iter(&s).enumerate() {
            let Some(m0) = caps.get(0) else {
                continue;
            };
            let start_pos = s[..m0.start()].chars().count() as i64 + 1;
            let end_pos = s[..m0.end()].chars().count() as i64 + 1;
            let groups: Vec<serde_json::Value> = (1..caps.len())
                .map(|gi| match caps.get(gi) {
                    Some(gm) => serde_json::Value::String(gm.as_str().to_string()),
                    None => serde_json::Value::Null,
                })
                .collect();
            arr.push(serde_json::json!({
                "match_id": (idx as i64) + 1,
                "start_position": start_pos,
                "end_position": end_pos,
                "match_value": m0.as_str(),
                "substring_matches": serde_json::Value::Array(groups).to_string(),
            }));
        }
        Ok(Value::Text(serde_json::Value::Array(arr).to_string()))
    })?;

    conn.create_scalar_function("tsql_regexp_split_json", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Text("[]".into()));
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let pat = value_ref_to_string(ctx.get_raw(1));
        let flags = if ctx.len() >= 3 && !matches!(ctx.get_raw(2), ValueRef::Null) {
            value_ref_to_string(ctx.get_raw(2))
        } else {
            "c".into()
        };
        let re = build_tsql_regex(&pat, &flags)?;
        let arr: Vec<serde_json::Value> = re
            .split(&s)
            .enumerate()
            .map(|(i, part)| {
                serde_json::json!({
                    "value": part,
                    "ordinal": (i as i64) + 1,
                })
            })
            .collect();
        Ok(Value::Text(serde_json::Value::Array(arr).to_string()))
    })?;

    conn.create_scalar_function("tsql_tablesample_keep", 4, FunctionFlags::SQLITE_UTF8, |ctx| {
        static TS_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let rowid = ctx.get::<i64>(0).unwrap_or(0) as u64;
        let val = match ctx.get_raw(1) {
            ValueRef::Integer(i) => i as f64,
            ValueRef::Real(r) => r,
            _ => value_ref_to_string(ctx.get_raw(1)).trim().parse::<f64>().unwrap_or(0.0),
        };
        let is_percent = ctx.get::<i64>(2).unwrap_or(1) != 0;
        let seed_u64 = match ctx.get_raw(3) {
            ValueRef::Null => TS_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ValueRef::Integer(i) => i as u64,
            ValueRef::Real(r) => r as u64,
            _ => 0x517cc1b727220a95,
        };
        let mut x = rowid ^ (seed_u64.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^= x >> 31;
        if is_percent {
            let pct_bp = (val.clamp(0.0, 100.0) * 100.0) as u64;
            Ok(Value::Integer(if (x % 10_000) < pct_bp { 1 } else { 0 }))
        } else {
            Ok(Value::Integer((x & 0x7FFF_FFFF_FFFF_FFFF) as i64))
        }
    })?;

    conn.create_scalar_function("tsql_json_array_typed", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let absent_on_null = ctx.get::<i64>(0).unwrap_or(1) != 0;
        let mut items: Vec<String> = Vec::new();
        let mut i = 1;
        while i + 1 < ctx.len() {
            let raw_val = ctx.get_raw(i);
            let is_raw = ctx.get::<i64>(i + 1).unwrap_or(0) != 0;
            if matches!(raw_val, ValueRef::Null) {
                if !absent_on_null {
                    items.push("null".into());
                }
            } else if is_raw {
                let rs = value_ref_to_string(raw_val);
                let val_json = if serde_json::from_str::<serde_json::Value>(&rs).is_ok() {
                    rs
                } else {
                    value_ref_to_serde_json(raw_val).to_string()
                };
                items.push(val_json);
            } else {
                items.push(value_ref_to_serde_json(raw_val).to_string());
            }
            i += 2;
        }
        Ok(Value::Text(format!("[{}]", items.join(","))))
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
        let Some((dt, _, _, date_only)) = parse_datetime_val(ctx.get_raw(2)) else {
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string.".into(),
            ));
        };
        let (origin, origin_date_only) = if ctx.len() >= 4 {
            let Some((odt, _, _, odo)) = parse_datetime_val(ctx.get_raw(3)) else {
                return Err(rusqlite::Error::UserFunctionError(
                    "TSQL_ERR_241_16_1:Conversion failed when converting date and/or time from character string.".into(),
                ));
            };
            (odt, odo)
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
                Duration::try_days(b)
                    .and_then(|delta| origin.checked_add_signed(delta))
                    .unwrap_or(origin)
            }
            "day" | "dd" | "d" => {
                let mut d = (dt.date() - origin.date()).num_days();
                if dt.time() < origin.time() {
                    d -= 1;
                }
                let b = d.div_euclid(num) * num;
                Duration::try_days(b)
                    .and_then(|delta| origin.checked_add_signed(delta))
                    .unwrap_or(origin)
            }
            "hour" | "hh" => {
                let u = ms_diff.div_euclid(3_600_000);
                Duration::try_milliseconds(u.div_euclid(num) * num * 3_600_000)
                    .and_then(|delta| origin.checked_add_signed(delta))
                    .unwrap_or(origin)
            }
            "minute" | "mi" | "n" => {
                let u = ms_diff.div_euclid(60_000);
                Duration::try_milliseconds(u.div_euclid(num) * num * 60_000)
                    .and_then(|delta| origin.checked_add_signed(delta))
                    .unwrap_or(origin)
            }
            "second" | "ss" | "s" => {
                let u = ms_diff.div_euclid(1_000);
                Duration::try_milliseconds(u.div_euclid(num) * num * 1_000)
                    .and_then(|delta| origin.checked_add_signed(delta))
                    .unwrap_or(origin)
            }
            "millisecond" | "ms" => Duration::try_milliseconds(ms_diff.div_euclid(num) * num)
                .and_then(|delta| origin.checked_add_signed(delta))
                .unwrap_or(origin),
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

    conn.create_scalar_function("tsql_json_object_typed", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let absent_on_null = ctx.get::<i64>(0).unwrap_or(0) != 0;
        let mut entries: Vec<(String, String)> = Vec::new();
        let mut i = 1;
        while i + 2 < ctx.len() {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Err(rusqlite::Error::UserFunctionError(
                    "TSQL_ERR_13641_16_1:The key name in JSON_OBJECT cannot be NULL.".into(),
                ));
            }
            let key = value_ref_to_string(ctx.get_raw(i));
            let raw_val = ctx.get_raw(i + 1);
            let is_raw = ctx.get::<i64>(i + 2).unwrap_or(0) != 0;
            if matches!(raw_val, ValueRef::Null) {
                if !absent_on_null {
                    entries.push((key, "null".into()));
                }
            } else if is_raw {
                let rs = value_ref_to_string(raw_val);
                let val_json = if serde_json::from_str::<serde_json::Value>(&rs).is_ok() {
                    rs
                } else {
                    value_ref_to_serde_json(raw_val).to_string()
                };
                entries.push((key, val_json));
            } else {
                entries.push((key, value_ref_to_serde_json(raw_val).to_string()));
            }
            i += 3;
        }
        let mut out = String::from("{");
        for (idx, (k, v)) in entries.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
            out.push(':');
            out.push_str(v);
        }
        out.push('}');
        Ok(Value::Text(out))
    })?;

    conn.create_scalar_function("tsql_json_array_typed", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let absent_on_null = ctx.get::<i64>(0).unwrap_or(1) != 0;
        let mut items: Vec<String> = Vec::new();
        let mut i = 1;
        while i + 1 < ctx.len() {
            let raw_val = ctx.get_raw(i);
            let is_raw = ctx.get::<i64>(i + 1).unwrap_or(0) != 0;
            if matches!(raw_val, ValueRef::Null) {
                if !absent_on_null {
                    items.push("null".into());
                }
            } else if is_raw {
                let rs = value_ref_to_string(raw_val);
                let val_json = if serde_json::from_str::<serde_json::Value>(&rs).is_ok() {
                    rs
                } else {
                    value_ref_to_serde_json(raw_val).to_string()
                };
                items.push(val_json);
            } else {
                items.push(value_ref_to_serde_json(raw_val).to_string());
            }
            i += 2;
        }
        Ok(Value::Text(format!("[{}]", items.join(","))))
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

    conn.create_scalar_function("tsql_json_object_typed", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let absent_on_null = ctx.get::<i64>(0).unwrap_or(0) != 0;
        let mut entries: Vec<(String, String)> = Vec::new();
        let mut i = 1;
        while i + 2 < ctx.len() {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Err(rusqlite::Error::UserFunctionError(
                    "TSQL_ERR_13641_16_1:The key name in JSON_OBJECT cannot be NULL.".into(),
                ));
            }
            let key = value_ref_to_string(ctx.get_raw(i));
            let raw_val = ctx.get_raw(i + 1);
            let is_raw = ctx.get::<i64>(i + 2).unwrap_or(0) != 0;
            if matches!(raw_val, ValueRef::Null) {
                if !absent_on_null {
                    entries.push((key, "null".into()));
                }
            } else if is_raw {
                let rs = value_ref_to_string(raw_val);
                let val_json = if serde_json::from_str::<serde_json::Value>(&rs).is_ok() {
                    rs
                } else {
                    value_ref_to_serde_json(raw_val).to_string()
                };
                entries.push((key, val_json));
            } else {
                entries.push((key, value_ref_to_serde_json(raw_val).to_string()));
            }
            i += 3;
        }
        let mut out = String::from("{");
        for (idx, (k, v)) in entries.iter().enumerate() {
            if idx > 0 {
                out.push(',');
            }
            out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
            out.push(':');
            out.push_str(v);
        }
        out.push('}');
        Ok(Value::Text(out))
    })?;

    conn.create_scalar_function("tsql_json_array_typed", -1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        let absent_on_null = ctx.get::<i64>(0).unwrap_or(1) != 0;
        let mut items: Vec<String> = Vec::new();
        let mut i = 1;
        while i + 1 < ctx.len() {
            let raw_val = ctx.get_raw(i);
            let is_raw = ctx.get::<i64>(i + 1).unwrap_or(0) != 0;
            if matches!(raw_val, ValueRef::Null) {
                if !absent_on_null {
                    items.push("null".into());
                }
            } else if is_raw {
                let rs = value_ref_to_string(raw_val);
                let val_json = if serde_json::from_str::<serde_json::Value>(&rs).is_ok() {
                    rs
                } else {
                    value_ref_to_serde_json(raw_val).to_string()
                };
                items.push(val_json);
            } else {
                items.push(value_ref_to_serde_json(raw_val).to_string());
            }
            i += 2;
        }
        Ok(Value::Text(format!("[{}]", items.join(","))))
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
    )?;

    register_batch3_udfs(conn)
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
                        SqlType::Money | SqlType::SmallMoney => SqlDecimal::parse(&s)
                            .and_then(|d| d.rescale(4))
                            .map(SqlValue::Decimal)
                            .unwrap_or(SqlValue::String(s)),
                        _ => SqlValue::String(s),
                    }
                }
                ValueRef::Blob(b) => match base_ty {
                    SqlType::UniqueIdentifier if b.len() == 16 => {
                        let mut arr = [0u8; 16];
                        arr.copy_from_slice(b);
                        SqlValue::Guid(arr)
                    }
                    _ => SqlValue::Binary(b.to_vec()),
                },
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
                    SqlType::SmallMoney => 10,
                    SqlType::Date => 10,
                    SqlType::Time(_) => 16,
                    SqlType::DateTime => 23,
                    SqlType::SmallDateTime => 16,
                    SqlType::DateTime2(_) => 27,
                    SqlType::DateTimeOffset(_) => 34,
                    _ => 0,
                }),
                "SCALE" => Value::Integer(match bt {
                    SqlType::Decimal { scale, .. } => scale as i64,
                    SqlType::Money | SqlType::SmallMoney => 4,
                    SqlType::Time(s) | SqlType::DateTime2(s) | SqlType::DateTimeOffset(s) => s as i64,
                    SqlType::DateTime => 3,
                    SqlType::SmallDateTime => 0,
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
                            SqlValue::Guid(g) => Value::Blob(g.to_vec()),
                            _ if matches!(
                                bt,
                                SqlType::Decimal { .. } | SqlType::Money | SqlType::SmallMoney
                            ) => {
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

fn strip_json_path_kw<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let prefix = s.get(..kw.len())?;
    if !prefix.eq_ignore_ascii_case(kw) {
        return None;
    }
    let rest = &s[kw.len()..];
    if rest.starts_with(char::is_whitespace) {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn apply_json_modify(
    root: &mut serde_json::Value,
    path_raw: &str,
    new_val: Option<serde_json::Value>,
) -> Result<(), String> {
    let trimmed = path_raw.trim();
    let (append_mode, after_append) = if let Some(rest) = strip_json_path_kw(trimmed, "append") {
        (true, rest)
    } else {
        (false, trimmed)
    };
    let (strict_mode, path_only) = if let Some(rest) = strip_json_path_kw(after_append, "strict") {
        (true, rest)
    } else if let Some(rest) = strip_json_path_kw(after_append, "lax") {
        (false, rest)
    } else {
        (false, after_append)
    };
    let Some(rest) = path_only.strip_prefix('$') else {
        return Err("TSQL_ERR_13607_16_3:JSON path is not properly formatted.".into());
    };
    if rest.is_empty() {
        if let Some(v) = new_val {
            if append_mode {
                if let serde_json::Value::Array(arr) = root {
                    arr.push(v);
                } else if strict_mode {
                    return Err(
                        "TSQL_ERR_13610_16_1:Array cannot be found in the specified JSON path."
                            .into(),
                    );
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
                serde_json::Value::Object(map) => match map.get_mut(k) {
                    Some(v) => v,
                    None => {
                        if strict_mode {
                            return Err("TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into());
                        }
                        return Ok(());
                    }
                },
                _ => {
                    if strict_mode {
                        return Err("TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into());
                    }
                    return Ok(());
                }
            },
            Seg::Idx(i) => match cur {
                serde_json::Value::Array(arr) => match arr.get_mut(*i) {
                    Some(v) => v,
                    None => {
                        if strict_mode {
                            return Err("TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into());
                        }
                        return Ok(());
                    }
                },
                _ => {
                    if strict_mode {
                        return Err("TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into());
                    }
                    return Ok(());
                }
            },
        };
    }

    let last = segs.last().unwrap();
    if append_mode {
        match last {
            Seg::Key(k) => {
                let Some(map) = cur.as_object_mut() else {
                    if strict_mode {
                        return Err("TSQL_ERR_13610_16_1:Array cannot be found in the specified JSON path.".into());
                    }
                    return Ok(());
                };
                match map.get_mut(k) {
                    Some(serde_json::Value::Array(arr)) => {
                        arr.push(new_val.unwrap_or(serde_json::Value::Null));
                    }
                    Some(_) => {
                        if strict_mode {
                            return Err("TSQL_ERR_13610_16_1:Array cannot be found in the specified JSON path.".into());
                        }
                    }
                    None => {
                        if strict_mode {
                            return Err("TSQL_ERR_13610_16_1:Array cannot be found in the specified JSON path.".into());
                        }
                        map.insert(
                            k.clone(),
                            serde_json::Value::Array(vec![new_val.unwrap_or(serde_json::Value::Null)]),
                        );
                    }
                }
            }
            Seg::Idx(i) => {
                let Some(arr) = cur.as_array_mut() else {
                    if strict_mode {
                        return Err("TSQL_ERR_13610_16_1:Array cannot be found in the specified JSON path.".into());
                    }
                    return Ok(());
                };
                match arr.get_mut(*i) {
                    Some(serde_json::Value::Array(inner)) => {
                        inner.push(new_val.unwrap_or(serde_json::Value::Null));
                    }
                    _ => {
                        if strict_mode {
                            return Err("TSQL_ERR_13610_16_1:Array cannot be found in the specified JSON path.".into());
                        }
                    }
                }
            }
        }
        return Ok(());
    }

    match last {
        Seg::Key(k) => {
            let Some(map) = cur.as_object_mut() else {
                if strict_mode {
                    return Err("TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into());
                }
                return Ok(());
            };
            match new_val {
                None => {
                    if strict_mode {
                        if map.contains_key(k) {
                            map.insert(k.clone(), serde_json::Value::Null);
                        } else {
                            return Err("TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into());
                        }
                    } else {
                        map.remove(k);
                    }
                }
                Some(v) => {
                    if strict_mode && !map.contains_key(k) {
                        return Err("TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into());
                    }
                    map.insert(k.clone(), v);
                }
            }
        }
        Seg::Idx(i) => {
            let Some(arr) = cur.as_array_mut() else {
                if strict_mode {
                    return Err("TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into());
                }
                return Ok(());
            };
            if *i < arr.len() {
                arr[*i] = new_val.unwrap_or(serde_json::Value::Null);
            } else if strict_mode {
                return Err("TSQL_ERR_13608_16_1:Property cannot be found on the specified JSON path.".into());
            }
        }
    }
    Ok(())
}

fn resolve_json_path<'a>(cur: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    resolve_json_path_mode(cur, path).ok().and_then(|(v, _)| v)
}

fn resolve_json_path_mode<'a>(
    mut cur: &'a serde_json::Value,
    path: &str,
) -> Result<(Option<&'a serde_json::Value>, bool), &'static str> {
    let mut trimmed = path.trim();
    let mut is_strict = false;
    let low = trimmed.to_ascii_lowercase();
    if let Some(after) = low.strip_prefix("strict ") {
        is_strict = true;
        trimmed = trimmed[trimmed.len() - after.len()..].trim_start();
    } else if let Some(after) = low.strip_prefix("lax ") {
        trimmed = trimmed[trimmed.len() - after.len()..].trim_start();
    }
    let Some(rest) = trimmed.strip_prefix('$') else {
        return Err("TSQL_ERR_13607_16_1:JSON path is not properly formatted.");
    };
    if rest.is_empty() {
        return Ok((Some(cur), is_strict));
    }
    let mut chars = rest.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c == '.' {
            chars.next();
            let key = if chars.peek() == Some(&'"') {
                chars.next();
                let mut k = String::new();
                let mut closed = false;
                while let Some(nc) = chars.next() {
                    if nc == '\\' {
                        if let Some(esc) = chars.next() {
                            k.push(esc);
                        }
                    } else if nc == '"' {
                        closed = true;
                        break;
                    } else {
                        k.push(nc);
                    }
                }
                if !closed {
                    return Err("TSQL_ERR_13607_16_1:JSON path is not properly formatted.");
                }
                k
            } else {
                let mut k = String::new();
                while let Some(&nc) = chars.peek() {
                    if nc == '.' || nc == '[' {
                        break;
                    }
                    k.push(nc);
                    chars.next();
                }
                k
            };
            let Some(next_val) = cur.get(&key) else {
                return Ok((None, is_strict));
            };
            cur = next_val;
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
            let Ok(idx) = idx_str.trim().parse::<usize>() else {
                return Err("TSQL_ERR_13607_16_1:JSON path is not properly formatted.");
            };
            let Some(next_val) = cur.get(idx) else {
                return Ok((None, is_strict));
            };
            cur = next_val;
        } else {
            return Err("TSQL_ERR_13607_16_1:JSON path is not properly formatted.");
        }
    }
    Ok((Some(cur), is_strict))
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

fn value_ref_raw_bytes(v: ValueRef<'_>) -> Vec<u8> {
    match v {
        ValueRef::Null => Vec::new(),
        ValueRef::Integer(i) => i.to_le_bytes().to_vec(),
        ValueRef::Real(f) => f.to_le_bytes().to_vec(),
        ValueRef::Text(t) => t.to_vec(),
        ValueRef::Blob(b) => b.to_vec(),
    }
}

pub(crate) const BLOB_JSON_SENTINEL: &str = "__POCKETTSQL_BLOB_HEX_V1__:";

pub(crate) fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    let trimmed = hex.trim();
    if !trimmed.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(trimmed.len() / 2);
    for i in (0..trimmed.len()).step_by(2) {
        let byte = u8::from_str_radix(&trimmed[i..i + 2], 16).ok()?;
        out.push(byte);
    }
    Some(out)
}

pub(crate) fn decode_json_safe_display(s: &str) -> String {
    if let Some(hex) = s.strip_prefix(BLOB_JSON_SENTINEL)
        && let Some(bytes) = decode_hex_bytes(hex)
    {
        return value_ref_to_string(ValueRef::Blob(&bytes));
    }
    s.to_string()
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

fn convert_value_with_style_fmt(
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

fn json_as_f64(v: &serde_json::Value) -> Option<f64> {
    match v {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        serde_json::Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn json_value_contains(target: &serde_json::Value, candidate: &serde_json::Value) -> bool {
    match (target, candidate) {
        (serde_json::Value::Object(tmap), serde_json::Value::Object(cmap)) => cmap
            .iter()
            .all(|(k, cv)| tmap.get(k).is_some_and(|tv| json_value_contains(tv, cv))),
        (serde_json::Value::Array(tarr), serde_json::Value::Array(carr)) => carr
            .iter()
            .all(|cv| tarr.iter().any(|tv| json_value_contains(tv, cv))),
        (serde_json::Value::Array(tarr), other) => {
            tarr.iter().any(|tv| json_value_contains(tv, other))
        }
        (serde_json::Value::Number(a), serde_json::Value::Number(b)) => {
            if a == b {
                true
            } else if let (Some(fa), Some(fb)) = (a.as_f64(), b.as_f64()) {
                (fa - fb).abs() < 1e-12
            } else {
                false
            }
        }
        _ => target == candidate,
    }
}

fn compute_vector_norm(v: &[f32], norm_ty: &str) -> rusqlite::Result<f64> {
    match norm_ty {
        "norm2" | "euclidean" => {
            let s: f64 = v.iter().map(|x| (*x as f64) * (*x as f64)).sum();
            Ok(s.sqrt())
        }
        "norm1" | "manhattan" => Ok(v.iter().map(|x| (*x as f64).abs()).sum()),
        "norminf" | "chebyshev" => Ok(v
            .iter()
            .map(|x| (*x as f64).abs())
            .fold(0.0_f64, f64::max)),
        _ => Err(rusqlite::Error::UserFunctionError(
            format!("TSQL_ERR_42209_16_1:The norm type '{norm_ty}' is not valid.").into(),
        )),
    }
}

pub fn round_sql_datetime(dt: NaiveDateTime) -> Result<NaiveDateTime, &'static str> {
    if !(1753..=9999).contains(&dt.date().year()) {
        return Err(
            "TSQL_ERR_242_16_3:The conversion of a varchar data type to a datetime data type resulted in an out-of-range value.",
        );
    }
    let ns = dt.time().nanosecond() as u64;
    let ms = (ns + 500_000) / 1_000_000;
    let ticks = (ms * 300 + 500) / 1000;
    let base = dt
        .date()
        .and_hms_opt(dt.time().hour(), dt.time().minute(), dt.time().second())
        .unwrap_or(dt);
    let out = if ticks >= 300 {
        base.checked_add_signed(Duration::seconds(1)).ok_or(
            "TSQL_ERR_242_16_3:The conversion of a varchar data type to a datetime data type resulted in an out-of-range value.",
        )?
    } else {
        let rounded_ms = ((ticks * 1000 + 150) / 300) as u32;
        dt.date()
            .and_hms_milli_opt(
                dt.time().hour(),
                dt.time().minute(),
                dt.time().second(),
                rounded_ms,
            )
            .unwrap_or(base)
    };
    if !(1753..=9999).contains(&out.date().year()) {
        return Err(
            "TSQL_ERR_242_16_3:The conversion of a varchar data type to a datetime data type resulted in an out-of-range value.",
        );
    }
    Ok(out)
}

pub fn round_smalldatetime(dt: NaiveDateTime) -> Result<NaiveDateTime, &'static str> {
    let base = dt
        .date()
        .and_hms_opt(dt.time().hour(), dt.time().minute(), 0)
        .unwrap_or(dt);
    let sec = dt.time().second();
    let ms = dt.time().nanosecond() / 1_000_000;
    let out = if sec > 29 || (sec == 29 && ms >= 999) {
        base.checked_add_signed(Duration::minutes(1)).ok_or(
            "TSQL_ERR_242_16_3:The conversion of a varchar data type to a smalldatetime data type resulted in an out-of-range value.",
        )?
    } else {
        base
    };
    let min_dt = NaiveDate::from_ymd_opt(1900, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    let max_dt = NaiveDate::from_ymd_opt(2079, 6, 6)
        .unwrap()
        .and_hms_opt(23, 59, 0)
        .unwrap();
    if out < min_dt || out > max_dt {
        return Err(
            "TSQL_ERR_242_16_3:The conversion of a varchar data type to a smalldatetime data type resulted in an out-of-range value.",
        );
    }
    Ok(out)
}

fn parse_datetime_plain(t: &str) -> Option<NaiveDateTime> {
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d",
        "%Y%m%d",
        "%Y/%m/%d %H:%M:%S%.f",
        "%Y/%m/%d %H:%M:%S",
        "%Y/%m/%d %H:%M",
        "%Y/%m/%d",
        "%Y.%m.%d %H:%M:%S%.f",
        "%Y.%m.%d %H:%M:%S",
        "%Y.%m.%d %H:%M",
        "%Y.%m.%d",
        "%Y-%b-%d %H:%M:%S%.f",
        "%Y-%b-%d %H:%M:%S",
        "%Y-%b-%d %H:%M",
        "%Y-%b-%d",
        "%Y/%b/%d %H:%M:%S%.f",
        "%Y/%b/%d %H:%M:%S",
        "%Y/%b/%d %H:%M",
        "%Y/%b/%d",
        "%Y-%B-%d",
        "%Y/%B/%d",
        "%d-%b-%Y %H:%M:%S%.f",
        "%d-%b-%Y %H:%M:%S",
        "%d-%b-%Y %H:%M",
        "%d-%b-%Y",
        "%d/%b/%Y %H:%M:%S%.f",
        "%d/%b/%Y %H:%M:%S",
        "%d/%b/%Y %H:%M",
        "%d/%b/%Y",
        "%b %d %Y %H:%M:%S%.f",
        "%b %d %Y %H:%M:%S",
        "%b %d %Y %H:%M",
        "%b %d %Y %I:%M:%S %p",
        "%b %d %Y %I:%M %p",
        "%b %d %Y %I:%M%p",
        "%b %d %Y",
        "%B %d %Y",
        "%b %d, %Y",
        "%B %d, %Y",
        "%d %b %Y",
        "%d %B %Y",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(t, fmt) {
            return Some(dt);
        }
        if let Ok(d) = NaiveDate::parse_from_str(t, fmt) {
            return d.and_hms_opt(0, 0, 0);
        }
    }
    for fmt in ["%H:%M:%S%.f", "%H:%M:%S", "%H:%M"] {
        if let Ok(tm) = NaiveTime::parse_from_str(t, fmt)
            && let Some(d) = NaiveDate::from_ymd_opt(1900, 1, 1)
        {
            return Some(NaiveDateTime::new(d, tm));
        }
    }
    if let Some(tm) = parse_tsql_time_flex(t)
        && let Some(d) = NaiveDate::from_ymd_opt(1900, 1, 1)
    {
        return Some(NaiveDateTime::new(d, tm));
    }
    if let Some(dt) = parse_tsql_monthname_date(t) {
        return Some(dt);
    }
    None
}

#[inline]
fn expand_tsql_2digit_year(y: i32) -> i32 {
    if y <= 49 { 2000 + y } else { 1900 + y }
}

fn parse_tsql_time_flex(raw: &str) -> Option<NaiveTime> {
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let mut is_pm: Option<bool> = None;
    let bytes = s.as_bytes();
    if bytes.len() >= 2 {
        let last2 = &bytes[bytes.len() - 2..];
        let mer = if last2.eq_ignore_ascii_case(b"am") {
            Some(false)
        } else if last2.eq_ignore_ascii_case(b"pm") {
            Some(true)
        } else {
            None
        };
        if let Some(pm) = mer {
            let before = &s[..s.len() - 2];
            if before
                .as_bytes()
                .last()
                .is_some_and(|b| b.is_ascii_digit() || b.is_ascii_whitespace())
            {
                is_pm = Some(pm);
                s = before.trim_end();
            }
        }
    }
    let (hh_str, rest) = s.split_once(':')?;
    if hh_str.is_empty() || hh_str.len() > 2 || !hh_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hh_raw: u32 = hh_str.parse().ok()?;

    let (mm, ss, ns) = if let Some((mm_str, after_colon)) = rest.split_once(':') {
        if mm_str.is_empty() || mm_str.len() > 2 || !mm_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let mm: u32 = mm_str.parse().ok()?;
        if let Some((ss_str, frac_str)) = after_colon.split_once('.') {
            if ss_str.is_empty()
                || ss_str.len() > 2
                || !ss_str.bytes().all(|b| b.is_ascii_digit())
                || frac_str.is_empty()
                || frac_str.len() > 9
                || !frac_str.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let ss: u32 = ss_str.parse().ok()?;
            let mut ns: u32 = frac_str.parse().ok()?;
            for _ in frac_str.len()..9 {
                ns *= 10;
            }
            (mm, ss, ns)
        } else if let Some((ss_str, ms_str)) = after_colon.split_once(':') {
            // SQL Server colon-millisecond notation `HH:MM:SS:fff` (up to 3 digits)
            if ss_str.is_empty()
                || ss_str.len() > 2
                || !ss_str.bytes().all(|b| b.is_ascii_digit())
                || ms_str.is_empty()
                || ms_str.len() > 3
                || !ms_str.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let ss: u32 = ss_str.parse().ok()?;
            let ms: u32 = ms_str.parse().ok()?;
            (mm, ss, ms * 1_000_000)
        } else {
            if after_colon.is_empty()
                || after_colon.len() > 2
                || !after_colon.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let ss: u32 = after_colon.parse().ok()?;
            (mm, ss, 0)
        }
    } else if let Some((mm_str, ss_str)) = rest.split_once('.') {
        // SQL Server supports `HH:MM.SS`
        if mm_str.is_empty()
            || mm_str.len() > 2
            || !mm_str.bytes().all(|b| b.is_ascii_digit())
            || ss_str.is_empty()
            || ss_str.len() > 2
            || !ss_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        (mm_str.parse().ok()?, ss_str.parse().ok()?, 0)
    } else {
        if rest.is_empty() || rest.len() > 2 || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        (rest.parse().ok()?, 0, 0)
    };

    if mm > 59 || ss > 59 {
        return None;
    }
    let hh = match is_pm {
        Some(pm) => {
            if !(1..=12).contains(&hh_raw) {
                return None;
            }
            if pm {
                if hh_raw == 12 { 12 } else { hh_raw + 12 }
            } else if hh_raw == 12 {
                0
            } else {
                hh_raw
            }
        }
        None => {
            if hh_raw > 23 {
                return None;
            }
            hh_raw
        }
    };
    NaiveTime::from_hms_nano_opt(hh, mm, ss, ns)
}

fn parse_tsql_month_token(tok: &str) -> Option<u32> {
    match tok.to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn parse_tsql_monthname_date(raw: &str) -> Option<NaiveDateTime> {
    let s = raw.trim();
    if s.is_empty() || !s.bytes().any(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    // Peel optional trailing time substring (must contain `:` and parse via parse_tsql_time_flex).
    let mut date_part = s;
    let mut time_val = NaiveTime::from_hms_opt(0, 0, 0)?;
    if s.contains(':') {
        let mut found_split = None;
        for (idx, b) in s.bytes().enumerate() {
            if b.is_ascii_whitespace() || b == b',' {
                let tail = s[idx + 1..].trim();
                if tail.contains(':') && let Some(tm) = parse_tsql_time_flex(tail) {
                    found_split = Some((s[..idx].trim_end_matches([',', ' ', '\t']), tm));
                    break;
                }
            }
        }
        let (dp, tm) = found_split?;
        date_part = dp;
        time_val = tm;
    }

    // Tokenize into ASCII alpha runs and ASCII digit runs (reject unexpected symbols other than whitespace/comma).
    let mut tokens: Vec<&str> = Vec::with_capacity(4);
    let bytes = date_part.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || b == b',' {
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            tokens.push(&date_part[start..i]);
        } else if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            tokens.push(&date_part[start..i]);
        } else {
            return None;
        }
    }
    if tokens.len() < 2 || tokens.len() > 3 {
        return None;
    }

    let mut month_opt: Option<u32> = None;
    let mut nums: Vec<(usize, i32)> = Vec::with_capacity(2);
    for tok in &tokens {
        if tok.bytes().all(|b| b.is_ascii_alphabetic()) {
            if month_opt.is_some() {
                return None;
            }
            month_opt = parse_tsql_month_token(tok);
            month_opt?;
        } else {
            if tok.len() == 3 || tok.len() > 4 {
                return None;
            }
            let val: i32 = tok.parse().ok()?;
            nums.push((tok.len(), val));
        }
    }
    let month = month_opt?;
    let (year, day) = match nums.as_slice() {
        [(len, val)] => {
            if *len != 4 {
                return None;
            }
            (*val, 1u32)
        }
        [(l1, v1), (l2, v2)] => {
            if *l1 == 4 && *l2 == 4 {
                return None;
            }
            if *l1 == 4 {
                (*v1, (*v2).try_into().ok()?)
            } else if *l2 == 4 {
                (*v2, (*v1).try_into().ok()?)
            } else {
                (expand_tsql_2digit_year(*v2), (*v1).try_into().ok()?)
            }
        }
        _ => return None,
    };
    if year <= 0 {
        return None;
    }
    let d = NaiveDate::from_ymd_opt(year, month, day)?;
    Some(NaiveDateTime::new(d, time_val))
}

fn parse_tsql_datetime_flex(raw: &str, dateformat: &str) -> Option<NaiveDateTime> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    let bytes = t.as_bytes();
    if bytes[0].is_ascii_alphabetic() {
        return parse_tsql_monthname_date(t);
    }
    let is_sep = |b: u8| b == b'-' || b == b'/' || b == b'.';
    let skip_ws = |mut idx: usize| -> usize {
        while idx < bytes.len() && (bytes[idx] == b' ' || bytes[idx] == b'\t') {
            idx += 1;
        }
        idx
    };
    let read_digits = |start: usize| -> Option<(usize, &str)> {
        let mut idx = start;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == start {
            None
        } else {
            Some((idx, &t[start..idx]))
        }
    };

    // Pure digit date forms: YYYY / YYMMDD / YYYYMMDD (+ optional whitespace + time)
    if let Some((end0, d0)) = read_digits(0)
        && (end0 == bytes.len() || bytes[end0] == b' ' || bytes[end0] == b'\t')
        && !t[end0..].trim_start().starts_with(['-', '/', '.'])
    {
        let rem = t[end0..].trim_start();
        if rem.is_empty() || rem.contains(':') {
            let tm = if rem.is_empty() {
                NaiveTime::from_hms_opt(0, 0, 0)?
            } else {
                parse_tsql_time_flex(rem)?
            };
            if d0.len() == 4 {
                let y: i32 = d0.parse().ok()?;
                if y > 0 {
                    let d = NaiveDate::from_ymd_opt(y, 1, 1)?;
                    return Some(NaiveDateTime::new(d, tm));
                }
            } else if d0.len() == 6 {
                let yy: i32 = d0[0..2].parse().ok()?;
                let mm: u32 = d0[2..4].parse().ok()?;
                let dd: u32 = d0[4..6].parse().ok()?;
                let d = NaiveDate::from_ymd_opt(expand_tsql_2digit_year(yy), mm, dd)?;
                return Some(NaiveDateTime::new(d, tm));
            } else if d0.len() == 8 {
                let yyyy: i32 = d0[0..4].parse().ok()?;
                let mm: u32 = d0[4..6].parse().ok()?;
                let dd: u32 = d0[6..8].parse().ok()?;
                if yyyy > 0 {
                    let d = NaiveDate::from_ymd_opt(yyyy, mm, dd)?;
                    return Some(NaiveDateTime::new(d, tm));
                }
            }
            return None;
        }
        return parse_tsql_monthname_date(t);
    }

    // Separated 3-part numeric dates with `-`, `/`, `.` and arbitrary horizontal whitespace around separators
    let (mut pos, p0) = read_digits(0)?;
    pos = skip_ws(pos);
    if pos >= bytes.len() || !is_sep(bytes[pos]) {
        return parse_tsql_monthname_date(t);
    }
    pos = skip_ws(pos + 1);
    let (mut pos, p1) = read_digits(pos)?;
    pos = skip_ws(pos);
    if pos >= bytes.len() || !is_sep(bytes[pos]) {
        return None;
    }
    pos = skip_ws(pos + 1);
    let (pos, p2) = read_digits(pos)?;

    for p in [p0, p1, p2] {
        if p.len() == 3 || p.len() > 4 {
            return None;
        }
    }
    let four_count = [p0, p1, p2].iter().filter(|p| p.len() == 4).count();
    if four_count > 1 {
        return None;
    }

    let rem = &t[pos..];
    let tm = if rem.is_empty() {
        NaiveTime::from_hms_opt(0, 0, 0)?
    } else if rem.starts_with([' ', '\t']) {
        parse_tsql_time_flex(rem.trim_start())?
    } else if rem.starts_with(['T', 't']) {
        // SQL Server rejects spaces immediately after 'T' or around separators when 'T' is used
        let after_t = &rem[1..];
        if after_t.starts_with(|c: char| c.is_ascii_whitespace()) {
            return None;
        }
        parse_tsql_time_flex(after_t)?
    } else {
        return None;
    };

    let n0: i32 = p0.parse().ok()?;
    let n1: i32 = p1.parse().ok()?;
    let n2: i32 = p2.parse().ok()?;
    let df = dateformat.to_ascii_lowercase();
    let d_before_m = matches!(df.as_str(), "dmy" | "ydm" | "dym");

    let (year, m_i32, d_i32) = if p0.len() == 4 {
        if d_before_m { (n0, n2, n1) } else { (n0, n1, n2) }
    } else if p1.len() == 4 {
        if d_before_m { (n1, n2, n0) } else { (n1, n0, n2) }
    } else if p2.len() == 4 {
        if d_before_m { (n2, n1, n0) } else { (n2, n0, n1) }
    } else {
        match df.as_str() {
            "dmy" => (expand_tsql_2digit_year(n2), n1, n0),
            "ymd" => (expand_tsql_2digit_year(n0), n1, n2),
            "ydm" => (expand_tsql_2digit_year(n0), n2, n1),
            "myd" => (expand_tsql_2digit_year(n1), n0, n2),
            "dym" => (expand_tsql_2digit_year(n1), n2, n0),
            _ => (expand_tsql_2digit_year(n2), n0, n1),
        }
    };
    if year <= 0 {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(year, m_i32.try_into().ok()?, d_i32.try_into().ok()?)?;
    Some(NaiveDateTime::new(date, tm))
}

pub fn parse_datetime_any(s: &str) -> Option<NaiveDateTime> {
    let t = s.trim();
    if let Some(dt) = parse_datetime_plain(t) {
        return Some(dt);
    }
    if let Some(prefix) = t.strip_suffix('Z').or_else(|| t.strip_suffix('z')) {
        return parse_datetime_plain(prefix.trim());
    }
    if let Some((prefix, _)) = crate::tz::split_trailing_tz_offset(t) {
        return parse_datetime_plain(prefix);
    }
    None
}

pub fn parse_datetime_with_dateformat(s: &str, dateformat: &str) -> Option<NaiveDateTime> {
    let t = s.trim();
    if let Some(dt) = parse_datetime_plain_with_df(t, dateformat) {
        return Some(dt);
    }
    if let Some(prefix) = t.strip_suffix('Z').or_else(|| t.strip_suffix('z')) {
        return parse_datetime_plain_with_df(prefix.trim(), dateformat);
    }
    if let Some((prefix, _)) = crate::tz::split_trailing_tz_offset(t) {
        return parse_datetime_plain_with_df(prefix, dateformat);
    }
    None
}

fn parse_datetime_plain_with_df(t: &str, dateformat: &str) -> Option<NaiveDateTime> {
    if let Some(dt) = parse_tsql_datetime_flex(t, dateformat) {
        return Some(dt);
    }
    let df_fmts: &[&str] = match dateformat.to_ascii_lowercase().as_str() {
        "dmy" => &[
            "%d/%m/%y %H:%M:%S%.f",
            "%d/%m/%y %H:%M:%S",
            "%d/%m/%y %H:%M",
            "%d-%m-%y %H:%M:%S%.f",
            "%d-%m-%y %H:%M:%S",
            "%d-%m-%y %H:%M",
            "%d.%m.%y %H:%M:%S",
            "%d.%m.%y %H:%M",
            "%d/%m/%y",
            "%d-%m-%y",
            "%d.%m.%y",
            "%d/%m/%Y %H:%M:%S%.f",
            "%d/%m/%Y %H:%M:%S",
            "%d/%m/%Y %H:%M",
            "%d-%m-%Y %H:%M:%S%.f",
            "%d-%m-%Y %H:%M:%S",
            "%d-%m-%Y %H:%M",
            "%d.%m.%Y %H:%M:%S%.f",
            "%d.%m.%Y %H:%M:%S",
            "%d.%m.%Y %H:%M",
            "%d/%m/%Y",
            "%d-%m-%Y",
            "%d.%m.%Y",
        ],
        "ymd" => &[
            "%Y/%m/%d %H:%M:%S%.f",
            "%Y/%m/%d %H:%M:%S",
            "%Y/%m/%d %H:%M",
            "%Y-%m-%d %H:%M:%S%.f",
            "%Y-%m-%d %H:%M:%S",
            "%Y-%m-%d %H:%M",
            "%Y.%m.%d %H:%M:%S%.f",
            "%Y.%m.%d %H:%M:%S",
            "%Y.%m.%d %H:%M",
            "%Y/%m/%d",
            "%Y-%m-%d",
            "%Y.%m.%d",
        ],
        "ydm" => &[
            "%Y/%d/%m %H:%M:%S%.f",
            "%Y/%d/%m %H:%M:%S",
            "%Y/%d/%m %H:%M",
            "%Y-%d-%m %H:%M:%S%.f",
            "%Y-%d-%m %H:%M:%S",
            "%Y-%d-%m %H:%M",
            "%Y.%d.%m %H:%M:%S%.f",
            "%Y.%d.%m %H:%M:%S",
            "%Y.%d.%m %H:%M",
            "%Y/%d/%m",
            "%Y-%d-%m",
            "%Y.%d.%m",
        ],
        "myd" => &[
            "%m/%Y/%d %H:%M:%S%.f",
            "%m/%Y/%d %H:%M:%S",
            "%m/%Y/%d %H:%M",
            "%m-%Y-%d %H:%M:%S%.f",
            "%m-%Y-%d %H:%M:%S",
            "%m-%Y-%d %H:%M",
            "%m/%Y/%d",
            "%m-%Y-%d",
        ],
        "dym" => &[
            "%d/%Y/%m %H:%M:%S%.f",
            "%d/%Y/%m %H:%M:%S",
            "%d/%Y/%m %H:%M",
            "%d-%Y-%m %H:%M:%S%.f",
            "%d-%Y-%m %H:%M:%S",
            "%d-%Y-%m %H:%M",
            "%d/%Y/%m",
            "%d-%Y-%m",
        ],
        _ => &[
            "%m/%d/%y %H:%M:%S%.f",
            "%m/%d/%y %H:%M:%S",
            "%m/%d/%y %H:%M",
            "%m-%d-%y %H:%M:%S%.f",
            "%m-%d-%y %H:%M:%S",
            "%m-%d-%y %H:%M",
            "%m.%d.%y %H:%M:%S",
            "%m.%d.%y %H:%M",
            "%m/%d/%y",
            "%m-%d-%y",
            "%m.%d.%y",
            "%m/%d/%Y %H:%M:%S%.f",
            "%m/%d/%Y %H:%M:%S",
            "%m/%d/%Y %H:%M",
            "%m-%d-%Y %H:%M:%S%.f",
            "%m-%d-%Y %H:%M:%S",
            "%m-%d-%Y %H:%M",
            "%m.%d.%Y %H:%M:%S%.f",
            "%m.%d.%Y %H:%M:%S",
            "%m.%d.%Y %H:%M",
            "%m/%d/%Y",
            "%m-%d-%Y",
            "%m.%d.%Y",
        ],
    };
    for fmt in df_fmts {
        if let Ok(dt) = NaiveDateTime::parse_from_str(t, fmt) {
            return Some(dt);
        }
        if let Ok(d) = NaiveDate::parse_from_str(t, fmt) {
            return d.and_hms_opt(0, 0, 0);
        }
    }
    parse_datetime_plain(t)
}

fn parse_datetime_val_with_style_fmt(
    v: ValueRef<'_>,
    style: i64,
    dateformat: &str,
) -> Option<(NaiveDateTime, i16, bool, bool)> {
    if style != 0 && matches!(v, ValueRef::Text(_)) {
        let s = value_ref_to_string(v);
        let st = s.trim();
        let date_fmts: &[&str] = match style {
            1 | 101 => &["%m/%d/%Y", "%m/%d/%y"],
            2 | 102 => &["%Y.%m.%d", "%y.%m.%d"],
            3 | 103 => &["%d/%m/%Y", "%d/%m/%y"],
            4 | 104 => &["%d.%m.%Y", "%d.%m.%y"],
            5 | 105 => &["%d-%m-%Y", "%d-%m-%y"],
            10 | 110 => &["%m-%d-%Y", "%m-%d-%y"],
            11 | 111 => &["%Y/%m/%d", "%y/%m/%d"],
            12 | 112 => &["%Y%m%d", "%y%m%d"],
            13 | 113 => &["%d %b %Y"],
            20 | 120 | 21 | 121 => &["%Y-%m-%d"],
            _ => &[],
        };
        let dt_fmts: &[&str] = match style {
            1 | 101 => &["%m/%d/%Y %H:%M:%S%.f", "%m/%d/%Y %H:%M:%S", "%m/%d/%Y %H:%M"],
            2 | 102 => &["%Y.%m.%d %H:%M:%S%.f", "%Y.%m.%d %H:%M:%S", "%Y.%m.%d %H:%M"],
            3 | 103 => &["%d/%m/%Y %H:%M:%S%.f", "%d/%m/%Y %H:%M:%S", "%d/%m/%Y %H:%M"],
            4 | 104 => &["%d.%m.%Y %H:%M:%S%.f", "%d.%m.%Y %H:%M:%S", "%d.%m.%Y %H:%M"],
            5 | 105 => &["%d-%m-%Y %H:%M:%S%.f", "%d-%m-%Y %H:%M:%S", "%d-%m-%Y %H:%M"],
            13 | 113 => &["%d %b %Y %H:%M:%S%.f", "%d %b %Y %H:%M:%S"],
            20 | 120 | 21 | 121 => &["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S"],
            _ => &[],
        };
        for fmt in dt_fmts {
            if let Ok(dt) = NaiveDateTime::parse_from_str(st, fmt) {
                return Some((dt, 0, false, false));
            }
        }
        for fmt in date_fmts {
            if let Ok(d) = NaiveDate::parse_from_str(st, fmt)
                && let Some(dt) = d.and_hms_opt(0, 0, 0)
            {
                return Some((dt, 0, false, true));
            }
        }
    }
    parse_datetime_val_fmt(v, dateformat)
}

fn parse_datetime_val(v: ValueRef<'_>) -> Option<(NaiveDateTime, i16, bool, bool)> {
    parse_datetime_val_fmt(v, "mdy")
}

fn parse_datetime_val_fmt(v: ValueRef<'_>, dateformat: &str) -> Option<(NaiveDateTime, i16, bool, bool)> {
    let epoch_1900 = NaiveDate::from_ymd_opt(1900, 1, 1)?.and_hms_opt(0, 0, 0)?;
    match v {
        ValueRef::Integer(days) => {
            let delta = Duration::try_days(days)?;
            let dt = epoch_1900.checked_add_signed(delta)?;
            Some((dt, 0, false, false))
        }
        ValueRef::Real(days_f) => {
            let ms_f = (days_f * 86_400_000.0).round();
            if !ms_f.is_finite() || ms_f < (i64::MIN as f64) || ms_f > (i64::MAX as f64) {
                return None;
            }
            let delta = Duration::try_milliseconds(ms_f as i64)?;
            let dt = epoch_1900.checked_add_signed(delta)?;
            Some((dt, 0, false, false))
        }
        ValueRef::Text(_) => {
            let s = value_ref_to_string(v);
            let st = s.trim();
            let has_off = st.ends_with('Z')
                || st.ends_with('z')
                || crate::tz::split_trailing_tz_offset(st).is_some();
            let date_only = !st.contains(':');
            if !has_off && let Some(dt) = parse_datetime_with_dateformat(st, dateformat) {
                return Some((dt, 0, false, date_only));
            }
            let (dt, off) = crate::tz::parse_datetimeoffset_any(st)?;
            Some((dt, off, has_off, date_only))
        }
        _ => None,
    }
}

fn insert_nested_json_path(
    root: &mut serde_json::Map<String, serde_json::Value>,
    dotted_key: &str,
    val: serde_json::Value,
) {
    let mut parts = dotted_key.split('.').peekable();
    let mut cur = root;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            cur.insert(part.to_string(), val);
            return;
        }
        let entry = cur
            .entry(part.to_string())
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
        if !entry.is_object() {
            *entry = serde_json::Value::Object(serde_json::Map::new());
        }
        cur = entry.as_object_mut().unwrap();
    }
}

fn format_rows_as_json_udf(spec_json: &str, rows_json: &str) -> Result<Value, String> {
    let spec: serde_json::Value =
        serde_json::from_str(spec_json).map_err(|e| format!("invalid FOR JSON spec: {e}"))?;
    let rows: Vec<serde_json::Value> =
        serde_json::from_str(rows_json).map_err(|e| format!("invalid FOR JSON rows: {e}"))?;
    if rows.is_empty() {
        return Ok(Value::Null);
    }
    let auto_mode = spec
        .get("auto_mode")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let include_nulls = spec
        .get("include_null_values")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let without_wrapper = spec
        .get("without_array_wrapper")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let chunked = spec
        .get("chunked")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let root_opt = spec.get("root").and_then(|v| v.as_str());
    let cols = spec
        .get("cols")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "missing cols in FOR JSON spec".to_string())?;

    let mut row_strs = Vec::with_capacity(rows.len());
    for row_val in rows {
        let mut cells: Vec<serde_json::Value> = if chunked {
            let chunks = row_val
                .as_array()
                .ok_or_else(|| "expected chunk array row".to_string())?;
            let mut flat = Vec::new();
            for ch in chunks {
                if let Some(a) = ch.as_array() {
                    flat.extend(a.iter().cloned());
                }
            }
            flat
        } else {
            row_val
                .as_array()
                .ok_or_else(|| "expected array row".to_string())?
                .clone()
        };
        if cells.len() < cols.len() {
            cells.resize(cols.len(), serde_json::Value::Null);
        }
        let mut obj = serde_json::Map::new();
        let mut auto_pairs: Vec<(String, serde_json::Value)> = Vec::new();
        for (idx, (col_spec, cell)) in cols.iter().zip(cells.into_iter()).enumerate() {
            if cell.is_null() && !include_nulls {
                continue;
            }
            let raw_name = col_spec.get("name").and_then(|v| v.as_str());
            let key = if auto_mode {
                raw_name
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("col_{}", idx + 1))
            } else {
                raw_name
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("col_{}", idx + 1))
            };
            let kind = col_spec
                .get("kind")
                .and_then(|v| v.as_str())
                .unwrap_or("other");
            let jv = match cell {
                serde_json::Value::Null => serde_json::Value::Null,
                serde_json::Value::Number(ref n) if kind == "bit" => {
                    let b = n
                        .as_i64()
                        .map(|i| i != 0)
                        .or_else(|| n.as_f64().map(|f| f != 0.0))
                        .unwrap_or(false);
                    serde_json::Value::Bool(b)
                }
                serde_json::Value::String(ref s) if kind == "json" => {
                    let txt = if s.starts_with(BLOB_JSON_SENTINEL) {
                        decode_json_safe_display(s)
                    } else {
                        s.clone()
                    };
                    serde_json::from_str::<serde_json::Value>(&txt)
                        .unwrap_or(serde_json::Value::String(txt))
                }
                serde_json::Value::String(ref s) if s.starts_with(BLOB_JSON_SENTINEL) => {
                    let disp = decode_json_safe_display(s);
                    serde_json::Value::String(disp)
                }
                other => other,
            };
            if auto_mode {
                auto_pairs.push((key, jv));
            } else if key.contains('.') {
                insert_nested_json_path(&mut obj, &key, jv);
            } else {
                obj.insert(key, jv);
            }
        }
        if auto_mode {
            let mut s = String::from("{");
            for (i, (k, v)) in auto_pairs.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                let k_json = serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string());
                s.push_str(&k_json);
                s.push(':');
                s.push_str(&v.to_string());
            }
            s.push('}');
            row_strs.push(s);
        } else {
            row_strs.push(serde_json::Value::Object(obj).to_string());
        }
    }

    if let Some(root_key) = root_opt {
        let inner = if without_wrapper && row_strs.len() == 1 {
            row_strs.into_iter().next().unwrap()
        } else {
            format!("[{}]", row_strs.join(","))
        };
        let rk = serde_json::to_string(root_key).unwrap_or_else(|_| "\"root\"".to_string());
        return Ok(Value::Text(format!("{{{rk}:{inner}}}")));
    }

    if without_wrapper {
        if row_strs.len() == 1 {
            return Ok(Value::Text(row_strs.into_iter().next().unwrap()));
        }
        return Ok(Value::Text(row_strs.join(",")));
    }
    Ok(Value::Text(format!("[{}]", row_strs.join(","))))
}

fn apply_dateadd(part: &str, n: i64, dt: NaiveDateTime) -> Option<NaiveDateTime> {
    let out = match part.trim().to_ascii_lowercase().as_str() {
        "year" | "yy" | "yyyy" => {
            let d = dt.date();
            let new_y64 = (d.year() as i64).checked_add(n)?;
            let new_y = i32::try_from(new_y64).ok()?;
            let new_d = NaiveDate::from_ymd_opt(new_y, d.month(), d.day().min(days_in_month(new_y, d.month())))?;
            NaiveDateTime::new(new_d, dt.time())
        }
        "quarter" | "qq" | "q" => return apply_dateadd("month", n.checked_mul(3)?, dt),
        "month" | "mm" | "m" => {
            let d = dt.date();
            let total_months = (d.year() as i64)
                .checked_mul(12)?
                .checked_add(d.month() as i64 - 1)?
                .checked_add(n)?;
            let new_y = i32::try_from(total_months.div_euclid(12)).ok()?;
            let new_m = (total_months.rem_euclid(12) + 1) as u32;
            let new_d = NaiveDate::from_ymd_opt(new_y, new_m, d.day().min(days_in_month(new_y, new_m)))?;
            NaiveDateTime::new(new_d, dt.time())
        }
        "day" | "dd" | "d" | "dayofyear" | "dy" | "y" => {
            dt.checked_add_signed(Duration::try_days(n)?)?
        }
        "week" | "wk" | "ww" => dt.checked_add_signed(Duration::try_weeks(n)?)?,
        "hour" | "hh" => dt.checked_add_signed(Duration::try_hours(n)?)?,
        "minute" | "mi" | "n" => dt.checked_add_signed(Duration::try_minutes(n)?)?,
        "second" | "ss" | "s" => dt.checked_add_signed(Duration::try_seconds(n)?)?,
        "millisecond" | "ms" => dt.checked_add_signed(Duration::try_milliseconds(n)?)?,
        "microsecond" | "mcs" => dt.checked_add_signed(Duration::microseconds(n))?,
        "nanosecond" | "ns" => dt.checked_add_signed(Duration::nanoseconds(n))?,
        _ => return None,
    };
    if !(1..=9999).contains(&out.date().year()) {
        return None;
    }
    Some(out)
}

fn apply_datediff_big(part: &str, d1: NaiveDateTime, d2: NaiveDateTime) -> Option<i64> {
    let p = part.trim().to_ascii_lowercase();
    match p.as_str() {
        "microsecond" | "mcs" => {
            let days = (d2.date() - d1.date()).num_days() as i128;
            let us1 = d1.time().num_seconds_from_midnight() as i128 * 1_000_000
                + (d1.time().nanosecond() / 1_000) as i128;
            let us2 = d2.time().num_seconds_from_midnight() as i128 * 1_000_000
                + (d2.time().nanosecond() / 1_000) as i128;
            i64::try_from(days * 86_400 * 1_000_000 + (us2 - us1)).ok()
        }
        "nanosecond" | "ns" => {
            let days = (d2.date() - d1.date()).num_days() as i128;
            let ns1 = d1.time().num_seconds_from_midnight() as i128 * 1_000_000_000
                + d1.time().nanosecond() as i128;
            let ns2 = d2.time().num_seconds_from_midnight() as i128 * 1_000_000_000
                + d2.time().nanosecond() as i128;
            i64::try_from(days * 86_400 * 1_000_000_000 + (ns2 - ns1)).ok()
        }
        _ => apply_datediff(part, d1, d2),
    }
}

fn format_message_template(template: &str, args: &[ValueRef<'_>]) -> String {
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
        "day" | "dd" | "d" | "dayofyear" | "dy" | "y" | "weekday" | "dw" | "w" => {
            Some((d2.date() - d1.date()).num_days())
        }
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
        "microsecond" | "mcs" => (d2 - d1).num_microseconds(),
        "nanosecond" | "ns" => (d2 - d1).num_nanoseconds(),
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
        "millisecond" | "ms" => Some((dt.nanosecond() / 1_000_000) as i64),
        "microsecond" | "mcs" => Some((dt.nanosecond() / 1_000) as i64),
        "nanosecond" | "ns" => Some(dt.nanosecond() as i64),
        "week" | "wk" | "ww" => {
            let jan1 = NaiveDate::from_ymd_opt(dt.year(), 1, 1)?;
            Some(((dt.ordinal0() + jan1.weekday().num_days_from_sunday()) / 7 + 1) as i64)
        }
        "dayofyear" | "dy" | "y" => Some(dt.ordinal() as i64),
        "weekday" | "dw" | "w" | "dow" => Some(dt.weekday().number_from_sunday() as i64),
        "iso_week" | "isowk" | "isoww" => Some(dt.iso_week().week() as i64),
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
        "weekday" | "dw" | "w" | "dow" => Some(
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

fn tsql_like_matches(text: &str, pat: &str, escape: Option<char>, cs: bool) -> bool {
    let t: Vec<char> = text.chars().collect();
    let tokens = compile_tsql_pattern(pat, escape);
    match_like_tokens(&t, &tokens, cs)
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

fn format_numeric_dotnet(val: ValueRef<'_>, val_s: &str, fmt: &str) -> Option<String> {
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

fn compute_soundex(s: &str) -> String {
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

fn compute_md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            *w = u32::from_le_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

fn compute_sha1(data: &[u8]) -> [u8; 20] {
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    let mut h = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn gzip_compress_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 24);
    // RFC 1952 header: ID1, ID2, CM=8 (DEFLATE), FLG=0, MTIME=0, XFL=0, OS=11 (NTFS)
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0x0b]);
    if data.is_empty() {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    } else {
        let chunks: Vec<&[u8]> = data.chunks(65535).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let is_last = idx + 1 == chunks.len();
            let len = chunk.len() as u16;
            let nlen = !len;
            out.push(if is_last { 0x01 } else { 0x00 });
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&nlen.to_le_bytes());
            out.extend_from_slice(chunk);
        }
    }
    out.extend_from_slice(&crc32_ieee(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_pos: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8], byte_pos: usize) -> Self {
        Self {
            data,
            byte_pos,
            bit_pos: 0,
        }
    }

    fn read_bit(&mut self) -> Result<u32, String> {
        if self.byte_pos >= self.data.len() {
            return Err("Unexpected EOF in deflate stream".into());
        }
        let bit = ((self.data[self.byte_pos] >> self.bit_pos) & 1) as u32;
        self.bit_pos += 1;
        if self.bit_pos == 8 {
            self.bit_pos = 0;
            self.byte_pos += 1;
        }
        Ok(bit)
    }

    fn read_bits(&mut self, count: u8) -> Result<u32, String> {
        let mut val = 0u32;
        for i in 0..count {
            val |= self.read_bit()? << i;
        }
        Ok(val)
    }

    fn align_byte(&mut self) {
        if self.bit_pos > 0 {
            self.bit_pos = 0;
            self.byte_pos += 1;
        }
    }

    fn read_u16_aligned(&mut self) -> Result<u16, String> {
        if self.byte_pos + 2 > self.data.len() {
            return Err("Unexpected EOF reading stored block header".into());
        }
        let v = u16::from_le_bytes([self.data[self.byte_pos], self.data[self.byte_pos + 1]]);
        self.byte_pos += 2;
        Ok(v)
    }
}

struct HuffTree {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl HuffTree {
    fn from_lengths(lengths: &[u8]) -> Self {
        let mut counts = [0u16; 16];
        for &l in lengths {
            if l > 0 && (l as usize) < 16 {
                counts[l as usize] += 1;
            }
        }
        let mut offs = [0u16; 16];
        let mut sum = 0u16;
        for bits in 1..16 {
            offs[bits] = sum;
            sum += counts[bits];
        }
        let mut symbols = vec![0u16; sum as usize];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 && (len as usize) < 16 {
                let idx = offs[len as usize] as usize;
                offs[len as usize] += 1;
                symbols[idx] = sym as u16;
            }
        }
        Self { counts, symbols }
    }

    fn decode(&self, br: &mut BitReader<'_>) -> Result<u16, String> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..16 {
            code |= br.read_bit()? as i32;
            let count = self.counts[len] as i32;
            if code - count < first {
                return Ok(self.symbols[(index + (code - first)) as usize]);
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err("Invalid Huffman code in deflate stream".into())
    }
}

fn inflate_deflate(data: &[u8], start_pos: usize) -> Result<Vec<u8>, String> {
    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];
    const CL_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

    let mut br = BitReader::new(data, start_pos);
    let mut out = Vec::new();
    loop {
        let bfinal = br.read_bit()?;
        let btype = br.read_bits(2)?;
        if btype == 0 {
            br.align_byte();
            let len = br.read_u16_aligned()? as usize;
            let _nlen = br.read_u16_aligned()?;
            if br.byte_pos + len > data.len() {
                return Err("Truncated stored deflate block".into());
            }
            out.extend_from_slice(&data[br.byte_pos..br.byte_pos + len]);
            br.byte_pos += len;
        } else if btype == 1 || btype == 2 {
            let (lit_tree, dist_tree) = if btype == 1 {
                let mut ll = [0u8; 288];
                ll[0..=143].fill(8);
                ll[144..=255].fill(9);
                ll[256..=279].fill(7);
                ll[280..=287].fill(8);
                let dl = [5u8; 32];
                (HuffTree::from_lengths(&ll), HuffTree::from_lengths(&dl))
            } else {
                let hlit = br.read_bits(5)? as usize + 257;
                let hdist = br.read_bits(5)? as usize + 1;
                let hclen = br.read_bits(4)? as usize + 4;
                let mut cl_lens = [0u8; 19];
                for i in 0..hclen {
                    cl_lens[CL_ORDER[i]] = br.read_bits(3)? as u8;
                }
                let cl_tree = HuffTree::from_lengths(&cl_lens);
                let total = hlit + hdist;
                let mut all_lens = Vec::with_capacity(total);
                while all_lens.len() < total {
                    let sym = cl_tree.decode(&mut br)?;
                    match sym {
                        0..=15 => all_lens.push(sym as u8),
                        16 => {
                            let rep = br.read_bits(2)? as usize + 3;
                            let prev = *all_lens.last().unwrap_or(&0);
                            all_lens.resize(all_lens.len() + rep, prev);
                        }
                        17 => {
                            let rep = br.read_bits(3)? as usize + 3;
                            all_lens.resize(all_lens.len() + rep, 0);
                        }
                        18 => {
                            let rep = br.read_bits(7)? as usize + 11;
                            all_lens.resize(all_lens.len() + rep, 0);
                        }
                        _ => return Err("Invalid code length symbol".into()),
                    }
                }
                (
                    HuffTree::from_lengths(&all_lens[..hlit]),
                    HuffTree::from_lengths(&all_lens[hlit..hlit + hdist]),
                )
            };
            loop {
                let sym = lit_tree.decode(&mut br)?;
                match sym {
                    0..=255 => out.push(sym as u8),
                    256 => break,
                    257..=285 => {
                        let idx = (sym - 257) as usize;
                        let length = LEN_BASE[idx] as usize + br.read_bits(LEN_EXTRA[idx])? as usize;
                        let d_sym = dist_tree.decode(&mut br)? as usize;
                        if d_sym >= 30 {
                            return Err("Invalid distance symbol".into());
                        }
                        let dist = DIST_BASE[d_sym] as usize + br.read_bits(DIST_EXTRA[d_sym])? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err("Invalid back-reference distance".into());
                        }
                        for _ in 0..length {
                            let b = out[out.len() - dist];
                            out.push(b);
                        }
                    }
                    _ => return Err("Invalid literal/length symbol".into()),
                }
            }
        } else {
            return Err("Invalid deflate block type".into());
        }
        if bfinal != 0 {
            break;
        }
    }
    Ok(out)
}

fn gzip_decompress(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 18 || data[0] != 0x1f || data[1] != 0x8b || data[2] != 0x08 {
        return Err("Invalid gzip header".into());
    }
    let flg = data[3];
    let mut pos = 10usize;
    if flg & 0x04 != 0 {
        if pos + 2 > data.len() {
            return Err("Truncated FEXTRA".into());
        }
        let xlen = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2 + xlen;
    }
    if flg & 0x08 != 0 {
        while pos < data.len() && data[pos] != 0 {
            pos += 1;
        }
        pos += 1;
    }
    if flg & 0x10 != 0 {
        while pos < data.len() && data[pos] != 0 {
            pos += 1;
        }
        pos += 1;
    }
    if flg & 0x02 != 0 {
        pos += 2;
    }
    if pos >= data.len() {
        return Err("Truncated gzip header".into());
    }
    inflate_deflate(data, pos)
}

struct VarianceState {
    count: u64,
    mean: f64,
    m2: f64,
}

impl Default for VarianceState {
    fn default() -> Self {
        Self {
            count: 0,
            mean: 0.0,
            m2: 0.0,
        }
    }
}

struct VarianceAgg {
    population: bool,
    stddev: bool,
}

impl Aggregate<VarianceState, Option<f64>> for VarianceAgg {
    fn init(&self, _ctx: &mut FnContext<'_>) -> rusqlite::Result<VarianceState> {
        Ok(VarianceState::default())
    }

    fn step(&self, ctx: &mut FnContext<'_>, acc: &mut VarianceState) -> rusqlite::Result<()> {
        let raw = ctx.get_raw(0);
        if matches!(raw, ValueRef::Null) {
            return Ok(());
        }
        let x = match raw {
            ValueRef::Integer(i) => i as f64,
            ValueRef::Real(f) => f,
            ValueRef::Text(t) => std::str::from_utf8(t)
                .unwrap_or("")
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0),
            _ => return Ok(()),
        };
        acc.count += 1;
        let delta = x - acc.mean;
        acc.mean += delta / (acc.count as f64);
        let delta2 = x - acc.mean;
        acc.m2 += delta * delta2;
        Ok(())
    }

    fn finalize(&self, _ctx: &mut FnContext<'_>, acc: Option<VarianceState>) -> rusqlite::Result<Option<f64>> {
        let Some(st) = acc else {
            return Ok(None);
        };
        if st.count == 0 || (!self.population && st.count < 2) {
            return Ok(None);
        }
        let denom = if self.population {
            st.count as f64
        } else {
            (st.count - 1) as f64
        };
        let var = st.m2 / denom;
        Ok(Some(if self.stddev { var.sqrt() } else { var }))
    }
}

struct IgnoreNullsWindow {
    take_first: bool,
}

impl Aggregate<VecDeque<Value>, Value> for IgnoreNullsWindow {
    fn init(&self, _ctx: &mut FnContext<'_>) -> rusqlite::Result<VecDeque<Value>> {
        Ok(VecDeque::new())
    }

    fn step(&self, ctx: &mut FnContext<'_>, acc: &mut VecDeque<Value>) -> rusqlite::Result<()> {
        acc.push_back(value_ref_to_owned(ctx.get_raw(0)));
        Ok(())
    }

    fn finalize(&self, _ctx: &mut FnContext<'_>, acc: Option<VecDeque<Value>>) -> rusqlite::Result<Value> {
        let Some(q) = acc else {
            return Ok(Value::Null);
        };
        if self.take_first {
            Ok(q.into_iter().find(|v| !matches!(v, Value::Null)).unwrap_or(Value::Null))
        } else {
            Ok(q.into_iter().rfind(|v| !matches!(v, Value::Null)).unwrap_or(Value::Null))
        }
    }
}

impl WindowAggregate<VecDeque<Value>, Value> for IgnoreNullsWindow {
    fn value(&self, acc: Option<&mut VecDeque<Value>>) -> rusqlite::Result<Value> {
        let Some(q) = acc else {
            return Ok(Value::Null);
        };
        if self.take_first {
            Ok(q.iter().find(|v| !matches!(v, Value::Null)).cloned().unwrap_or(Value::Null))
        } else {
            Ok(q.iter().rfind(|v| !matches!(v, Value::Null)).cloned().unwrap_or(Value::Null))
        }
    }

    fn inverse(&self, _ctx: &mut FnContext<'_>, acc: &mut VecDeque<Value>) -> rusqlite::Result<()> {
        acc.pop_front();
        Ok(())
    }
}

fn value_as_f64(raw: ValueRef<'_>) -> Option<f64> {
    match raw {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(i as f64),
        ValueRef::Real(f) => Some(f),
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn value_as_i64(raw: ValueRef<'_>) -> Option<i64> {
    match raw {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(i),
        ValueRef::Real(f) => Some(f as i64),
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn register_batch3_udfs(conn: &Connection) -> rusqlite::Result<()> {
    let det = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;

    conn.create_scalar_function("tsql_str", -1, det, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let Some(num) = value_as_f64(ctx.get_raw(0)) else {
            return Ok(Value::Null);
        };
        let len = if ctx.len() >= 2 {
            value_as_i64(ctx.get_raw(1)).unwrap_or(10).max(0) as usize
        } else {
            10
        };
        let dec = if ctx.len() >= 3 {
            value_as_i64(ctx.get_raw(2)).unwrap_or(0).clamp(0, 16) as usize
        } else {
            0
        };
        if len == 0 {
            return Ok(Value::Null);
        }
        let formatted = format!("{num:.dec$}");
        if formatted.len() > len {
            let int_part = formatted.split('.').next().unwrap_or("");
            if int_part.len() > len {
                return Ok(Value::Text("*".repeat(len)));
            }
            let avail_dec = len.saturating_sub(int_part.len() + 1);
            let s2 = if avail_dec > 0 && formatted.contains('.') {
                format!("{num:.avail_dec$}")
            } else {
                int_part.to_string()
            };
            return Ok(Value::Text(format!("{s2:>len$}")));
        }
        Ok(Value::Text(format!("{formatted:>len$}")))
    })?;

    conn.create_scalar_function("tsql_difference", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s1 = compute_soundex(&value_ref_to_string(ctx.get_raw(0)));
        let s2 = compute_soundex(&value_ref_to_string(ctx.get_raw(1)));
        let matches = s1.bytes().zip(s2.bytes()).filter(|(a, b)| a == b).count() as i64;
        Ok(Value::Integer(matches))
    })?;

    conn.create_scalar_function("tsql_hashbytes", -1, det, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let algo = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_uppercase();
        let is_uni = ctx.len() >= 3 && ctx.get::<i64>(2).unwrap_or(0) != 0;
        let bytes: Vec<u8> = match ctx.get_raw(1) {
            ValueRef::Blob(b) => b.to_vec(),
            other => {
                let s = value_ref_to_string(other);
                if is_uni {
                    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
                } else {
                    s.into_bytes()
                }
            }
        };
        let digest: Vec<u8> = match algo.as_str() {
            "SHA2_256" => Sha256::digest(&bytes).to_vec(),
            "SHA2_512" => Sha512::digest(&bytes).to_vec(),
            "SHA1" | "SHA" => compute_sha1(&bytes).to_vec(),
            "MD5" => compute_md5(&bytes).to_vec(),
            other => {
                return Err(tsql_udf_err(
                    8116,
                    16,
                    1,
                    format!("Argument data type varchar is invalid for argument 1 of hashbytes function ('{other}')."),
                ));
            }
        };
        Ok(Value::Blob(digest))
    })?;

    conn.create_scalar_function("tsql_compress", -1, det, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let is_uni = ctx.len() >= 2 && ctx.get::<i64>(1).unwrap_or(0) != 0;
        let bytes: Vec<u8> = match ctx.get_raw(0) {
            ValueRef::Blob(b) => b.to_vec(),
            other => {
                let s = value_ref_to_string(other);
                if is_uni {
                    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
                } else {
                    s.into_bytes()
                }
            }
        };
        Ok(Value::Blob(gzip_compress_stored(&bytes)))
    })?;

    conn.create_scalar_function("tsql_decompress", 1, det, |ctx| {
        let raw = ctx.get_raw(0);
        if matches!(raw, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let ValueRef::Blob(b) = raw else {
            return Err(tsql_udf_err(529, 16, 2, "Explicit conversion from data type varchar to varbinary(max) is not allowed."));
        };
        let out = gzip_decompress(b).map_err(|e| tsql_udf_err(532, 16, 1, e))?;
        Ok(Value::Blob(out))
    })?;

    conn.create_aggregate_function("tsql_varp", 1, det, VarianceAgg { population: true, stddev: false })?;
    conn.create_aggregate_function("tsql_var", 1, det, VarianceAgg { population: false, stddev: false })?;
    conn.create_aggregate_function("tsql_stdevp", 1, det, VarianceAgg { population: true, stddev: true })?;
    conn.create_aggregate_function("tsql_stdev", 1, det, VarianceAgg { population: false, stddev: true })?;

    conn.create_window_function("tsql_first_non_null", 1, det, IgnoreNullsWindow { take_first: true })?;
    conn.create_window_function("tsql_last_non_null", 1, det, IgnoreNullsWindow { take_first: false })?;

    conn.create_scalar_function("tsql_pi", 0, det, |_ctx| Ok(Value::Real(std::f64::consts::PI)))?;
    conn.create_scalar_function("tsql_sin", 1, det, |ctx| Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.sin())).unwrap_or(Value::Null)))?;
    conn.create_scalar_function("tsql_cos", 1, det, |ctx| Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.cos())).unwrap_or(Value::Null)))?;
    conn.create_scalar_function("tsql_tan", 1, det, |ctx| Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.tan())).unwrap_or(Value::Null)))?;
    conn.create_scalar_function("tsql_cot", 1, det, |ctx| Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(1.0 / x.tan())).unwrap_or(Value::Null)))?;
    conn.create_scalar_function("tsql_acos", 1, det, |ctx| Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.acos())).unwrap_or(Value::Null)))?;
    conn.create_scalar_function("tsql_asin", 1, det, |ctx| Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.asin())).unwrap_or(Value::Null)))?;
    conn.create_scalar_function("tsql_atan", 1, det, |ctx| Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.atan())).unwrap_or(Value::Null)))?;
    conn.create_scalar_function("tsql_atn2", 2, det, |ctx| {
        match (value_as_f64(ctx.get_raw(0)), value_as_f64(ctx.get_raw(1))) {
            (Some(y), Some(x)) => Ok(Value::Real(y.atan2(x))),
            _ => Ok(Value::Null),
        }
    })?;
    conn.create_scalar_function("tsql_degrees", 1, det, |ctx| {
        Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.to_degrees())).unwrap_or(Value::Null))
    })?;
    conn.create_scalar_function("tsql_radians", 1, det, |ctx| {
        Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.to_radians())).unwrap_or(Value::Null))
    })?;

    conn.create_scalar_function("tsql_left_shift", 2, det, |ctx| {
        match (value_as_i64(ctx.get_raw(0)), value_as_i64(ctx.get_raw(1))) {
            (Some(v), Some(n)) => Ok(Value::Integer(if n < 0 { v.wrapping_shr((-n) as u32) } else { v.wrapping_shl(n as u32) })),
            _ => Ok(Value::Null),
        }
    })?;
    conn.create_scalar_function("tsql_right_shift", 2, det, |ctx| {
        match (value_as_i64(ctx.get_raw(0)), value_as_i64(ctx.get_raw(1))) {
            (Some(v), Some(n)) => Ok(Value::Integer(if n < 0 { v.wrapping_shl((-n) as u32) } else { v.wrapping_shr(n as u32) })),
            _ => Ok(Value::Null),
        }
    })?;
    conn.create_scalar_function("tsql_get_bit", 2, det, |ctx| {
        match (value_as_i64(ctx.get_raw(0)), value_as_i64(ctx.get_raw(1))) {
            (Some(v), Some(off)) if (0..64).contains(&off) => Ok(Value::Integer((v >> off) & 1)),
            _ => Ok(Value::Null),
        }
    })?;
    conn.create_scalar_function("tsql_set_bit", -1, det, |ctx| {
        if ctx.len() < 2 {
            return Ok(Value::Null);
        }
        let Some(v) = value_as_i64(ctx.get_raw(0)) else {
            return Ok(Value::Null);
        };
        let Some(off) = value_as_i64(ctx.get_raw(1)) else {
            return Ok(Value::Null);
        };
        if !(0..64).contains(&off) {
            return Ok(Value::Null);
        }
        let bit_val = if ctx.len() >= 3 {
            value_as_i64(ctx.get_raw(2)).unwrap_or(1)
        } else {
            1
        };
        let res = if bit_val != 0 { v | (1i64 << off) } else { v & !(1i64 << off) };
        Ok(Value::Integer(res))
    })?;
    conn.create_scalar_function("tsql_bit_count", 1, det, |ctx| {
        Ok(value_as_i64(ctx.get_raw(0)).map(|v| Value::Integer(v.count_ones() as i64)).unwrap_or(Value::Null))
    })?;
    conn.create_scalar_function("tsql_pad_char", 2, det, |ctx| {
        let raw = ctx.get_raw(0);
        if matches!(raw, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let target_len = value_as_i64(ctx.get_raw(1)).unwrap_or(0).max(0) as usize;
        let mut s = value_ref_to_string(raw);
        let cur = s.chars().count();
        if cur < target_len {
            s.extend(std::iter::repeat_n(' ', target_len - cur));
        }
        Ok(Value::Text(s))
    })?;
    conn.create_scalar_function("tsql_top_limit", 1, det, |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Null => Err(tsql_udf_err(
                1060,
                15,
                1,
                "A TOP or FETCH clause contains an invalid value.",
            )),
            ValueRef::Integer(n) => {
                if n < 0 {
                    Err(tsql_udf_err(
                        1060,
                        15,
                        1,
                        "A TOP or FETCH clause can not contain a negative number.",
                    ))
                } else {
                    Ok(Value::Integer(n))
                }
            }
            ValueRef::Real(f) => {
                if !f.is_finite() || f < 0.0 || f.fract() != 0.0 || f > (i64::MAX as f64) {
                    Err(tsql_udf_err(
                        1060,
                        15,
                        1,
                        "The number of rows provided for a TOP or FETCH clause must be an integer.",
                    ))
                } else {
                    Ok(Value::Integer(f as i64))
                }
            }
            ValueRef::Text(b) => {
                let s = std::str::from_utf8(b).unwrap_or("").trim();
                match s.parse::<i64>() {
                    Ok(n) if n >= 0 => Ok(Value::Integer(n)),
                    _ => Err(tsql_udf_err(
                        1060,
                        15,
                        1,
                        "The number of rows provided for a TOP or FETCH clause must be an integer.",
                    )),
                }
            }
            ValueRef::Blob(_) => Err(tsql_udf_err(
                1060,
                15,
                1,
                "The number of rows provided for a TOP or FETCH clause must be an integer.",
            )),
        }
    })?;
    conn.create_scalar_function("tsql_err_512", 0, det, |_ctx| {
        Err::<Value, _>(tsql_udf_err(
            512,
            16,
            1,
            "Subquery returned more than 1 value. This is not permitted when the subquery follows =, !=, <, <= , >, >= or when the subquery is used as an expression.",
        ))
    })?;
    conn.create_scalar_function("tsql_bin_cmp", 2, det, |ctx| {
        let a = ctx.get_raw(0);
        let b = ctx.get_raw(1);
        if matches!(a, ValueRef::Null) || matches!(b, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let ab: &[u8] = match a {
            ValueRef::Blob(bytes) => bytes,
            ValueRef::Text(bytes) => bytes,
            _ => return Ok(Value::Integer(0)),
        };
        let bb: &[u8] = match b {
            ValueRef::Blob(bytes) => bytes,
            ValueRef::Text(bytes) => bytes,
            _ => return Ok(Value::Integer(0)),
        };
        fn trim_zero(s: &[u8]) -> &[u8] {
            let mut end = s.len();
            while end > 0 && s[end - 1] == 0 {
                end -= 1;
            }
            &s[..end]
        }
        let ord = trim_zero(ab).cmp(trim_zero(bb));
        Ok(Value::Integer(match ord {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }))
    })?;

    Ok(())
}
