use super::*;
use pockettsql_types::message::{self, Argument};

const FORMAT_FAILURE: &str = "Error: 50000, Severity: -1, State: 1. (Params:). The error is printed in terse mode because there was error during formatting. Tracing, ETW, notifications etc are skipped.\r\n";

pub(super) fn register_system_udfs(
    conn: &Connection,
    runtime: RuntimeSlot,
) -> rusqlite::Result<()> {
    // 7. Runtime / Metadata Context Functions
    let rt_db = runtime.clone();
    reg_volatile(conn, "tsql_db_name", 0, move |_ctx| {
        Ok(rt_db.with_read(|rt| rt.db_name.clone()))
    })?;
    reg_det(conn, "tsql_valid_permission", 1, |ctx| {
        if ctx.get_raw(0) == ValueRef::Null {
            return Ok(Value::Integer(0));
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        let normalized: String = s.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_uppercase();
        let valid = matches!(
            normalized.as_str(),
            "ADMINISTER BULK OPERATIONS" | "ADMINISTER DATABASE BULK OPERATIONS" | "ALTER"
            | "ALTER ANY APPLICATION ROLE" | "ALTER ANY ASSEMBLY" | "ALTER ANY ASYMMETRIC KEY"
            | "ALTER ANY AVAILABILITY GROUP" | "ALTER ANY CERTIFICATE" | "ALTER ANY COLUMN ENCRYPTION KEY"
            | "ALTER ANY COLUMN MASTER KEY" | "ALTER ANY CONNECTION" | "ALTER ANY CONTRACT"
            | "ALTER ANY CREDENTIAL" | "ALTER ANY DATABASE" | "ALTER ANY DATABASE AUDIT"
            | "ALTER ANY DATABASE DDL TRIGGER" | "ALTER ANY DATABASE EVENT NOTIFICATION"
            | "ALTER ANY DATABASE EVENT SESSION" | "ALTER ANY DATABASE EVENT SESSION ADD EVENT"
            | "ALTER ANY DATABASE EVENT SESSION ADD TARGET" | "ALTER ANY DATABASE EVENT SESSION DISABLE"
            | "ALTER ANY DATABASE EVENT SESSION DROP EVENT" | "ALTER ANY DATABASE EVENT SESSION DROP TARGET"
            | "ALTER ANY DATABASE EVENT SESSION ENABLE" | "ALTER ANY DATABASE EVENT SESSION OPTION"
            | "ALTER ANY DATABASE SCOPED CONFIGURATION" | "ALTER ANY DATASPACE" | "ALTER ANY ENDPOINT"
            | "ALTER ANY EVENT NOTIFICATION" | "ALTER ANY EVENT SESSION" | "ALTER ANY EVENT SESSION ADD EVENT"
            | "ALTER ANY EVENT SESSION ADD TARGET" | "ALTER ANY EVENT SESSION DISABLE"
            | "ALTER ANY EVENT SESSION DROP EVENT" | "ALTER ANY EVENT SESSION DROP TARGET"
            | "ALTER ANY EVENT SESSION ENABLE" | "ALTER ANY EVENT SESSION OPTION"
            | "ALTER ANY EXTERNAL DATA SOURCE" | "ALTER ANY EXTERNAL FILE FORMAT" | "ALTER ANY EXTERNAL JOB"
            | "ALTER ANY EXTERNAL LANGUAGE" | "ALTER ANY EXTERNAL LIBRARY" | "ALTER ANY EXTERNAL STREAM"
            | "ALTER ANY FULLTEXT CATALOG" | "ALTER ANY LINKED SERVER" | "ALTER ANY LOGIN" | "ALTER ANY MASK"
            | "ALTER ANY MESSAGE TYPE" | "ALTER ANY REMOTE SERVICE BINDING" | "ALTER ANY ROLE"
            | "ALTER ANY ROUTE" | "ALTER ANY SCHEMA" | "ALTER ANY SECURITY POLICY"
            | "ALTER ANY SENSITIVITY CLASSIFICATION" | "ALTER ANY SERVER AUDIT" | "ALTER ANY SERVER ROLE"
            | "ALTER ANY SERVICE" | "ALTER ANY SYMMETRIC KEY" | "ALTER ANY USER" | "ALTER LEDGER"
            | "ALTER LEDGER CONFIGURATION" | "ALTER RESOURCES" | "ALTER SERVER STATE" | "ALTER SETTINGS"
            | "ALTER TRACE" | "AUTHENTICATE" | "AUTHENTICATE SERVER" | "BACKUP DATABASE" | "BACKUP LOG"
            | "CHECKPOINT" | "CONNECT" | "CONNECT ANY DATABASE" | "CONNECT REPLICATION" | "CONNECT SQL"
            | "CONTROL" | "CONTROL SERVER" | "CREATE AGGREGATE" | "CREATE ANY DATABASE"
            | "CREATE ANY DATABASE EVENT SESSION" | "CREATE ANY EVENT SESSION" | "CREATE ASSEMBLY"
            | "CREATE ASYMMETRIC KEY" | "CREATE AVAILABILITY GROUP" | "CREATE CERTIFICATE" | "CREATE CONTRACT"
            | "CREATE DATABASE" | "CREATE DATABASE DDL EVENT NOTIFICATION" | "CREATE DDL EVENT NOTIFICATION"
            | "CREATE DEFAULT" | "CREATE ENDPOINT" | "CREATE EXTERNAL LANGUAGE" | "CREATE EXTERNAL LIBRARY"
            | "CREATE FULLTEXT CATALOG" | "CREATE FUNCTION" | "CREATE LOGIN" | "CREATE MESSAGE TYPE"
            | "CREATE PROCEDURE" | "CREATE QUEUE" | "CREATE REMOTE SERVICE BINDING" | "CREATE ROLE"
            | "CREATE ROUTE" | "CREATE RULE" | "CREATE SCHEMA" | "CREATE SEQUENCE" | "CREATE SERVER ROLE"
            | "CREATE SERVICE" | "CREATE SYMMETRIC KEY" | "CREATE SYNONYM" | "CREATE TABLE"
            | "CREATE TRACE EVENT NOTIFICATION" | "CREATE TYPE" | "CREATE USER" | "CREATE VIEW"
            | "CREATE XML SCHEMA COLLECTION" | "DELETE" | "DROP ANY DATABASE EVENT SESSION"
            | "DROP ANY EVENT SESSION" | "ENABLE LEDGER" | "EXECUTE" | "EXECUTE ANY EXTERNAL ENDPOINT"
            | "EXECUTE ANY EXTERNAL SCRIPT" | "EXECUTE EXTERNAL SCRIPT" | "EXTERNAL ACCESS ASSEMBLY"
            | "IMPERSONATE" | "IMPERSONATE ANY LOGIN" | "INSERT" | "KILL DATABASE CONNECTION" | "RECEIVE"
            | "REFERENCES" | "SELECT" | "SELECT ALL USER SECURABLES" | "SEND" | "SHOWPLAN" | "SHUTDOWN"
            | "SUBSCRIBE QUERY NOTIFICATIONS" | "TAKE OWNERSHIP" | "UNMASK" | "UNSAFE ASSEMBLY" | "UPDATE"
            | "VIEW ANY COLUMN ENCRYPTION KEY DEFINITION" | "VIEW ANY COLUMN MASTER KEY DEFINITION"
            | "VIEW ANY CRYPTOGRAPHICALLY SECURED DEFINITION" | "VIEW ANY DATABASE" | "VIEW ANY DEFINITION"
            | "VIEW ANY ERROR LOG" | "VIEW ANY PERFORMANCE DEFINITION" | "VIEW ANY SECURITY DEFINITION"
            | "VIEW ANY SENSITIVITY CLASSIFICATION" | "VIEW CHANGE TRACKING"
            | "VIEW CRYPTOGRAPHICALLY SECURED DEFINITION" | "VIEW DATABASE PERFORMANCE STATE"
            | "VIEW DATABASE SECURITY AUDIT" | "VIEW DATABASE SECURITY STATE" | "VIEW DATABASE STATE"
            | "VIEW DEFINITION" | "VIEW LEDGER CONTENT" | "VIEW PERFORMANCE DEFINITION"
            | "VIEW SECURITY DEFINITION" | "VIEW SERVER PERFORMANCE STATE" | "VIEW SERVER SECURITY AUDIT"
            | "VIEW SERVER SECURITY STATE" | "VIEW SERVER STATE" | "ANY"
        );
        Ok(Value::Integer(i64::from(valid)))
    })?;
    reg_det(conn, "tsql_is_server_perm", 1, |ctx| {
        if ctx.get_raw(0) == ValueRef::Null {
            return Ok(Value::Integer(0));
        }
        let s = value_ref_to_string(ctx.get_raw(0));
        Ok(Value::Integer(i64::from(is_server_permission(&s))))
    })?;
    let rt_login1 = runtime.clone();
    reg_volatile(conn, "tsql_original_login", 0, move |_ctx| {
        Ok(rt_login1.with_read(|rt| rt.login_name.clone()))
    })?;
    let rt_sperm = runtime.clone();
    reg_volatile(conn, "tsql_has_server_perm", 1, move |ctx| {
        if ctx.get_raw(0) == ValueRef::Null {
            return Ok(Value::Integer(0));
        }
        let perm = normalize_perm_name(&value_ref_to_string(ctx.get_raw(0)));
        let has = rt_sperm.with_read(|rt| {
            if rt.impersonating_db_user {
                return false;
            }
            let login = rt.login_name.to_ascii_lowercase();
            let p = rt.principals.read();
            let is_sa = login == "sa"
                || p.memberships.iter().any(|(r, m)| r == "sysadmin" && m == &login);
            is_sa || p.has_server_permission(&login, &perm)
        });
        Ok(Value::Integer(i64::from(has)))
    })?;
    let rt_sperms_json = runtime.clone();
    reg_volatile(conn, "tsql_server_permissions_json", 0, move |_ctx| {
        let json_str = rt_sperms_json.with_read(|rt| {
            let p = rt.principals.read();
            let login = rt.login_name.to_ascii_lowercase();
            let can_see_all = if rt.impersonating_db_user {
                false
            } else {
                let is_sa = login == "sa"
                    || p.memberships.iter().any(|(r, m)| r == "sysadmin" && m == &login);
                is_sa
                    || p.has_server_permission(&login, "VIEW ANY DEFINITION")
                    || p.has_server_permission(&login, "VIEW SERVER SECURITY STATE")
                    || p.has_server_permission(&login, "CONTROL SERVER")
            };
            let mut visible_grantees: Vec<&str> = vec!["public"];
            if !rt.impersonating_db_user {
                visible_grantees.push(login.as_str());
                for (role, member) in &p.memberships {
                    if member == &login {
                        visible_grantees.push(role.as_str());
                    }
                }
            }
            let mut rows = Vec::new();
            if can_see_all || (!rt.impersonating_db_user && login == "sa") {
                rows.push(serde_json::json!({
                    "grantee_principal_id": 1,
                    "type": "COSQ",
                    "permission_name": "CONNECT SQL",
                    "state": "G",
                    "state_desc": "GRANT",
                }));
            }
            for (grantee, perm, state) in &p.server_permissions {
                if !can_see_all && !visible_grantees.contains(&grantee.as_str()) {
                    continue;
                }
                let grantee_id = p
                    .logins
                    .iter()
                    .find(|(_, name, _)| name == grantee)
                    .map(|(id, _, _)| *id)
                    .or_else(|| {
                        p.roles
                            .iter()
                            .find(|(_, name)| name == grantee)
                            .map(|(id, _)| *id)
                    });
                let Some(grantee_id) = grantee_id else {
                    continue;
                };
                let code = server_permission_code(perm).unwrap_or("    ");
                let state_desc = if *state == 'D' { "DENY" } else { "GRANT" };
                rows.push(serde_json::json!({
                    "grantee_principal_id": grantee_id,
                    "type": code,
                    "permission_name": perm,
                    "state": state.to_string(),
                    "state_desc": state_desc,
                }));
            }
            serde_json::Value::Array(rows).to_string()
        });
        Ok(Value::Text(json_str))
    })?;
    let rt_user = runtime.clone();
    reg_volatile(conn, "tsql_user_name", 0, move |_ctx| {
        Ok(rt_user.with_read(|rt| rt.current_user_name.clone()))
    })?;
    let rt_login2 = runtime.clone();
    reg_volatile(conn, "tsql_suser_sname", -1, move |ctx| {
        let rt_arc = rt_login2.get();
        let rt = rt_arc.read();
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
            ValueRef::Integer(2) => Ok(Value::Text("public".into())),
            ValueRef::Integer(id) => Ok(rt.principals.read().logins.iter()
                .find(|(login, _, _)| i64::from(*login) == id)
                .map_or(Value::Null, |(_, name, _)| Value::Text(name.clone()))),
            _ => Ok(Value::Null),
        }
    })?;
    let rt_spid = runtime.clone();
    reg_volatile(conn, "tsql_spid", 0, move |_ctx| {
        Ok(rt_spid.with_read(|rt| rt.spid as i64))
    })?;
    let rt_sess_prop = runtime.clone();
    reg_fn(conn, "tsql_session_prop", 1, move |ctx| {
        let key = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        Ok(rt_sess_prop.with_read(|rt| match key.as_str() {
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
            "open_transaction_count" => Value::Integer(rt.open_transactions.into()),
            _ => Value::Null,
        }))
    })?;
    let rt_handle = runtime.clone();
    reg_fn(conn, "tsql_sql_handle", 0, move |_| Ok(rt_handle.with_read(sql_handle)))?;
    let rt_text = runtime.clone();
    // A module and its text, or the batch of this session. An older batch is
    // not kept, so its handle has no text.
    reg_fn(conn, "tsql_sql_text", 1, move |ctx| {
        let handle = match ctx.get_raw(0) {
            ValueRef::Null => return Ok(Value::Null),
            ValueRef::Blob(b) => b,
            _ => &[],
        };
        match handle.first() {
            Some(3) if handle.len() == HANDLE_LENGTH => {
                let id = i32::from_le_bytes([handle[4], handle[5], handle[6], handle[7]]);
                Ok(Value::Text(serde_json::json!([id, null]).to_string()))
            }
            Some(2) if handle.len() == HANDLE_LENGTH => {
                let rt_arc = rt_text.get();
                Ok(crate::activity::input_with(&rt_arc, |input| batch_handle(input) == handle)
                    .map_or(Value::Null, |input| Value::Text(serde_json::json!([null, input]).to_string())))
            }
            _ => Err(tsql_udf_err(569, 16, 4, "The handle that was passed to dm_exec_sql_text was invalid.")),
        }
    })?;
    let rt_input = runtime.clone();
    reg_fn(conn, "tsql_input_buffer", 1, move |ctx| {
        let rt_arc = rt_input.get();
        Ok(match ctx.get_raw(0) {
            ValueRef::Integer(id) => u64::try_from(id).ok().and_then(|id| crate::activity::input_of(&rt_arc, id)),
            _ => None,
        })
    })?;
    let rt_sessions = runtime.clone();
    reg_fn(conn, "tsql_sessions", 0, move |_| Ok(crate::activity::sessions_json(&rt_sessions.get())))?;
    let rt_locks = runtime.clone();
    reg_fn(conn, "tsql_locks", 0, move |_| Ok(crate::activity::locks_json(&rt_locks.get())))?;
    reg_det(conn, "tsql_module_dependencies", 1, |ctx| {
        let found = pockettsql_parser::dependencies::module_dependencies(&value_ref_to_string(ctx.get_raw(0)));
        Ok(serde_json::Value::from_iter(found.iter().map(dependency_row)).to_string())
    })?;
    reg_det(conn, "tsql_expression_dependencies", 1, |ctx| {
        let (found, columns) = pockettsql_parser::dependencies::expression_dependencies(&value_ref_to_string(ctx.get_raw(0)));
        let columns = columns.iter().map(|name| serde_json::json!([0, null, null, null, name, 0, 0]));
        Ok(serde_json::Value::from_iter(found.iter().map(dependency_row).chain(columns)).to_string())
    })?;
    let rt_sc = runtime.clone();
    reg_volatile(conn, "tsql_session_context", 1, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let key = value_ref_to_string(ctx.get_raw(0));
        Ok(rt_sc.with_read(|guard| {
            guard.session_context.get(&key)
                .map_or(Value::Null, |entry| Value::Text(SqlValue::encode_variant_json(&entry.sql_type, &entry.value)))
        }))
    })?;

    // A cached expression must see the current session's temp catalog,
    // including objects recreated after statement preparation.
    let rt_temp = runtime.clone();
    reg_fn(conn, "tsql_temp_object_id", 1, move |ctx| {
        let name = value_ref_to_string(ctx.get_raw(0)).to_ascii_lowercase();
        Ok(rt_temp.with_read(|rt| rt.temp_object_ids.get(&name).copied()))
    })?;

    let rt_temp = runtime.clone();
    reg_fn(conn, "tsql_temp_object_name", 1, move |ctx| {
        let id = ctx.get::<Option<i64>>(0)?.and_then(|id| i32::try_from(id).ok());
        Ok(id.and_then(|id| rt_temp.with_read(|rt| rt.temp_object_names.get(&id).map(|name| crate::schema::temp_internal_name(name, id.into())))))
    })?;

    let rt_ci = runtime.clone();
    reg_volatile(conn, "tsql_context_info", 0, move |_ctx| {
        Ok(rt_ci.with_read(|rt| match &rt.context_info {
            Some(bytes) => Value::Blob(bytes.clone()),
            None => Value::Null,
        }))
    })?;
    let rt_hid = runtime.clone();
    let names = runtime.clone();
    reg_volatile(conn, "tsql_host_name", 0, move |_ctx| Ok(names.with_read(|rt| rt.host_name.clone())))?;
    let names = runtime.clone();
    reg_volatile(conn, "tsql_app_name", 0, move |_ctx| Ok(names.with_read(|rt| rt.app_name.clone())))?;
    reg_volatile(conn, "tsql_host_id", 0, move |_ctx| {
        Ok(Value::Text(rt_hid.with_read(|rt| rt.host_id.clone())))
    })?;
    let rt_tn = runtime.clone();
    reg_fn(conn, "tsql_trigger_nestlevel", -1, move |ctx| {
        let stack = rt_tn.with_read(|rt| rt.trigger_stack.clone());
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

    let rt_cu = runtime.clone();
    reg_fn(conn, "tsql_columns_updated", 0, move |_ctx| {
        Ok(rt_cu.with_read(|guard| match guard.trigger_updated_cols.last() {
            Some((mask, _)) => Value::Blob(mask.clone()),
            None => Value::Null,
        }))
    })?;
    let rt_upd = runtime.clone();
    reg_fn(conn, "tsql_trigger_update_col", 1, move |ctx| {
        let rt_arc = rt_upd.get();
        let guard = rt_arc.read();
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
    let rt_cs = runtime.clone();
    reg_fn(conn, "tsql_cursor_status", 2, move |ctx| {
        let s_raw = ctx.get_raw(0);
        let n_raw = ctx.get_raw(1);
        if matches!(s_raw, ValueRef::Null) || matches!(n_raw, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let scope = value_ref_to_string(s_raw).trim().to_ascii_lowercase();
        let name = value_ref_to_string(n_raw).trim().to_ascii_lowercase();
        let status = rt_cs.with_read(|rt| {
            rt.cursor_status
                .get(&(scope, name))
                .copied()
                .unwrap_or(-3)
        });
        Ok(Value::Integer(status as i64))
    })?;
    let rt_cp = runtime.clone();
    reg_volatile(conn, "tsql_connectionproperty", 1, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let prop = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        Ok(rt_cp.with_read(|rt| match prop.as_str() {
            "net_transport" | "physical_net_transport" => Value::Text("TCP".into()),
            "protocol_type" => Value::Text("TSQL".into()),
            "auth_scheme" => Value::Text("SQL".into()),
            "local_net_address" => Value::Text(rt.local_net_address.clone()),
            "local_tcp_port" => Value::Integer(rt.local_tcp_port as i64),
            "client_net_address" => Value::Text(rt.client_net_address.clone()),
            _ => Value::Null,
        }))
    })?;
    let rt_sp = runtime.clone();
    reg_volatile(conn, "tsql_sessionproperty", 1, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let opt = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_uppercase();
        let flag = rt_sp.with_read(|rt| match opt.as_str() {
            "ANSI_NULLS" => Some(rt.ansi_nulls),
            "ANSI_PADDING" => Some(rt.ansi_padding),
            "ANSI_WARNINGS" => Some(rt.ansi_warnings),
            "ARITHABORT" => Some(rt.arithabort),
            "CONCAT_NULL_YIELDS_NULL" => Some(rt.concat_null_yields_null),
            "NUMERIC_ROUNDABORT" => Some(rt.numeric_roundabort),
            "QUOTED_IDENTIFIER" => Some(rt.quoted_identifier),
            _ => None,
        });
        Ok(match flag {
            Some(b) => Value::Text(SqlValue::encode_variant_json(&SqlType::Int, &SqlValue::Int(i32::from(b)))),
            None => Value::Null,
        })
    })?;
    let rt_sid = runtime.clone();
    reg_volatile(conn, "tsql_suser_id", -1, move |ctx| {
        let rt_arc = rt_sid.get();
        let rt = rt_arc.read();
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
    let rt_ssid = runtime.clone();
    reg_volatile(conn, "tsql_suser_sid", -1, move |ctx| {
        let rt_arc = rt_ssid.get();
        let rt = rt_arc.read();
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
    let rt_srv = runtime.clone();
    reg_volatile(conn, "tsql_is_srvrolemember", -1, move |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let role = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_lowercase();
        let rt_arc = rt_srv.get();
        let rt = rt_arc.read();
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
        if !p.roles.iter().any(|(_, r)| r == &role) {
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
    reg_det(conn, "tsql_fulltextserviceproperty", 1, |ctx| {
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
    reg_fn(conn, "tsql_current_request_id", 0, |_ctx| {
        Ok(Value::Integer(1))
    })?;
    reg_math(conn, &runtime, "tsql_square", 1, |ctx| {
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
    reg_det(conn, "tsql_formatmessage", -1, |ctx| {
            if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
                return Ok(Value::Null);
            }
            let tmpl = value_ref_to_string(ctx.get_raw(0));
            let kinds = ctx.get_raw(1).as_str().unwrap_or_default().to_owned();
            let arguments: Vec<Argument<'_>> = kinds.chars().zip(2..ctx.len()).map(|(kind, i)| match (kind, ctx.get_raw(i)) {
                (_, ValueRef::Null) => Argument::Null,
                ('s', ValueRef::Integer(n)) => Argument::Small(n),
                ('i', ValueRef::Integer(n)) => Argument::Int(n),
                ('b', ValueRef::Integer(n)) => Argument::BigInt(n),
                ('v', ValueRef::Blob(bytes)) => Argument::Binary(bytes.into()),
                ('v', value) => Argument::Text(value_ref_to_string(value).into()),
                _ => Argument::Other,
            }).collect();
            // A failure does not stop the statement.
            Ok(Value::Text(message::format(&tmpl, &arguments).unwrap_or_else(|_| FORMAT_FAILURE.into())))
        },
    )?;
    let rt_evdata = runtime.clone();
    reg_fn(conn, "tsql_eventdata", 0, move |_ctx| {
        Ok(rt_evdata.with_read(|rt| match &rt.eventdata_xml {
            Some(xml) => Value::Text(xml.clone()),
            None => Value::Null,
        }))
    })?;
    let rt_appm = runtime.clone();
    reg_fn(conn, "tsql_applock_mode", 4, move |ctx| {
        let rt_arc = rt_appm.get();
        let runtime = rt_arc.read();
        let Some(call) = lock_call(ctx, &runtime, "applock_mode", ctx.get_raw(2))? else { return Ok(Value::Null) };
        Ok(Value::Text(call.locks.applock_mode(&runtime.db_name, &call.principal, &call.resource, call.owner).into()))
    })?;
    let rt_appt = runtime.clone();
    reg_fn(conn, "tsql_applock_test", 5, move |ctx| {
        let rt_arc = rt_appt.get();
        let runtime = rt_arc.read();
        let Some(call) = lock_call(ctx, &runtime, "applock_test", ctx.get_raw(3))? else { return Ok(Value::Null) };
        call.locks.applock_test(&runtime.db_name, &call.principal, &call.resource, &value_ref_to_string(ctx.get_raw(2)), call.owner)
            .map(|free| Value::Integer(free.into()))
            .ok_or_else(|| tsql_udf_err(1225, 16, 3, "An invalid application lock mode was passed to applock_test."))
    })?;
    reg_volatile(conn, "tsql_crypt_gen_random", -1, |ctx| {
        super::note_changing_value();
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
        getrandom::fill(&mut buf).map_err(|e| rusqlite::Error::UserFunctionError(e.to_string().into()))?;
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
    let rt_enc = runtime.clone();
    reg_fn(conn, "tsql_encryptbykey", -1, move |ctx| {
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
        let raw_key = rt_enc.with_read(|g| g.open_symmetric_keys.get(&key_guid).copied());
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
    let rt_dec = runtime.clone();
    reg_fn(conn, "tsql_decryptbykey", -1, move |ctx| {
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
        Ok(rt_dec.with_read(|g| match crate::tde::decrypt_by_sym_key(&g.open_symmetric_keys, ct, aad.as_deref()) {
            Some(pt) => Value::Blob(pt),
            None => Value::Null,
        }))
    })?;
    reg_fn(conn, "tsql_signbycert", -1, |ctx| {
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
    reg_fn(conn, "tsql_verifysignedbycert", 4, |ctx| {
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
    let rt_writer = runtime.clone();
    reg_fn(conn, "tsql_ct_writer", 0, move |_| {
        Ok(crate::change_tracking::transaction_name(rt_writer.with_read(|rt| rt.current_tx_id)))
    })?;
    reg_det(conn, "tsql_is_fixed", 1, |ctx| {
        Ok(ctx.get::<Option<String>>(0)?.map(|text| !pockettsql_parser::definition::calls_nondeterministic(&text)))
    })?;
    let rt_open = runtime.clone();
    reg_fn(conn, "tsql_ct_open", 0, move |_| Ok(rt_open.with_read(|rt| rt.open_transactions > 0)))?;
    let rt_context = runtime.clone();
    reg_fn(conn, "tsql_ct_context", 0, move |_| Ok(rt_context.with_read(|rt| rt.change_context.clone())))?;
    // Four empty bytes, then the number of each column.
    reg_det(conn, "tsql_ct_mask", 1, |ctx| {
        let mut columns: Vec<i32> = Vec::new();
        for id in ctx.get::<String>(0)?.split(',').filter_map(|id| id.parse().ok()) {
            if !columns.contains(&id) {
                columns.push(id);
            }
        }
        Ok(std::iter::once(0).chain(columns).flat_map(i32::to_le_bytes).collect::<Vec<u8>>())
    })?;
    reg_det(conn, "tsql_ct_in_mask", 2, |ctx| {
        let (column, mask) = (ctx.get::<Option<i64>>(0)?, ctx.get::<Option<Vec<u8>>>(1)?);
        let Some(mask) = mask else { return Ok(column.map(|_| 1)) };
        if mask.len() < 8 || mask.len() % 4 != 0 || mask[..4] != [0; 4] {
            return Err(tsql_udf_err(22101, 16, 1, concat!(
                "The value supplied for the change_columns argument of CHANGE_TRACKING_IS_COLUMN_IN_MASK function is not valid. ",
                "The value must be a bitmask returned by the CHANGETABLE(CHANGES ...) function.")));
        }
        Ok(column.map(|column| i32::from(mask.as_chunks::<4>().0.iter().skip(1)
            .any(|id| i64::from(i32::from_le_bytes(*id)) == column))))
    })?;
    let rt_txid = runtime.clone();
    reg_fn(conn, "tsql_current_transaction_id", 0, move |_ctx| {
        Ok(Value::Integer(rt_txid.with_read(|rt| rt.current_tx_id)))
    })?;

    reg_det(conn, "tsql_string_escape", 2, |ctx| {
            let v_raw = ctx.get_raw(0);
            let t_raw = ctx.get_raw(1);
            if matches!(t_raw, ValueRef::Null) {
                return Err(tsql_udf_err(8116, 16, 8, "Argument data type NULL is invalid for argument 2 of STRING_ESCAPE function."));
            }
            let esc_type = value_ref_to_string(t_raw);
            if !esc_type.trim_end_matches(' ').eq_ignore_ascii_case("json") {
                return Err(tsql_udf_err(13622, 16, 1, "An invalid value was specified for argument 2."));
            }
            if matches!(v_raw, ValueRef::Null) {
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

    reg_det(conn, "tsql_varbintohexstr", 1, |ctx| {
            let v = ctx.get_raw(0);
            let bytes = match v {
                ValueRef::Null => return Ok(Value::Null),
                ValueRef::Blob(b) => b.to_vec(),
                ValueRef::Text(t) => t.to_vec(),
                ValueRef::Integer(i) => i.to_be_bytes().to_vec(),
                ValueRef::Real(f) => f.to_be_bytes().to_vec(),
            };
            if bytes.is_empty() {
                return Ok(Value::Null);
            }
            let mut s = String::with_capacity(2 + bytes.len() * 2);
            s.push_str("0x");
            for b in bytes {
                use std::fmt::Write;
                let _ = write!(&mut s, "{b:02x}");
            }
            Ok(Value::Text(s))
        },
    )?;

    reg_det(conn, "tsql_varbintohexsubstring", 4, |ctx| {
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
            if slice.is_empty() {
                return Ok(Value::Null);
            }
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

    reg_fn(conn, "tsql_encryptbypassphrase", -1, |ctx| {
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
        let mut nonce_bytes = [0u8; 12];
        super::note_changing_value();
        getrandom::fill(&mut nonce_bytes).map_err(|e| rusqlite::Error::UserFunctionError(e.to_string().into()))?;
        let nonce = (&nonce_bytes).into();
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
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ct);
        Ok(Value::Blob(out))
    })?;

    reg_fn(conn, "tsql_decryptbypassphrase", -1, |ctx| {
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
        let Ok(nonce) = (&blob[3..15]).try_into() else { return Ok(Value::Null) };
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

    let version = runtime.with_read(|rt| rt.server_version);
    reg_det(conn, "tsql_collations", 0, move |_| {
        let rows: Vec<[String; 2]> = pockettsql_types::CollationInfo::all(version).iter()
            .map(|info| [info.name.to_owned(), info.description()]).collect();
        serde_json::to_string(&rows).map(Value::Text).map_err(|e| tsql_udf_err(50000, 16, 1, e.to_string()))
    })?;
    reg_det(conn, "tsql_collation_variant", 2, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let name = value_ref_to_string(ctx.get_raw(0));
        let known = pockettsql_types::CollationInfo::find(&name).filter(|info| info.name.eq_ignore_ascii_case(name.trim_end()));
        let Some(info) = known else { return Ok(Value::Null) };
        let (ty, value) = match value_ref_to_string(ctx.get_raw(1)).trim_end().to_ascii_uppercase().as_str() {
            "CODEPAGE" => (SqlType::Int, SqlValue::Int(info.code_page.into())),
            "LCID" => (SqlType::Int, SqlValue::Int(info.lcid.cast_signed())),
            "COMPARISONSTYLE" => (SqlType::Int, SqlValue::Int(info.comparison_style())),
            "VERSION" => (SqlType::TinyInt, SqlValue::TinyInt(info.version)),
            "SORTID" => (SqlType::TinyInt, SqlValue::TinyInt(info.wire()[4])),
            "TDSCOLLATION" => (SqlType::Binary(5), SqlValue::Binary(info.wire().to_vec())),
            "NAME" => (SqlType::NVarChar(Some(128)), SqlValue::String(info.name.to_owned())),
            _ => return Ok(Value::Null),
        };
        Ok(Value::Text(SqlValue::encode_variant_json(&ty, &value)))
    })?;
    reg_det(conn, "tsql_collationproperty", 2, |ctx| {
            let c_raw = ctx.get_raw(0);
            let p_raw = ctx.get_raw(1);
            if matches!(c_raw, ValueRef::Null) || matches!(p_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let name = value_ref_to_string(c_raw);
            let Some(info) = pockettsql_types::CollationInfo::find(&name) else { return Ok(Value::Null) };
            let prop = value_ref_to_string(p_raw).trim().to_ascii_uppercase();
            let out = match prop.as_str() {
                "CODEPAGE" => Value::Integer(info.code_page.into()),
                "LCID" => Value::Integer(info.lcid.into()),
                "COMPARISONSTYLE" => Value::Integer(info.comparison_style().into()),
                "VERSION" => Value::Integer(info.version.into()),
                "TDSCOLLATION" => Value::Blob(info.wire().to_vec()),
                _ => Value::Null,
            };
            Ok(out)
        },
    )?;

    reg_det(conn, "tsql_assemblyproperty", 2, |_ctx| Ok(Value::Null),
    )?;

    // Check intermediate values before an outer expression can mask overflow.
    let options = runtime.clone();
    reg_det(conn, "tsql_checked_int", 1, move |ctx| {
        match ctx.get_raw(0) {
            ValueRef::Integer(i) if i32::try_from(i).is_err() => {
                if options.with_write(|g| g.suppress_arithmetic(8115)) {
                    return Ok(Value::Null);
                }
                Err(tsql_udf_err(8115, 16, 2, "Arithmetic overflow error converting expression to data type int."))
            }
            _ => ctx.get::<Value>(0),
        }
    })?;

    let options = runtime.clone();
    reg_det(conn, "tsql_checked_small", 2, move |ctx| {
        let (name, range) = if ctx.get::<bool>(1)? { ("tinyint", 0..=255) } else { ("smallint", -32_768..=32_767) };
        match ctx.get_raw(0) {
            ValueRef::Integer(i) if !range.contains(&i) => {
                if options.with_write(|g| g.suppress_arithmetic(8115)) {
                    return Ok(Value::Null);
                }
                Err(tsql_udf_err(8115, 16, 2, format!("Arithmetic overflow error converting expression to data type {name}.")))
            }
            _ => ctx.get::<Value>(0),
        }
    })?;

    // SQLite ABS fails on i64::MIN before the outer result guard can
    // apply SQL Server's session policy. Check the original operand once.
    let options = runtime.clone();
    reg_det(conn, "tsql_abs_bigint", 1, move |ctx| {
        let Some(value) = ctx.get::<Option<i64>>(0)? else { return Ok(Value::Null) };
        if let Some(n) = value.checked_abs() { return Ok(Value::Integer(n)); }
        if options.with_write(|g| g.suppress_arithmetic(8115)) { return Ok(Value::Null); }
        Err(tsql_udf_err(8115, 16, 2, "Arithmetic overflow error converting expression to data type bigint."))
    })?;

    // SQLite promotes overflowing integer arithmetic to REAL. Converting that
    // back to i64 would silently clamp the result at an endpoint.
    let options = runtime.clone();
    reg_det(conn, "tsql_checked_bigint", 1, move |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Real(_)) {
            if options.with_write(|g| g.suppress_arithmetic(8115)) {
                return Ok(Value::Null);
            }
            return Err(tsql_udf_err(8115, 16, 2, "Arithmetic overflow error converting expression to data type bigint."));
        }
        ctx.get::<Value>(0)
    })?;

    for (name, remainder) in [("tsql_idiv", false), ("tsql_imod", true)] {
        let options = runtime.clone();
        reg_det(conn, name, -1, move |ctx| {
            let wide = match ctx.len() {
                2 => true, // Legacy plans omit operand width.
                3 => ctx.get::<bool>(2)?,
                _ => return Err(rusqlite::Error::InvalidParameterCount(ctx.len(), 3)),
            };
            let (Some(a), Some(b)) = (ctx.get::<Option<i64>>(0)?, ctx.get::<Option<i64>>(1)?) else {
                return Ok(Value::Null);
            };
            match pockettsql_types::integer_div_rem(a, b, wide, remainder) {
                Ok(value) => Ok(Value::Integer(value)),
                Err(e) if options.with_write(|g| g.suppress_arithmetic(e.number)) => Ok(Value::Null),
                Err(e) => Err(tsql_udf_err(e.number, e.severity, e.state, &e.message)),
            }
        })?;
    }

    Ok(())
}

pub(super) fn register_ddm_udf(conn: &Connection) -> rusqlite::Result<()> {
    reg_det(conn, "tsql_mask_value", 3, |ctx| {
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

    Ok(())
}

pub(super) fn register_variant_udfs(conn: &Connection) -> rusqlite::Result<()> {
    reg_det(conn, "tsql_variant_pack", 2, |ctx| {
            let raw = ctx.get_raw(1);
            if matches!(raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let spec = value_ref_to_string(ctx.get_raw(0));
            let base_ty = SqlType::deserialize_spec(&spec).ok_or_else(||
                rusqlite::Error::UserFunctionError("Invalid sql_variant type descriptor".into()))?;
            let inner = match raw {
                ValueRef::Integer(i) if base_ty.is_numeric() => SqlValue::BigInt(i)
                    .coerce_numeric(&base_ty)
                    .map_err(|e| rusqlite::Error::UserFunctionError(format!(
                        "TSQL_ERR_{}_{}_{}:{}", e.number, e.severity, e.state, e.message
                    ).into()))?,
                ValueRef::Integer(i) => SqlValue::BigInt(i),
                ValueRef::Real(f) => match base_ty {
                    SqlType::Real => SqlValue::Real(f as f32),
                    _ => SqlValue::Float(f),
                },
                ValueRef::Text(t) => {
                    let s = String::from_utf8_lossy(t).into_owned();
                    match base_ty {
                        SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt => {
                            s.trim().parse::<i64>().ok()
                                .and_then(|i| SqlValue::BigInt(i).coerce_numeric(&base_ty).ok())
                                .unwrap_or(SqlValue::String(s))
                        }
                        SqlType::Bit => match s.trim().to_ascii_lowercase().as_str() {
                            "1" | "true" => SqlValue::Bit(true),
                            "0" | "false" => SqlValue::Bit(false),
                            _ => SqlValue::String(s),
                        },
                        SqlType::Real => s.trim().parse::<f32>().map(SqlValue::Real).unwrap_or(SqlValue::String(s)),
                        SqlType::Float => s.trim().parse::<f64>().map(SqlValue::Float).unwrap_or(SqlValue::String(s)),
                        SqlType::Decimal { scale, .. } | SqlType::Numeric { scale, .. } => SqlDecimal::parse(&s)
                            .and_then(|d| d.rescale(scale))
                            .map(SqlValue::Decimal)
                            .unwrap_or(SqlValue::String(s)),
                        SqlType::Money | SqlType::SmallMoney => SqlDecimal::parse(&s)
                            .and_then(|d| d.rescale(4))
                            .map(SqlValue::Decimal)
                            .unwrap_or(SqlValue::String(s)),
                        SqlType::Date => NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
                            .ok()
                            .or_else(|| parse_datetime_any(s.trim()).map(|dt| dt.date()))
                            .map(SqlValue::Date)
                            .unwrap_or(SqlValue::String(s)),
                        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => parse_datetime_any(s.trim())
                            .map(SqlValue::DateTime2)
                            .unwrap_or(SqlValue::String(s)),
                        SqlType::UniqueIdentifier => parse_guid_str(s.trim())
                            .map(SqlValue::Guid)
                            .unwrap_or(SqlValue::String(s)),
                        SqlType::Binary(_) | SqlType::VarBinary(_) => s
                            .trim()
                            .strip_prefix("0x")
                            .or_else(|| s.trim().strip_prefix("0X"))
                            .and_then(|hex| {
                                (0..hex.len())
                                    .step_by(2)
                                    .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
                                    .collect::<Option<Vec<u8>>>()
                            })
                            .map(SqlValue::Binary)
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

    reg_det(conn, "tsql_variant_datalength", 1, |ctx| {
        let (ty, value) = variant_parts(ctx.get_raw(0))?;
        if value.is_null() { return Ok(Value::Null); }
        let (payload, _) = value.variant_lengths(&ty)
            .map_err(|e| tsql_udf_err(e.number, e.severity, e.state, &e.message))?;
        Ok(Value::Integer(payload))
    })?;

    reg_det(conn, "tsql_variant_property", 2, |ctx| {
            let (bt, val) = variant_parts(ctx.get_raw(0))?;
            let prop_raw = ctx.get_raw(1);
            if val.is_null() || matches!(prop_raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let prop = value_ref_to_string(prop_raw).to_ascii_uppercase();
            let out = match prop.as_str() {
                "BASETYPE" => Value::Text(bt.sql_server_name().to_string()),
                "PRECISION" => Value::Integer(i64::from(bt.catalog_precision_scale().0)),
                "SCALE" => Value::Integer(i64::from(bt.catalog_precision_scale().1)),
                "MAXLENGTH" if !matches!(bt, SqlType::Decimal { .. } | SqlType::Numeric { .. }) => Value::Integer(i64::from(bt.max_length_bytes())),
                "MAXLENGTH" | "TOTALBYTES" => {
                    let (payload, total) = val.variant_lengths(&bt)
                        .map_err(|e| tsql_udf_err(e.number, e.severity, e.state, &e.message))?;
                    Value::Integer(if prop == "MAXLENGTH" { payload } else { total })
                }
                "COLLATION" => {
                    if bt.is_string() {
                        Value::Text(pockettsql_types::collation::database_collation().name.into())
                    } else {
                        Value::Null
                    }
                }
                _ => Value::Null,
            };
            let (ty, value) = match out {
                Value::Text(s) => (SqlType::NVarChar(Some(128)), SqlValue::String(s)),
                Value::Integer(n) => (SqlType::Int, SqlType::Int.checked_integer(n)
                    .map_err(|e| tsql_udf_err(e.number, e.severity, e.state, &e.message))?),
                _ => return Ok(Value::Null),
            };
            Ok(Value::Text(SqlValue::encode_variant_json(&ty, &value)))
        },
    )?;

    reg_det(conn, "tsql_variant_unwrap", 1, |ctx| {
            let v_raw = ctx.get_raw(0);
            match v_raw {
                ValueRef::Null => Ok(Value::Null),
                ValueRef::Integer(i) => Ok(Value::Integer(i)),
                ValueRef::Real(f) => Ok(Value::Real(f)),
                ValueRef::Blob(b) => Ok(Value::Blob(b.to_vec())),
                ValueRef::Text(t) => {
                    let s = String::from_utf8_lossy(t);
                    if let Some((bt, inner)) = SqlValue::decode_variant_json(&s) {
                        Ok(variant_storage(&bt, inner))
                    } else {
                        Ok(Value::Text(s.into_owned()))
                    }
                }
            }
        },
    )?;

    Ok(())
}

struct LockCall<'a> {
    locks: &'a crate::AppLockRegistry,
    principal: String,
    resource: String,
    owner: crate::LockOwner,
}

/// The arguments that both lock functions have. The last one of the call says
/// whether the principal exists.
fn lock_call<'a>(ctx: &FnContext<'_>, runtime: &'a SessionRuntimeInfo, function: &str, owner: ValueRef<'_>) -> rusqlite::Result<Option<LockCall<'a>>> {
    let Some(locks) = &runtime.app_locks else { return Ok(None) };
    if (0..ctx.len() - 1).any(|i| ctx.get_raw(i) == ValueRef::Null) {
        return Ok(None);
    }
    let principal = value_ref_to_string(ctx.get_raw(0));
    if ctx.get_raw(ctx.len() - 1) == ValueRef::Null {
        return Err(tsql_udf_err(1202, 16, 1, format!("The database-principal '{principal}' does not exist or user is not a member.")));
    }
    let owner = match value_ref_to_string(owner).trim_end().to_ascii_lowercase().as_str() {
        "session" => crate::LockOwner::Session(runtime.spid),
        "transaction" if runtime.trancount == 0 => return Err(tsql_udf_err(3918, 16, 2,
            "The statement or function must be executed in the context of a user transaction.")),
        "transaction" => crate::LockOwner::Transaction(runtime.spid),
        _ => return Err(tsql_udf_err(1226, 16, 1, format!("An invalid application lock owner was passed to {function}."))),
    };
    Ok(Some(LockCall { locks, principal, resource: value_ref_to_string(ctx.get_raw(1)), owner }))
}

/// The base type and the value of a stored variant.
pub(super) fn variant_parts(raw: ValueRef<'_>) -> rusqlite::Result<(SqlType, SqlValue)> {
    match raw {
        ValueRef::Text(t) => std::str::from_utf8(t).ok()
            .and_then(SqlValue::decode_variant_json)
            .ok_or_else(|| rusqlite::Error::UserFunctionError("Invalid sql_variant storage".into())),
        ValueRef::Integer(i) => Ok(match i32::try_from(i) {
            Ok(n) => (SqlType::Int, SqlValue::Int(n)),
            Err(_) => (SqlType::BigInt, SqlValue::BigInt(i)),
        }),
        ValueRef::Real(f) => Ok((SqlType::Float, SqlValue::Float(f))),
        ValueRef::Blob(b) => Ok((SqlType::VarBinary(Some(b.len().clamp(1, 8000) as u16)), SqlValue::Binary(b.to_vec()))),
        ValueRef::Null => Ok((SqlType::Null, SqlValue::Null)),
    }
}

/// The value of a variant in the form that its base type has in storage.
pub(super) fn variant_storage(base: &SqlType, value: SqlValue) -> Value {
    match value {
        SqlValue::Null => Value::Null,
        SqlValue::Bit(b) => Value::Integer(i64::from(b)),
        SqlValue::TinyInt(v) => Value::Integer(v.into()),
        SqlValue::SmallInt(v) => Value::Integer(v.into()),
        SqlValue::Int(v) => Value::Integer(v.into()),
        SqlValue::BigInt(v) => Value::Integer(v),
        SqlValue::Real(f) => Value::Real(f.into()),
        SqlValue::Float(f) => Value::Real(f),
        SqlValue::Binary(b) => Value::Blob(b),
        SqlValue::Guid(g) => Value::Blob(g.to_vec()),
        SqlValue::DateTime2(dt) if matches!(base, SqlType::Time(_)) => Value::Text(dt.format("%H:%M:%S%.f").to_string()),
        value => Value::Text(value.to_display_string()),
    }
}

/// Class, server, database, schema, name, caller dependent and ambiguous.
fn dependency_row(d: &pockettsql_parser::dependencies::Dependency) -> serde_json::Value {
    serde_json::json!([
        if d.is_type { 6 } else { 1 }, d.server, d.database, d.schema, d.name,
        i32::from(d.caller_dependent), i32::from(d.ambiguous),
    ])
}

const HANDLE_LENGTH: usize = 44;

/// The first byte is 2 for a batch and 3 for a module.
fn batch_handle(text: &str) -> Vec<u8> {
    use sha2::Digest;
    let mut handle = vec![2, 0, 0, 0];
    handle.extend(sha2::Sha256::digest(text.as_bytes()));
    handle.resize(HANDLE_LENGTH, 0);
    handle
}

pub(crate) fn sql_handle(runtime: &SessionRuntimeInfo) -> Vec<u8> {
    match i32::try_from(runtime.proc_id) {
        Ok(0) | Err(_) => batch_handle(&runtime.input),
        Ok(id) => {
            let mut handle = vec![3, 0, 0, 0];
            handle.extend(id.to_le_bytes());
            handle.resize(HANDLE_LENGTH, 0);
            handle
        }
    }
}
