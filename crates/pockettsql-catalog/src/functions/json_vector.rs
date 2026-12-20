use super::datetime::*;
use super::string_convert::*;
use super::*;

pub(super) fn register_json_format_udfs(
    conn: &Connection,
    runtime: Arc<RwLock<SessionRuntimeInfo>>,
) -> rusqlite::Result<()> {
    // 10. JSON, FORMAT, ROWVERSION, STRING_SPLIT helpers
    reg_det(conn, "tsql_json_value", 2, |ctx| {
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

    reg_det(conn, "tsql_json_query", -1, |ctx| {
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

    reg_det(conn, "tsql_isjson", -1, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let kind = if ctx.len() >= 2 {
            value_ref_to_string(ctx.get_raw(1)).trim().to_ascii_uppercase()
        } else {
            String::new()
        };
        let valid = match serde_json::from_str::<serde_json::Value>(&s) {
            Ok(v) => match kind.as_str() {
                "VALUE" => true,
                "ARRAY" => matches!(v, serde_json::Value::Array(_)),
                "OBJECT" => matches!(v, serde_json::Value::Object(_)),
                "SCALAR" => matches!(
                    v,
                    serde_json::Value::Null
                        | serde_json::Value::Bool(_)
                        | serde_json::Value::Number(_)
                        | serde_json::Value::String(_)
                ),
                _ => matches!(v, serde_json::Value::Object(_) | serde_json::Value::Array(_)),
            },
            Err(_) => false,
        };
        Ok(Value::Integer(if valid { 1 } else { 0 }))
    })?;

    reg_det(conn, "tsql_base64_encode", -1, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let bytes: Vec<u8> = match ctx.get_raw(0) {
            ValueRef::Blob(b) => b.to_vec(),
            ValueRef::Text(t) => t.to_vec(),
            other => value_ref_to_string(other).into_bytes(),
        };
        let url_safe = ctx.len() >= 2 && matches!(ctx.get_raw(1), ValueRef::Integer(n) if n != 0);
        let encoded = base64_encode_bytes(&bytes, url_safe);
        Ok(Value::Text(encoded))
    })?;

    reg_det(conn, "tsql_base64_decode", 1, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        match base64_decode_str(&s) {
            Some(bytes) => Ok(Value::Blob(bytes)),
            None => Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_9803_16_1:Invalid data for type \"Base64\".".into(),
            )),
        }
    })?;

    reg_det(conn, "tsql_format", -1, |ctx| {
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
            let chrono_fmt = match fmt.as_str() {
                "d" => "%m/%d/%Y".to_string(),
                "D" => "%A, %B %e, %Y".to_string(),
                "t" => "%l:%M %p".to_string(),
                "T" => "%l:%M:%S %p".to_string(),
                "f" => "%A, %B %e, %Y %l:%M %p".to_string(),
                "F" => "%A, %B %e, %Y %l:%M:%S %p".to_string(),
                "g" => "%m/%d/%Y %l:%M %p".to_string(),
                "G" => "%m/%d/%Y %l:%M:%S %p".to_string(),
                "s" => "%Y-%m-%dT%H:%M:%S".to_string(),
                "o" | "O" => "%Y-%m-%dT%H:%M:%S%.7f".to_string(),
                "u" => "%Y-%m-%d %H:%M:%SZ".to_string(),
                "y" | "Y" => "%B %Y".to_string(),
                _ => fmt
                    .replace('%', "%%")
                    .replace("yyyy", "%Y")
                    .replace("yy", "%y")
                    .replace("MMMM", "%B")
                    .replace("MMM", "%b")
                    .replace("MM", "%m")
                    .replace("dddd", "%A")
                    .replace("ddd", "%a")
                    .replace("dd", "%d")
                    .replace("HH", "%H")
                    .replace("hh", "%I")
                    .replace("mm", "%M")
                    .replace("ss", "%S")
                    .replace("fff", "%3f")
                    .replace("tt", "%p"),
            };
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

    reg_det(conn, "tsql_rowversion_bytes", 1, |ctx| {
        let v: i64 = ctx.get(0)?;
        Ok(Value::Blob((v as u64).to_be_bytes().to_vec()))
    })?;

    reg_det(conn, "tsql_split_json", -1, |ctx| {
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

    reg_det(conn, "tsql_openjson_iter", -1, |ctx| {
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

    reg_det(conn, "tsql_openjson_raw", -1, |ctx| {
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
    reg_fn(conn, "tsql_openjson_col", 5, move |ctx| {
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
        convert_value_with_style_fmt(&target_spec, vr, 0, &dfmt, num_ra, "")
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))
    })?;

    reg_det(conn, "tsql_eomonth", -1, |ctx| {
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
    reg_det(conn, "tsql_datetrunc", -1, move |ctx| {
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
    reg_det(conn, "tsql_serverproperty", 1, move |ctx| {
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
    reg_det(conn, "tsql_databasepropertyex", 2, move |ctx| {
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

    reg_det(conn, "tsql_checksum", -1, |ctx| {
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

    reg_det(conn, "tsql_binary_checksum", -1, |ctx| {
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

    reg_det(conn, "tsql_type_name", 1, |ctx| {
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

    reg_det(conn, "tsql_type_id", 1, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let raw = value_ref_to_string(ctx.get_raw(0));
        let clean = raw
            .trim()
            .rsplit('.')
            .next()
            .unwrap_or("")
            .trim_matches(|c| c == '[' || c == ']' || c == '"')
            .to_ascii_lowercase();
        let id: i64 = match clean.as_str() {
            "image" => 34,
            "text" => 35,
            "uniqueidentifier" => 36,
            "date" => 40,
            "time" => 41,
            "datetime2" => 42,
            "datetimeoffset" => 43,
            "tinyint" => 48,
            "smallint" => 52,
            "int" | "integer" => 56,
            "smalldatetime" => 58,
            "real" => 59,
            "money" => 60,
            "datetime" => 61,
            "float" => 62,
            "sql_variant" => 98,
            "ntext" => 99,
            "bit" => 104,
            "decimal" | "dec" => 106,
            "numeric" => 108,
            "smallmoney" => 122,
            "bigint" => 127,
            "hierarchyid" => 128,
            "geometry" => 129,
            "geography" => 130,
            "varbinary" => 165,
            "varchar" => 167,
            "binary" => 173,
            "char" => 175,
            "timestamp" | "rowversion" => 189,
            "nvarchar" => 231,
            "nchar" => 239,
            "xml" => 241,
            "sysname" => 256,
            _ => return Ok(Value::Null),
        };
        Ok(Value::Integer(id))
    })?;

    reg_det(conn, "tsql_sid_binary", 1, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        if s.eq_ignore_ascii_case("sa") || s.eq_ignore_ascii_case("dbo") {
            return Ok(Value::Blob(vec![0x01]));
        }
        let mut h = Sha256::new();
        h.update(s.to_ascii_lowercase().as_bytes());
        let d = h.finalize();
        Ok(Value::Blob(d[..16].to_vec()))
    })?;

    reg_det(conn, "tsql_json_modify", -1, |ctx| {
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

    reg_det(conn, "tsql_split_json_ord", 2, |ctx| {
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

    reg_det(conn, "tsql_json_object_typed", -1, |ctx| {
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

    reg_det(conn, "tsql_percentile_eval", 4, |ctx| {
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

    reg_det(conn, "tsql_json_contains", -1, |ctx| {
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

    reg_det(conn, "tsql_vector_norm", 2, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let v = parse_vector_f32(&value_ref_to_string(ctx.get_raw(0)), None)?;
        let norm_ty = value_ref_to_string(ctx.get_raw(1)).trim().to_ascii_lowercase();
        let val = compute_vector_norm(&v, &norm_ty)?;
        Ok(Value::Real(val))
    })?;

    reg_det(conn, "tsql_vector_normalize", 2, |ctx| {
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

    reg_det(conn, "tsql_regexp_matches_json", -1, |ctx| {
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

    reg_det(conn, "tsql_regexp_split_json", -1, |ctx| {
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

    reg_fn(conn, "tsql_tablesample_keep", 4, |ctx| {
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

    reg_det(conn, "tsql_json_array_typed", -1, |ctx| {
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

    reg_det(conn, "tsql_greatest", -1, |ctx| {
        eval_greatest_or_least(ctx, true)
    })?;

    reg_det(conn, "tsql_least", -1, |ctx| {
        eval_greatest_or_least(ctx, false)
    })?;

    reg_det(conn, "tsql_date_bucket", -1, |ctx| {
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

    reg_det(conn, "tsql_json_path_exists", 2, |ctx| {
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

    reg_det(conn, "tsql_json_object", -1, |ctx| {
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

    reg_det(conn, "tsql_json_array", -1, |ctx| {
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

    reg_det(conn, "tsql_json_object_typed", -1, |ctx| {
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

    reg_det(conn, "tsql_json_array_typed", -1, |ctx| {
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


    Ok(())
}

pub(super) fn register_sql2025_udfs(
    conn: &Connection,
    _runtime: Arc<RwLock<SessionRuntimeInfo>>,
) -> rusqlite::Result<()> {
    // 11. SQL Server 2025 functions (CURRENT_DATE, REGEXP_*, JSON/VECTOR, JSON_*AGG)
    reg_fn(conn, "tsql_current_date", 0, |_ctx| {
        Ok(Value::Text(Utc::now().date_naive().format("%Y-%m-%d").to_string()))
    })?;

    reg_det(conn, "tsql_regexp_like", -1, |ctx| {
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

    reg_det(conn, "tsql_regexp_replace", -1, |ctx| {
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

    reg_det(conn, "tsql_regexp_substr", -1, |ctx| {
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

    reg_det(conn, "tsql_regexp_instr", -1, |ctx| {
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

    reg_det(conn, "tsql_regexp_count", -1, |ctx| {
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

    reg_det(conn, "tsql_json_validate", 1, |ctx| {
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

    reg_det(conn, "tsql_vector_cast", 2, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let dims = ctx.get::<i64>(1)? as usize;
        let v = parse_vector_f32(&s, Some(dims))?;
        Ok(Value::Text(serde_json::to_string(&v).unwrap_or_else(|_| "[]".into())))
    })?;

    reg_det(conn, "tsql_vector_distance", 3, |ctx| {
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

    reg_det(conn, "tsql_json_agg_pack_val", 1, |ctx| {
        let jv = value_ref_to_serde_json(ctx.get_raw(0));
        Ok(Value::Text(serde_json::to_string(&jv).unwrap_or_else(|_| "null".into())))
    })?;

    reg_det(conn, "tsql_json_agg_pack_kv", 2, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_13641_16_1:The key name in JSON_OBJECTAGG cannot be NULL.".into(),
            ));
        }
        let k = value_ref_to_string(ctx.get_raw(0));
        let v = value_ref_to_serde_json(ctx.get_raw(1));
        Ok(Value::Text(serde_json::to_string(&(k, v)).unwrap_or_else(|_| r#"["",null]"#.into())))
    })?;

    reg_det(conn, "tsql_json_arrayagg_finalize", 2, |ctx| {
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

    reg_det(conn, "tsql_json_object_typed", -1, |ctx| {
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

    reg_det(conn, "tsql_json_array_typed", -1, |ctx| {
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

    reg_det(conn, "tsql_json_objectagg_finalize", 2, |ctx| {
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

pub(super) fn parse_vector_f32(s: &str, expected_dims: Option<usize>) -> rusqlite::Result<Vec<f32>> {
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

pub(super) fn format_rows_as_json_udf(spec_json: &str, rows_json: &str) -> Result<Value, String> {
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
        for (idx, (col_spec, cell)) in cols.iter().zip(cells).enumerate() {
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

fn base64_encode_bytes(input: &[u8], url_safe: bool) -> String {
    const STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let tbl = if url_safe { URL } else { STD };
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(tbl[((n >> 18) & 63) as usize] as char);
        out.push(tbl[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(tbl[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(tbl[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode_str(input: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            vals.push(0xFFu8);
            continue;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        vals.push(v);
    }
    if !vals.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((vals.len() / 4) * 3);
    for chunk in vals.as_chunks::<4>().0 {
        if chunk[0] == 0xFF || chunk[1] == 0xFF {
            return None;
        }
        let n0 = (chunk[0] as u32) << 18 | (chunk[1] as u32) << 12;
        out.push((n0 >> 16) as u8);
        if chunk[2] != 0xFF {
            let n1 = n0 | ((chunk[2] as u32) << 6);
            out.push(((n1 >> 8) & 0xFF) as u8);
            if chunk[3] != 0xFF {
                let n2 = n1 | (chunk[3] as u32);
                out.push((n2 & 0xFF) as u8);
            }
        }
    }
    Some(out)
}

