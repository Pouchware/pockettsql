use super::*;

pub(super) fn register_datetime_udfs(
    conn: &Connection,
    runtime: RuntimeSlot,
) -> rusqlite::Result<()> {
    // 2. Date/Time functions
    // GETDATE has the resolution of datetime, SYSDATETIME that of datetime2(7).
    for name in ["tsql_getdate", "tsql_getutcdate"] {
        let now = |rt: &RuntimeSlot| {
            let now = rt.with_read(|r| r.clock.statement_time());
            pockettsql_types::temporal::milliseconds_text(round_sql_datetime(now).unwrap_or(now))
        };
        let rt = runtime.clone();
        reg_volatile(conn, name, 0, move |_ctx| Ok(now(&rt)))?;
        // One time for the whole statement, so SQLite only needs it once.
        let rt = runtime.clone();
        reg_det(conn, name, 0, move |_ctx| Ok(now(&rt)))?;
    }
    let rt_sdt = runtime.clone();
    reg_volatile(conn, "tsql_sysdatetime", 0, move |_ctx| {
        let now = rt_sdt.with_read(|r| r.clock.statement_time());
        Ok(datetime2_text(now))
    })?;
    let rt_sdto = runtime.clone();
    reg_volatile(conn, "tsql_sysdatetimeoffset", 0, move |_ctx| {
        let now = rt_sdto.with_read(|r| r.clock.statement_time());
        Ok(format!("{} +00:00", datetime2_text(now)))
    })?;
    // The period columns of a temporal table take the transaction start.
    let rt_ps = runtime.clone();
    reg_fn(conn, "tsql_period_start", 1, move |ctx| {
        let scale: u32 = number_arg(ctx, 0)?;
        let tx_time = rt_ps.with_read(|r| r.clock.transaction_time());
        Ok(pockettsql_types::temporal::format_timestamp(crate::tz::round_dt_to_scale(tx_time, scale)))
    })?;
    // DATEADD keeps the type of its input, which the fourth argument names.
    reg_det(conn, "tsql_dateadd", 4, move |ctx| {
        let value = ctx.get_raw(2);
        if matches!(value, ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let part: String = ctx.get(0)?;
        let n = int_arg(ctx, 1)?;
        let spec: String = ctx.get(3)?;
        let ty = SqlType::deserialize_spec(&spec)
            .ok_or_else(|| rusqlite::Error::UserFunctionError("Invalid DATEADD type.".into()))?;
        let (dt, offset, _, _) = parse_datetime_val(value).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let state = match ty {
            SqlType::DateTime => 1,
            SqlType::SmallDateTime => 2,
            _ => 3,
        };
        let overflow = || tsql_udf_err(517, 16, state,
            format!("Adding a value to a '{}' column caused an overflow.", ty.sql_server_name()));
        // Nanoseconds round to the 100 ns resolution of the type.
        let n = if matches!(part.trim().to_ascii_lowercase().as_str(), "nanosecond" | "ns") {
            n.saturating_add(50).div_euclid(100).saturating_mul(100)
        } else {
            n
        };
        let out = apply_dateadd(&part, n, dt).ok_or_else(overflow)?;
        let text = typed_date_text(&ty, out, offset).ok_or_else(overflow)?;
        Ok(Value::Text(text))
    })?;
    reg_det(conn, "tsql_date_bucket", 5, move |ctx| {
        let (width, value, origin) = (ctx.get_raw(1), ctx.get_raw(2), ctx.get_raw(3));
        if matches!(width, ValueRef::Null) || matches!(value, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let width: i64 = number_arg(ctx, 1)?;
        if width <= 0 {
            return Err(tsql_udf_err(9834, 16, 1,
                "Invalid bucket width value passed to date_bucket function. Only positive values are allowed."));
        }
        let ty = SqlType::deserialize_spec(ctx.get_raw(4).as_str()?)
            .ok_or_else(|| rusqlite::Error::UserFunctionError("Invalid DATE_BUCKET type.".into()))?;
        // An offset only decides how the result is written.
        let read = |v| parse_datetime_val(v)
            .map(|(local, offset, ..)| (local - Duration::minutes(offset.into()), offset))
            .ok_or_else(|| tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string."));
        let (instant, offset) = read(value)?;
        let start = if matches!(origin, ValueRef::Null) {
            NaiveDate::from_ymd_opt(1900, 1, 1).unwrap_or_default().and_time(chrono::NaiveTime::MIN)
        } else {
            read(origin)?.0
        };
        let overflow = || tsql_udf_err(517, 16, 3, format!("Adding a value to a '{}' column caused an overflow.", ty.sql_server_name()));
        let bucket = date_bucket(ctx.get_raw(0).as_str()?, width, instant, start).ok_or_else(overflow)?;
        let local = bucket.checked_add_signed(Duration::minutes(offset.into())).ok_or_else(overflow)?;
        Ok(Value::Text(typed_date_text(&ty, local, offset).ok_or_else(overflow)?))
    })?;
    // Not deterministic, so that SQLite does not call it for an empty input.
    conn.create_scalar_function("tsql_datepart_error", -1, rusqlite::functions::FunctionFlags::SQLITE_UTF8, |ctx| {
        if (3..ctx.len()).any(|i| matches!(ctx.get_raw(i), ValueRef::Null)) {
            return Ok(Value::Null);
        }
        Err::<Value, _>(tsql_udf_err(ctx.get(0)?, 16, ctx.get(1)?, ctx.get::<String>(2)?))
    })?;
    reg_det(conn, "tsql_dateadd", 3, move |ctx| {
        let part: String = ctx.get(0)?;
        let n = int_arg(ctx, 1)?;
        let dt_val = ctx.get_raw(2);
        if matches!(dt_val, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let (dt, off, has_off, date_only) = parse_datetime_val(dt_val).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let p_low = part.trim().to_ascii_lowercase();
        if !matches!(
            p_low.as_str(),
            "year" | "yy" | "yyyy"
                | "quarter" | "qq" | "q"
                | "month" | "mm" | "m"
                | "day" | "dd" | "d" | "dayofyear" | "dy" | "y" | "weekday" | "dw" | "w"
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
            "year" | "yy" | "yyyy" | "quarter" | "qq" | "q" | "month" | "mm" | "m" | "day" | "dd" | "d" | "dayofyear" | "dy" | "y" | "weekday" | "dw" | "w" | "week" | "wk" | "ww"
        );
        if has_off {
            Ok(Value::Text(crate::tz::format_datetimeoffset(out, off)))
        } else if date_only && date_unit {
            Ok(Value::Text(pockettsql_types::temporal::date_text(out.date())))
        } else {
            Ok(Value::Text(pockettsql_types::temporal::milliseconds_text(out)))
        }
    })?;
    reg_det(conn, "tsql_datediff", 3, move |ctx| {
        let part: String = ctx.get(0)?;
        let v1 = ctx.get_raw(1);
        let v2 = ctx.get_raw(2);
        if matches!(v1, ValueRef::Null) || matches!(v2, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let (d1, o1, _, _) = parse_datetime_val(v1).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let (d2, o2, _, _) = parse_datetime_val(v2).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let u1 = d1 - chrono::Duration::minutes(o1 as i64);
        let u2 = d2 - chrono::Duration::minutes(o2 as i64);
        let diff = apply_datediff(&part, u1, u2).ok_or_else(|| {
            datediff_failure("datediff", &part, u1)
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
    reg_det(conn, "tsql_datediff_big", 3, move |ctx| {
        let part: String = ctx.get(0)?;
        let v1 = ctx.get_raw(1);
        let v2 = ctx.get_raw(2);
        if matches!(v1, ValueRef::Null) || matches!(v2, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let (d1, o1, _, _) = parse_datetime_val(v1).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let (d2, o2, _, _) = parse_datetime_val(v2).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        let u1 = d1 - chrono::Duration::minutes(o1 as i64);
        let u2 = d2 - chrono::Duration::minutes(o2 as i64);
        let diff = apply_datediff_big(&part, u1, u2).ok_or_else(|| {
            datediff_failure("datediff_big", &part, u1)
        })?;
        Ok(Value::Integer(diff))
    })?;
    let rt_dp = runtime.clone();
    reg_det(conn, "tsql_datepart", 2, move |ctx| {
        let part: String = ctx.get(0)?;
        let v = ctx.get_raw(1);
        if matches!(v, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let datefirst = rt_dp.with_read(|r| r.datefirst);
        let (dt, off, _, _) = parse_datetime_val(v).ok_or_else(|| {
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
        let val = apply_datepart(&part, dt, datefirst).ok_or_else(|| {
            tsql_udf_err(155, 15, 1, format!("'{part}' is not a recognized datepart option."))
        })?;
        Ok(Value::Integer(val))
    })?;
    let rt_dn = runtime.clone();
    reg_det(conn, "tsql_datetime_instant", 1, |ctx| {
        let v = ctx.get_raw(0);
        if matches!(v, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let Some((dt, ..)) = parse_datetime_val(v) else {
            return Err(tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string."));
        };
        let exact = pockettsql_types::convert::datetime_tick(dt);
        let nanos = exact.and_utc().timestamp_subsec_nanos();
        let whole = exact.format("%Y-%m-%d %H:%M:%S");
        Ok(Value::Text(if nanos.is_multiple_of(1_000_000) {
            format!("{whole}.{:03}", nanos / 1_000_000)
        } else {
            format!("{whole}.{nanos:09}")
        }))
    })?;
    reg_det(conn, "tsql_datename", 2, move |ctx| {
        let part: String = ctx.get(0)?;
        let v = ctx.get_raw(1);
        if matches!(v, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let datefirst = rt_dn.with_read(|r| r.datefirst);
        let (dt, offset, _, _) = parse_datetime_val(v).ok_or_else(|| {
            tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.")
        })?;
        if matches!(part.trim().to_ascii_lowercase().as_str(), "tzoffset" | "tz") {
            let sign = if offset < 0 { '-' } else { '+' };
            return Ok(Value::Text(format!("{sign}{:02}:{:02}", offset.abs() / 60, offset.abs() % 60)));
        }
        let val = apply_datename(&part, dt, datefirst).ok_or_else(|| {
            tsql_udf_err(155, 15, 1, format!("'{part}' is not a recognized datename option."))
        })?;
        Ok(Value::Text(val))
    })?;
    reg_det(conn, "tsql_legacy_sum", 4, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let target = if int_arg(ctx, 3)? != 0 { SqlType::DateTime } else { SqlType::SmallDateTime };
        let (Some((a, ..)), Some((b, ..))) = (parse_datetime_val(ctx.get_raw(0)), parse_datetime_val(ctx.get_raw(1))) else {
            return Err(tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string."));
        };
        let sum = pockettsql_types::convert::legacy_sum(a, b, int_arg(ctx, 2)? != 0, &target)
            .map_err(|e| tsql_udf_err(e.number, e.severity, e.state, &e.message))?;
        Ok(Value::Text(pockettsql_types::temporal::milliseconds_text(sum)))
    })?;
    // Computed columns of older files still use this form.
    reg_det(conn, "tsql_date_arith", 3, |ctx| {
        let lhs = ctx.get_raw(0);
        let rhs = ctx.get_raw(1);
        if matches!(lhs, ValueRef::Null) || matches!(rhs, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let sign: i64 = number_arg(ctx, 2)?;
        let err = || tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.");
        let epoch_1900 = NaiveDate::from_ymd_opt(1900, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let out_str = |dt: NaiveDateTime, off: i16, has_off: bool| -> Value {
            if has_off {
                Value::Text(crate::tz::format_datetimeoffset(dt, off))
            } else {
                Value::Text(pockettsql_types::temporal::milliseconds_text(dt))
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
    reg_det(conn, "tsql_datefromparts", 3, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) || matches!(ctx.get_raw(2), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let y: i32 = number_arg(ctx, 0)?;
        let m: u32 = int_arg(ctx, 1)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type date, some of the arguments have values which are not valid.")
        })?;
        let d: u32 = int_arg(ctx, 2)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type date, some of the arguments have values which are not valid.")
        })?;
        let dt = NaiveDate::from_ymd_opt(y, m, d).ok_or_else(|| {
            tsql_udf_err(289, 16, 1, "Cannot construct data type date, some of the arguments have values which are not valid.")
        })?;
        Ok(Value::Text(dt.format("%Y-%m-%d").to_string()))
    })?;
    reg_det(conn, "tsql_timefromparts", 5, |ctx| {
        for i in 0..5 {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Ok(Value::Null);
            }
        }
        let h: u32 = int_arg(ctx, 0)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 2, "Cannot construct data type time, some of the arguments have values which are not valid.")
        })?;
        let m: u32 = int_arg(ctx, 1)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 2, "Cannot construct data type time, some of the arguments have values which are not valid.")
        })?;
        let s: u32 = int_arg(ctx, 2)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 2, "Cannot construct data type time, some of the arguments have values which are not valid.")
        })?;
        let frac: i64 = number_arg(ctx, 3)?;
        let prec: i64 = number_arg(ctx, 4)?;
        if h > 23 || m > 59 || s > 59 || !valid_fraction(frac, prec) {
            return Err(tsql_udf_err(289, 16, 2, "Cannot construct data type time, some of the arguments have values which are not valid."));
        }
        if prec <= 0 {
            Ok(Value::Text(format!("{h:02}:{m:02}:{s:02}")))
        } else {
            let width = (prec as usize).min(7);
            let frac_str = format!("{frac:0>width$}");
            Ok(Value::Text(format!("{h:02}:{m:02}:{s:02}.{}", &frac_str[..width])))
        }
    })?;
    reg_det(conn, "tsql_datetime2fromparts", 8, |ctx| {
        for i in 0..8 {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Ok(Value::Null);
            }
        }
        let y: i32 = number_arg(ctx, 0)?;
        let mo: u32 = int_arg(ctx, 1)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 5, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let d: u32 = int_arg(ctx, 2)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 5, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let h: u32 = int_arg(ctx, 3)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 5, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let mi: u32 = int_arg(ctx, 4)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 5, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let s: u32 = int_arg(ctx, 5)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 5, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let frac: i64 = number_arg(ctx, 6)?;
        let prec: i64 = number_arg(ctx, 7)?;
        if !valid_fraction(frac, prec) || !(1..=9999).contains(&y) {
            return Err(tsql_udf_err(289, 16, 5, "Cannot construct data type datetime2, some of the arguments have values which are not valid."));
        }
        let nd = NaiveDate::from_ymd_opt(y, mo, d).ok_or_else(|| {
            tsql_udf_err(289, 16, 5, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let nt = chrono::NaiveTime::from_hms_opt(h, mi, s).ok_or_else(|| {
            tsql_udf_err(289, 16, 5, "Cannot construct data type datetime2, some of the arguments have values which are not valid.")
        })?;
        let dt = NaiveDateTime::new(nd, nt);
        let digits = u32::try_from(prec).unwrap_or(0).min(7);
        let nanos = frac * 10_i64.pow(9 - digits);
        Ok(Value::Text(datetime2_text(dt + Duration::nanoseconds(nanos))))
    })?;
    reg_det(conn, "tsql_datetimefromparts", 7, |ctx| {
        for i in 0..7 {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Ok(Value::Null);
            }
        }
        let y: i32 = number_arg(ctx, 0)?;
        let mo: u32 = int_arg(ctx, 1)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 3, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let d: u32 = int_arg(ctx, 2)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 3, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let h: u32 = int_arg(ctx, 3)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 3, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let mi: u32 = int_arg(ctx, 4)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 3, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let s: u32 = int_arg(ctx, 5)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 3, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let ms: i64 = number_arg(ctx, 6)?;
        if !(1753..=9999).contains(&y) || !(0..=999).contains(&ms) {
            return Err(tsql_udf_err(289, 16, 3, "Cannot construct data type datetime, some of the arguments have values which are not valid."));
        }
        let nd = NaiveDate::from_ymd_opt(y, mo, d).ok_or_else(|| {
            tsql_udf_err(289, 16, 3, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let nt = chrono::NaiveTime::from_hms_milli_opt(h, mi, s, ms as u32).ok_or_else(|| {
            tsql_udf_err(289, 16, 3, "Cannot construct data type datetime, some of the arguments have values which are not valid.")
        })?;
        let dt = NaiveDateTime::new(nd, nt);
        Ok(Value::Text(pockettsql_types::temporal::milliseconds_text(dt)))
    })?;
    reg_det(conn, "tsql_smalldatetimefromparts", 5, |ctx| {
        for i in 0..5 {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Ok(Value::Null);
            }
        }
        let y: i32 = number_arg(ctx, 0)?;
        let mo: u32 = int_arg(ctx, 1)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 4, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.")
        })?;
        let d: u32 = int_arg(ctx, 2)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 4, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.")
        })?;
        let h: u32 = int_arg(ctx, 3)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 4, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.")
        })?;
        let mi: u32 = int_arg(ctx, 4)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 4, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.")
        })?;
        if !(1900..=2079).contains(&y) || (y == 2079 && (mo > 6 || (mo == 6 && d > 6))) {
            return Err(tsql_udf_err(289, 16, 4, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid."));
        }
        let nd = NaiveDate::from_ymd_opt(y, mo, d).ok_or_else(|| {
            tsql_udf_err(289, 16, 4, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.")
        })?;
        let nt = chrono::NaiveTime::from_hms_opt(h, mi, 0).ok_or_else(|| {
            tsql_udf_err(289, 16, 4, "Cannot construct data type smalldatetime, some of the arguments have values which are not valid.")
        })?;
        let dt = NaiveDateTime::new(nd, nt);
        Ok(Value::Text(datetime2_text(dt)))
    })?;
    reg_det(conn, "tsql_datetimeoffsetfromparts", 10, |ctx| {
        for i in 0..10 {
            if matches!(ctx.get_raw(i), ValueRef::Null) {
                return Ok(Value::Null);
            }
        }
        let y: i32 = number_arg(ctx, 0)?;
        let mo: u32 = int_arg(ctx, 1)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 6, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let d: u32 = int_arg(ctx, 2)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 6, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let h: u32 = int_arg(ctx, 3)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 6, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let mi: u32 = int_arg(ctx, 4)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 6, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let s: u32 = int_arg(ctx, 5)?.try_into().map_err(|_| {
            tsql_udf_err(289, 16, 6, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let frac: i64 = number_arg(ctx, 6)?;
        let h_off: i32 = number_arg(ctx, 7)?;
        let m_off: i32 = number_arg(ctx, 8)?;
        let prec: i64 = number_arg(ctx, 9)?;
        if !(1..=9999).contains(&y)
            || !(0..=7).contains(&prec)
            || frac < 0
            || !(-14..=14).contains(&h_off)
            || !(-59..=59).contains(&m_off)
            || (h_off != 0 && m_off != 0 && h_off.signum() != m_off.signum())
        {
            return Err(tsql_udf_err(289, 16, 6, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid."));
        }
        let total_off = h_off * 60 + m_off;
        if !(-840..=840).contains(&total_off) {
            return Err(tsql_udf_err(289, 16, 6, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid."));
        }
        let max_frac = 10_i64.pow(prec as u32);
        if frac >= max_frac {
            return Err(tsql_udf_err(289, 16, 6, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid."));
        }
        let nd = NaiveDate::from_ymd_opt(y, mo, d).ok_or_else(|| {
            tsql_udf_err(289, 16, 6, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
        })?;
        let nt = chrono::NaiveTime::from_hms_opt(h, mi, s).ok_or_else(|| {
            tsql_udf_err(289, 16, 6, "Cannot construct data type datetimeoffset, some of the arguments have values which are not valid.")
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
    let rt_isdate = runtime.clone();
    reg_det(conn, "tsql_isdate", 1, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Integer(0));
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let dfmt = rt_isdate.with_read(|r| r.dateformat.clone());
        let valid = super::date_input::canonical(&s, true, false, 0, &dfmt).ok()
            .and_then(|(text, order)| parse_datetime_with_dateformat(&text, order))
            .is_some_and(|dt| dt.year() >= 1753);
        Ok(Value::Integer(i64::from(valid)))
    })?;
    // Text that a date function reads, if SQL Server accepts it. The session
    // decides the order of day and month here, because the date functions
    // also read stored values, which always have the same form.
    let rt_text = runtime;
    reg_det(conn, "tsql_date_text", 2, move |ctx| {
        if let ValueRef::Text(_) = ctx.get_raw(0) {
            let text = value_ref_to_string(ctx.get_raw(0));
            let dateformat = rt_text.with_read(|r| r.dateformat.clone());
            if text.trim().is_empty() {
                return Ok(Value::Text("1900-01-01 00:00:00.000".into()));
            }
            let unreadable = || tsql_udf_err(241, 16, 1, "Conversion failed when converting date and/or time from character string.");
            let (read, order) = super::date_input::canonical(&text, int_arg(ctx, 1)? != 0, false, 0, &dateformat)
                .map_err(|_| unreadable())?;
            let date = read.split(':').next().unwrap_or_default();
            let (value, offset, zoned, date_only) =
                parse_datetime_val_fmt(ValueRef::Text(read.as_bytes()), order).ok_or_else(unreadable)?;
            if read != text || order != "mdy" && date.contains(['-', '/', '.']) {
                return Ok(Value::Text(if zoned {
                    crate::tz::format_datetimeoffset(value, offset)
                } else if date_only {
                    pockettsql_types::temporal::date_text(value.date())
                } else {
                    datetime2_text(value)
                }));
            }
        }
        ctx.get::<Value>(0)
    })?;
    reg_det(conn, "tsql_isnumeric", 1, |ctx| {
        let numeric = match ctx.get_raw(0) {
            ValueRef::Null => false,
            // Binary is read as text, a uniqueidentifier is never a number.
            ValueRef::Blob(bytes) => bytes.len() != 16 && is_numeric(&bytes.iter().map(|b| *b as char).collect::<String>()),
            value => is_numeric(&value_ref_to_string(value)),
        };
        Ok(Value::Integer(i64::from(numeric)))
    })?;


    Ok(())
}

/// The text converts to int, float, decimal or money, or is one of the parts of
/// a number that ISNUMERIC takes, such as a lone sign or point.
fn is_numeric(text: &str) -> bool {
    // Blanks alone are no number, but control characters among them are.
    if text.contains(|c| matches!(c, '\t'..='\r')) && text.chars().all(|c| matches!(c, ' ' | '\t'..='\r')) || text == "\u{a0}" {
        return true;
    }
    let plain: String = text.chars().map(|c| match c {
        '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
        _ => c,
    }).collect();
    let number = plain.trim_start_matches([' ', '\t', '\n', '\r']).trim_end_matches([' ', '\u{b}', '\u{c}', '\u{a0}']);
    let (mut negative, mut currency, mut signed) = (false, false, false);
    let digits = number.trim_start_matches(|c| match c {
        ' ' => true,
        '+' | '-' if !signed => {
            (signed, negative) = (true, c == '-');
            true
        }
        '$' | '£' | '¤' | '¥' | '€' | '¢' | '\\' if !currency => {
            currency = true;
            true
        }
        _ => false,
    });
    if number.is_empty() {
        return false;
    }
    let whole = digits.trim_start_matches(|c: char| c.is_ascii_digit() || c == ',');
    let rest = whole.strip_prefix('.').map_or(whole, |r| r.trim_start_matches(|c: char| c.is_ascii_digit() || c == ','));
    let mantissa = &digits[..digits.len() - rest.len()];
    let has_comma = mantissa.contains(',');
    if let Some(exponent) = rest.strip_prefix(['e', 'E', 'd', 'D']) {
        let power = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        return !currency && !has_comma && mantissa.contains(|c: char| c.is_ascii_digit())
            && !power.is_empty() && power.bytes().all(|b| b.is_ascii_digit())
            && format!("{mantissa}e{exponent}").parse::<f64>().is_ok_and(f64::is_finite);
    }
    if !rest.is_empty() {
        return false;
    }
    let plain = mantissa.replace(',', "");
    if currency || has_comma {
        // Only money takes these. It counts ten-thousandths.
        let (whole, fraction) = plain.split_once('.').unwrap_or((&plain, ""));
        let units: String = whole.chars().chain(fraction.chars().chain(std::iter::repeat('0')).take(4)).collect();
        let round = fraction.as_bytes().get(4).is_some_and(|digit| *digit >= b'5');
        let limit = i128::from(i64::MAX) + i128::from(negative);
        return units.parse::<i128>().is_ok_and(|n| n + i128::from(round) <= limit);
    }
    plain.parse::<f64>().map_or(true, f64::is_finite)
}

use pockettsql_types::language::Language;
pub use pockettsql_types::temporal::{round_sql_datetime, round_smalldatetime};

fn parse_datetime_plain(t: &str) -> Option<NaiveDateTime> {
    // A session reads only the names of months in its language.
    let english = Language::current().month(1) == "January";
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
        if !english && fmt.contains(['b', 'B']) {
            continue;
        }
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

pub(super) fn parse_tsql_time_flex(raw: &str) -> Option<NaiveTime> {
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
    let (hh_str, rest) = match s.split_once(':') {
        Some(parts) => parts,
        None if is_pm.is_some() => (s, "00"),
        None => return None,
    };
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
            if hh_raw > if pm { 23 } else { 12 } || (hh_raw == 0 && pm) {
                return None;
            }
            if pm {
                if hh_raw >= 12 { hh_raw } else { hh_raw + 12 }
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

fn parse_tsql_monthname_date(raw: &str) -> Option<NaiveDateTime> {
    let s = raw.trim();
    if s.is_empty() || !s.chars().any(char::is_alphabetic) {
        return None;
    }
    // Peel optional trailing time substring (must contain `:` and parse via parse_tsql_time_flex).
    let mut date_part = s;
    let mut time_val = NaiveTime::from_hms_opt(0, 0, 0)?;
    let meridiem = s.get(s.len().saturating_sub(2)..).is_some_and(|m| m.eq_ignore_ascii_case("AM") || m.eq_ignore_ascii_case("PM"));
    if s.contains(':') || meridiem {
        let mut found_split = None;
        for (idx, b) in s.bytes().enumerate() {
            if b.is_ascii_whitespace() || b == b',' {
                let tail = s[idx + 1..].trim();
                if let Some(tm) = parse_tsql_time_flex(tail) {
                    found_split = Some((s[..idx].trim_end_matches([',', ' ', '\t']), tm));
                    break;
                }
            }
        }
        let (dp, tm) = found_split?;
        date_part = dp;
        time_val = tm;
    }

    // Words and numbers can stand together, as in `5Jan2024`.
    let mut tokens: Vec<&str> = Vec::with_capacity(4);
    for part in date_part.split(|c: char| c.is_ascii_whitespace() || c == ',') {
        let mut rest = part;
        while let Some(first) = rest.chars().next() {
            let same = |c: char| if first.is_ascii_digit() { c.is_ascii_digit() } else { c.is_alphabetic() };
            let end = rest.find(|c| !same(c)).unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            tokens.push(&rest[..end]);
            rest = &rest[end..];
        }
    }
    if tokens.len() < 2 || tokens.len() > 3 {
        return None;
    }

    let mut month_opt: Option<u32> = None;
    let mut nums: Vec<(usize, i32)> = Vec::with_capacity(2);
    for tok in &tokens {
        if tok.starts_with(char::is_alphabetic) {
            if month_opt.is_some() {
                return None;
            }
            month_opt = Language::current().month_of(tok);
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
    if t.starts_with(char::is_alphabetic) {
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
        if rem.is_empty() || rem.contains(':') || parse_tsql_time_flex(rem).is_some() {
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

/// The order of year, month and day in this text, or `None` if SQL Server
/// refuses it. `legacy` is the rule of `datetime` and `smalldatetime`: three
/// digits of a second at most and no offset. Style 0 means no style.
pub fn date_text_order<'a>(raw: &str, legacy: bool, style: i64, dateformat: &'a str) -> Option<&'a str> {
    let text = raw.trim_end_matches(' ');
    let start = text.trim_start_matches(' ');
    if start.starts_with(|c: char| c.is_whitespace()) {
        return None;
    }
    if start.is_empty() {
        return Some(dateformat);
    }
    // The Hijri calendar. An error is better than a date of the wrong calendar.
    if matches!(style, 130 | 131) {
        return None;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let offset = crate::tz::split_trailing_tz_offset(start);
    let zoned = start.ends_with(['Z', 'z']) || offset.is_some();
    let numeric = start.find(|c: char| !c.is_ascii_digit() && !matches!(c, '-' | '/' | '.')).unwrap_or(start.len());
    let (date, rest) = start.split_at(numeric);

    // 2024-01-05T10:00:00 takes every digit of the time.
    if !date.is_empty() && rest.starts_with(['T', 't']) {
        let parts: Vec<&str> = date.split('-').collect();
        let [year, month, day] = parts[..] else { return None };
        let short = |s: &str| digits(s) && (s.len() == 2 || (s.len() == 1 && !legacy));
        if !(digits(year) && year.len() == 4 && short(month) && short(day))
            || rest.starts_with('t')
            || (!legacy && start.len() != text.len())
            || (legacy && !matches!(style, 0 | 126 | 127))
        {
            return None;
        }
        let time = &rest[1..];
        let clock = time.get(..8)?.as_bytes();
        if !clock.iter().enumerate().all(|(i, b)| if matches!(i, 2 | 5) { *b == b':' } else { b.is_ascii_digit() }) {
            return None;
        }
        let mut tail = &time[8..];
        if let Some(fraction) = tail.strip_prefix('.') {
            let end = fraction.find(|c: char| !c.is_ascii_digit()).unwrap_or(fraction.len());
            if end == 0 || (legacy && end > 3) {
                return None;
            }
            tail = &fraction[end..];
        }
        let accepted = match tail {
            "" => true,
            "Z" => !legacy || style != 126,
            _ if legacy => tail.eq_ignore_ascii_case("AM") || tail.eq_ignore_ascii_case("PM"),
            _ => tail.starts_with(['+', '-']),
        };
        return accepted.then_some("ymd");
    }

    let clock = start.find(':');
    let dated = clock.is_none_or(|at| !start[..at].bytes().all(|b| b.is_ascii_digit()));
    if legacy {
        let fraction = start.rsplit(':').next().filter(|_| clock.is_some()).and_then(|s| s.split_once('.'));
        if fraction.is_some_and(|(_, f)| f.bytes().take_while(u8::is_ascii_digit).count() > 3)
            || (zoned && dated && clock.is_some())
        {
            return None;
        }
    } else if start.ends_with('z') || offset.is_some_and(|(local, _)| !local.contains(':') && !crate::tz::is_iso_date(local)) {
        return None;
    }

    // Only a numeric date with separators depends on the style.
    let parts: Vec<&str> = date.split(['-', '/', '.']).collect();
    let [first, second, third] = parts[..] else { return Some(dateformat) };
    if ![first, second, third].iter().all(|p| digits(p)) || !(rest.is_empty() || rest.starts_with([' ', '+'])) {
        return Some(dateformat);
    }
    let long = first.len() == 4 || second.len() == 4 || third.len() == 4;
    if !long {
        return match style {
            0 => Some(dateformat),
            1 | 10 => Some("mdy"),
            22 if !legacy => Some("mdy"),
            2 | 11 => Some("ymd"),
            3..=5 => Some("dmy"),
            _ => None,
        };
    }
    if !legacy && first.len() == 4 {
        return matches!(style, 0 | 20 | 21 | 23 | 25 | 102 | 111 | 120 | 121 | 126 | 127).then_some("ymd");
    }
    match style {
        0 => Some(dateformat),
        101 | 110 => Some("mdy"),
        103..=105 => Some("dmy"),
        20 | 21 | 102 | 111 | 120 | 121 if legacy => Some("mdy"),
        126 | 127 if legacy && rest.is_empty() && date.as_bytes()[4] == b'-' => Some("mdy"),
        _ => None,
    }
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

/// `2024-01-0510:30`, where the hour has no space before it.
pub(super) fn joined_hour(text: &str) -> bool {
    text.split_once(':').is_some_and(|(before, _)| {
        let digits = before.bytes().rev().take_while(u8::is_ascii_digit).count();
        digits > 3 && digits < before.trim_start().len()
    })
}

pub fn parse_datetime_with_dateformat(s: &str, dateformat: &str) -> Option<NaiveDateTime> {
    let t = s.trim();
    if joined_hour(t) {
        return None;
    }
    if let Some(dt) = parse_datetime_plain_with_df(t, dateformat) {
        // chrono reads second 60 as a leap second.
        return (dt.nanosecond() < 1_000_000_000).then_some(dt);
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
    // Another order must not read a date that the order of the session refuses.
    let mut parts = t.split([' ', 'T']).next().unwrap_or_default().split(['-', '/', '.']);
    if parts.clone().count() == 3 && parts.all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) {
        return None;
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

pub(super) fn parse_datetime_val_with_style_fmt(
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

/// Read a stored value, whose form does not depend on the session.
pub(super) fn parse_datetime_val(v: ValueRef<'_>) -> Option<(NaiveDateTime, i16, bool, bool)> {
    parse_datetime_val_fmt(v, "mdy")
}

pub(super) fn parse_datetime_val_fmt(v: ValueRef<'_>, dateformat: &str) -> Option<(NaiveDateTime, i16, bool, bool)> {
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
            if let ValueRef::Text(text) = v && matches!(dateformat, "mdy" | "ymd")
                && let Some((dt, date_only)) = pockettsql_types::temporal::read_stored(text)
            {
                return Some((dt, 0, false, date_only));
            }
            let s = value_ref_to_string(v);
            let st = s.trim();
            let has_off = st.ends_with('Z')
                || st.ends_with('z')
                || crate::tz::split_trailing_tz_offset(st).is_some();
            let date_only = !st.contains(':');
            let offset = crate::tz::split_trailing_tz_offset(st).map_or(0, |(_, offset)| offset);
            let dt = parse_datetime_with_dateformat(st, dateformat)?;
            Some((dt, offset, has_off, date_only))
        }
        _ => None,
    }
}

fn datetime2_text(dt: NaiveDateTime) -> String {
    // Equal values must have equal text, because SQLite compares the text.
    pockettsql_types::temporal::format_timestamp(dt)
}

fn valid_fraction(fraction: i64, scale: i64) -> bool {
    u32::try_from(scale).ok().and_then(|n| 10_i64.checked_pow(n)).is_some_and(|limit| (0..limit).contains(&fraction))
}

pub(super) fn apply_dateadd(part: &str, n: i64, dt: NaiveDateTime) -> Option<NaiveDateTime> {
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
        "day" | "dd" | "d" | "dayofyear" | "dy" | "y" | "weekday" | "dw" | "w" => {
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

/// A known part of a date fails only for a number that is too large.
fn datediff_failure(function: &str, part: &str, at: NaiveDateTime) -> rusqlite::Error {
    if apply_datediff(part, at, at).is_none() {
        return tsql_udf_err(155, 15, 1, format!("'{part}' is not a recognized {function} option."));
    }
    tsql_udf_err(535, 16, 0, format!(
        "The {function} function resulted in an overflow. The number of dateparts separating two date/time instances is too large. Try to use {function} with a less precise datepart."))
}

pub(super) fn apply_datediff_big(part: &str, d1: NaiveDateTime, d2: NaiveDateTime) -> Option<i64> {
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

pub(super) fn apply_datediff(part: &str, d1: NaiveDateTime, d2: NaiveDateTime) -> Option<i64> {
    // Count the crossed boundaries, not the elapsed time.
    let boundaries = |unit: i64| {
        let since_midnight = |t: NaiveDateTime|
            (i64::from(t.time().num_seconds_from_midnight()) * 1_000_000_000 + i64::from(t.time().nanosecond())) / unit;
        (d2.date() - d1.date()).num_days().checked_mul(86_400_000_000_000 / unit)?
            .checked_add(since_midnight(d2) - since_midnight(d1))
    };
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
        "millisecond" | "ms" => boundaries(1_000_000),
        "microsecond" | "mcs" => boundaries(1_000),
        "nanosecond" | "ns" => boundaries(1),
        _ => None,
    }
}

pub(super) fn apply_datepart(part: &str, dt: NaiveDateTime, datefirst: i32) -> Option<i64> {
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
            let skipped = (jan1.weekday().number_from_monday() + 7 - datefirst.clamp(1, 7).unsigned_abs()) % 7;
            Some(i64::from((dt.ordinal0() + skipped) / 7 + 1))
        }
        "dayofyear" | "dy" | "y" => Some(dt.ordinal() as i64),
        "weekday" | "dw" | "w" | "dow" => Some(dt.weekday().number_from_sunday() as i64),
        "iso_week" | "isowk" | "isoww" => Some(dt.iso_week().week() as i64),
        _ => None,
    }
}

pub(super) fn apply_datename(part: &str, dt: NaiveDateTime, datefirst: i32) -> Option<String> {
    match part.trim().to_ascii_lowercase().as_str() {
        "month" | "mm" | "m" => Some(Language::current().month(dt.month()).to_owned()),
        "weekday" | "dw" | "w" | "dow" => Some(Language::current().day(dt.weekday().num_days_from_monday()).to_owned()),
        other => apply_datepart(other, dt, datefirst).map(|v| v.to_string()),
    }
}

pub(super) fn days_in_month(year: i32, month: u32) -> u32 {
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

/// The storage text of a date or time value of type `ty`.
pub(super) fn typed_date_text(ty: &SqlType, value: NaiveDateTime, offset: i16) -> Option<String> {
    Some(match ty {
        SqlType::Date => pockettsql_types::temporal::date_text(value.date()),
        SqlType::Time(scale) => {
            let (rounded, fraction) = crate::tz::format_subsec_fraction(value, (*scale).into());
            format!("{}{fraction}", rounded.format("%H:%M:%S"))
        }
        SqlType::DateTime => pockettsql_types::temporal::milliseconds_text(round_sql_datetime(value).ok()?),
        SqlType::SmallDateTime => datetime2_text(round_smalldatetime(value).ok()?),
        SqlType::DateTimeOffset(_) => format!("{} {}{:02}:{:02}", datetime2_text(value),
            if offset < 0 { '-' } else { '+' }, offset.abs() / 60, offset.abs() % 60),
        _ => datetime2_text(value),
    })
}

/// The start of the bucket of `width` parts, counted from `origin`, that
/// holds `value`.
fn date_bucket(part: &str, width: i64, value: NaiveDateTime, origin: NaiveDateTime) -> Option<NaiveDateTime> {
    let months = match part { "year" => 12, "quarter" => 3, "month" => 1, _ => 0 };
    if months > 0 {
        let mut whole = i64::from(value.year() - origin.year()) * 12 + i64::from(value.month()) - i64::from(origin.month());
        // The last day of a short month completes the month.
        if apply_dateadd("month", whole, origin)? > value {
            whole -= 1;
        }
        let step = width.checked_mul(months)?;
        return apply_dateadd("month", whole.div_euclid(step) * step, origin);
    }
    let unit: i128 = match part {
        "week" => 604_800_000_000_000,
        "day" => 86_400_000_000_000,
        "hour" => 3_600_000_000_000,
        "minute" => 60_000_000_000,
        "second" => 1_000_000_000,
        "millisecond" => 1_000_000,
        _ => return None,
    };
    let span = value - origin;
    let nanos = i128::from(span.num_seconds()) * 1_000_000_000 + i128::from(span.subsec_nanos());
    let step = unit * i128::from(width);
    let start = nanos.div_euclid(step) * step;
    let seconds = i64::try_from(start.div_euclid(1_000_000_000)).ok()?;
    let rest = i64::try_from(start.rem_euclid(1_000_000_000)).ok()?;
    origin.checked_add_signed(Duration::try_seconds(seconds)?)?.checked_add_signed(Duration::nanoseconds(rest))
}

#[cfg(test)]
mod date_text_tests {
    use super::date_text_order;

    #[test]
    fn a_style_sets_the_order_and_refuses_other_forms() {
        let modern = |text, style| date_text_order(text, false, style, "mdy");
        let legacy = |text, style| date_text_order(text, true, style, "mdy");
        assert_eq!(modern("05.01.2024", 103), Some("dmy"));
        assert_eq!(modern("2024-01-05", 103), None);
        assert_eq!(legacy("2024-01-05", 103), Some("dmy"));
        assert_eq!(modern("05/01/24", 103), None);
        assert_eq!(modern("05/01/24", 3), Some("dmy"));
        assert_eq!(modern("5 Jan 2024", 103), Some("mdy"));
        assert_eq!(modern("20240105", 103), Some("mdy"));
        assert_eq!(modern("20240105", 130), None);
    }

    #[test]
    fn datetime_takes_three_digits_and_no_offset() {
        for (text, legacy, modern) in [
            ("2024-01-05T10:00:00.123", true, true),
            ("2024-01-05T10:00:00.1234", false, true),
            ("2024-01-05 10:00:00.1234", false, true),
            ("2024-01-05T10:00", false, false),
            ("2024-01-05T10:00:00+02:00", false, true),
            ("2024-01-05T10:00:00Z", true, true),
            ("2024-01-05 10:00:00Z", false, true),
            ("2024-1-5T10:00:00", false, true),
            (" 2024-01-05T10:00:00", true, false),
            ("2024-01-05T10:00:00é", false, false),
            ("2024-01-05Té", false, false),
        ] {
            assert_eq!(date_text_order(text, true, 0, "mdy").is_some(), legacy, "{text}");
            assert_eq!(date_text_order(text, false, 0, "mdy").is_some(), modern, "{text}");
        }
    }
}
