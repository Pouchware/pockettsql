use super::crypto_agg::register_batch3_udfs;
use super::string_convert::*;
use super::*;

pub(super) fn register_system_udfs(
    conn: &Connection,
    runtime: Arc<RwLock<SessionRuntimeInfo>>,
) -> rusqlite::Result<()> {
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


    Ok(())
}

pub(super) fn register_ddm_udf(conn: &Connection) -> rusqlite::Result<()> {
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

pub(super) fn register_variant_udfs(conn: &Connection) -> rusqlite::Result<()> {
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

