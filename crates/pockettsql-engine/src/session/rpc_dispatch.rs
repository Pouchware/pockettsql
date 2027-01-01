use pockettsql_types::collation::Name;
use super::format_mstvf::*;
use super::helpers::*;
use super::*;

pub(super) fn reserve_handle(next: &mut i32) -> Result<i32, SqlError> {
    let handle = *next;
    *next = handle.checked_add(1).ok_or_else(|| SqlError::arithmetic_overflow("int"))?;
    Ok(handle)
}

fn prepared_handle(params: &[RpcParam]) -> Result<i32, SqlError> {
    let value = params.first().ok_or_else(|| SqlError::invalid_syntax("Missing prepared handle."))?;
    let raw = value.value.as_i64()?.unwrap_or(0);
    i32::try_from(raw).map_err(|_| SqlError::arithmetic_overflow("int"))
}

fn missing_handle(handle: i32, state: u8) -> SqlError {
    SqlError::new(8179, 16, state, format!("Could not find prepared statement with handle {handle}."))
}

/// Whether the log may hold the text of slow statements. Every call asks, so
/// the environment is read once.
fn logs_slow_sql() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("POCKETTSQL_LOG_SLOW_SQL").is_ok_and(|value| is_enabled(&value)))
}

fn is_enabled(value: &str) -> bool {
    value == "1" || value.eq_ignore_ascii_case("true")
}

#[test]
fn only_a_positive_value_enables_an_option() {
    assert!(["1", "true", "TRUE"].into_iter().all(is_enabled));
    assert!(!["", "0", "false", "no"].into_iter().any(is_enabled));
}

pub(super) struct PreparedStatement {
    database: Arc<AtomicU64>,
    ansi_nulls: bool,
    quoted_identifier: bool,
    parameters: String,
    sql: String,
}

impl Session {
    fn prepare_sql(&self, parameters: String, sql: String) -> PreparedStatement {
        PreparedStatement {
            database: Arc::clone(&self.db_schema_ver),
            ansi_nulls: self.ansi_nulls,
            quoted_identifier: self.quoted_identifier,
            parameters,
            sql,
        }
    }

    // Compare database identity, not its schema version. DDL invalidates
    // plans, while USE only makes a handle temporarily ineligible.
    pub(super) fn prepared_sql(&self, handle: i32) -> Result<(&str, &str), SqlError> {
        let statement = self.cold().prepared.get(&handle).ok_or_else(|| missing_handle(handle, 4))?;
        if !Arc::ptr_eq(&statement.database, &self.db_schema_ver)
            || self.ansi_nulls != statement.ansi_nulls
            || self.quoted_identifier != statement.quoted_identifier
        {
            return Err(SqlError::new(586, 16, 2, format!(
                "The prepared statement handle {handle} is not valid in this context.  Please verify that current database, user default schema, and ANSI_NULLS and QUOTED_IDENTIFIER set options are not changed since the handle is prepared."
            )));
        }
        Ok((&statement.parameters, &statement.sql))
    }

    /// Preserve the secondary preparation diagnostic on the wire. Embedded
    /// callers continue to receive the primary error through Result.
    pub fn execute_rpc_wire(&mut self, call: RpcCall) -> Result<Vec<ExecOutput>, SqlError> {
        let preparing = call.proc_id == Some(13)
            || call.proc_name.eq_ignore_ascii_case("sp_prepexec")
            || call.proc_name.eq_ignore_ascii_case("dbo.sp_prepexec");
        // A terminal error does not invalidate rows already sent by the RPC.
        // Embedded Result callers deliberately keep their all-or-error contract.
        self.record_input(&requested_text(&call));
        let (mut outputs, result) = self.execute_rpc_core(call);
        if let Err(err) = result {
            outputs.push(ExecOutput::Error(err));
        }
        if preparing && let Some(ExecOutput::Error(e)) = outputs.last()
            && matches!(e.number, 102 | 156 | 207 | 208 | 209 | 402 | 4104)
        {
            outputs.push(ExecOutput::Error(SqlError::new(
                8180, 16, 1, "Statement(s) could not be prepared.",
            )));
            outputs.push(ExecOutput::ReturnValue {
                name: "@handle".into(),
                sql_type: SqlType::Int,
                value: SqlValue::Int(-1),
            });
        }
        Ok(outputs)
    }

    pub fn execute_rpc(&mut self, call: RpcCall) -> Result<Vec<ExecOutput>, SqlError> {
        self.record_input(&requested_text(&call));
        let (outputs, result) = self.execute_rpc_core(call);
        result?;
        finalize_outputs_or_error(outputs)
    }

    fn execute_rpc_core(&mut self, call: RpcCall) -> (Vec<ExecOutput>, Result<(), SqlError>) {
        let _collation = self.enter_database_collation();
        self.cancel_pending_bulk();
        self.reset_clean = false;
        self.release_read_snapshot();
        let mut outputs = Vec::new();
        let res = if self.cancel_flag.load(Ordering::Acquire) {
            Err(SqlError::cancelled())
        } else {
            let called: Arc<str> = call.proc_name.as_str().into();
            let result = self.execute_rpc_into(call, &mut outputs).map_err(|mut error| {
                error.locate(0, Some(&called));
                error
            });
            self.finish_rpc_transaction(result, &outputs)
        };
        self.finish_attention();
        if self.transaction.depth() == 0 && !self.transaction.storage_active() {
            self.db_write_epoch.fetch_add(1, Ordering::Release);
        }
        (outputs, res)
    }

    pub(super) fn execute_rpc_into(
        &mut self,
        call: RpcCall,
        out_vec: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let started = std::time::Instant::now();
        // The text can hold personal data, so it goes to the log only on request.
        let statement = logs_slow_sql().then(|| match call.params.first() {
            Some(RpcParam { value: SqlValue::String(sql), .. }) => Some(sql.chars().take(4000).collect::<String>()),
            _ => None,
        }).flatten();
        self.shared.metrics.inc_queries_for_session(self.session_id);
        self.maybe_sync_db_cache();
        let name_upper = match call.proc_id {
            Some(1) => "SP_CURSOR".to_string(),
            Some(2) => "SP_CURSOROPEN".to_string(),
            Some(3) => "SP_CURSORPREPARE".to_string(),
            Some(4) => "SP_CURSOREXECUTE".to_string(),
            Some(5) => "SP_CURSORPREPEXEC".to_string(),
            Some(6) => "SP_CURSORUNPREPARE".to_string(),
            Some(7) => "SP_CURSORFETCH".to_string(),
            Some(8) => "SP_CURSOROPTION".to_string(),
            Some(9) => "SP_CURSORCLOSE".to_string(),
            Some(10) => "SP_EXECUTESQL".to_string(),
            Some(11) => "SP_PREPARE".to_string(),
            Some(12) => "SP_EXECUTE".to_string(),
            Some(13) => "SP_PREPEXEC".to_string(),
            Some(14) => "SP_PREPEXEC".to_string(),
            Some(15) => "SP_UNPREPARE".to_string(),
            _ => {
                let parts: Vec<String> = call
                    .proc_name
                    .split('.')
                    .map(|p| p.trim().trim_matches(|c| c == '[' || c == ']').to_ascii_uppercase())
                    .collect();
                match parts.as_slice() {
                    [proc] => proc.clone(),
                    [sch, proc] if sch == "SYS" || sch == "DBO" => proc.clone(),
                    [_db, sch, proc]
                        if (sch == "SYS" || sch == "DBO" || sch.is_empty())
                            && (proc.starts_with("SP_") || proc.starts_with("XP_")) =>
                    {
                        proc.clone()
                    }
                    _ => call.proc_name.to_ascii_uppercase(),
                }
            }
        };

        if name_upper != "SP_RESET_CONNECTION" {
            self.transaction.require_usable()?;
        }
        let mut outputs = Vec::new();
        let rpc_res: Result<(), SqlError> = (|| {
            if let Some(definition) = crate::sys_procs::scripts::definition(&name_upper, call.params.len()) {
                return self.run_user_procedure(definition, &call.params, 0, "dbo", &call.proc_name, &mut outputs).map_err(|mut error| {
                    error.locate(0, Some(&call.proc_name.as_str().into()));
                    error
                });
            }
            match name_upper.as_str() {
                "XP_REGREAD" | "DBO.XP_REGREAD" | "MASTER.DBO.XP_REGREAD" => {
                    let val_name = find_param(&call.params, "value_name", 2)
                        .or_else(|| call.params.get(2))
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_default();
                    let out_name = call
                        .params
                        .iter()
                        .find(|p| p.is_output)
                        .and_then(|p| p.name.clone())
                        .unwrap_or_else(|| "@value".into());
                    let reg_val = if val_name.eq_ignore_ascii_case("TimeZoneKeyName") {
                        SqlValue::String("UTC".into())
                    } else {
                        SqlValue::Null
                    };
                    outputs.push(ExecOutput::ReturnValue {
                        name: out_name,
                        sql_type: SqlType::VarChar(Some(255)),
                        value: reg_val,
                    });
                    outputs.push(ExecOutput::ReturnValue {
                        name: "RETURN_VALUE".into(),
                        sql_type: SqlType::Int,
                        value: SqlValue::Int(0),
                    });
                }
                "SP_EXECUTESQL" | "DBO.SP_EXECUTESQL" => {
                    self.run_sp_executesql_rpc(&call.params, &mut outputs)?;
                }
                "SP_PREPARE" | "DBO.SP_PREPARE" => {
                    self.run_sp_prepare(&call.params, &mut outputs)?;
                }
                "SP_EXECUTE" | "DBO.SP_EXECUTE" => {
                    if call.proc_id == Some(12) && let Err(mut error) = prepared_handle(&call.params).and_then(|h| self.prepared_sql(h).map(drop)) {
                        // A call by number has another state than one by name.
                        if error.number == 8179 { error.state = 1; }
                        return Err(error);
                    }
                    self.run_sp_execute(&call.params, &mut outputs)?;
                }
                "SP_PREPEXEC" | "DBO.SP_PREPEXEC" => {
                    // A given handle is one to replace.
                    if call.proc_id.is_none() && let Ok(handle) = prepared_handle(&call.params)
                        && handle > 0 && !self.cold().prepared.contains_key(&handle)
                    {
                        return Err(missing_handle(handle, 6));
                    }
                    self.run_sp_prepexec(&call.params, &mut outputs)?;
                }
                "SP_UNPREPARE" | "DBO.SP_UNPREPARE" => {
                    self.run_sp_unprepare(&call.params)?;
                }
                "SP_CURSOROPEN" | "DBO.SP_CURSOROPEN" | "SYS.SP_CURSOROPEN" => {
                    self.run_sp_cursoropen(&call.params, false, &mut outputs)?;
                }
                "SP_CURSORPREPEXEC" | "DBO.SP_CURSORPREPEXEC" | "SYS.SP_CURSORPREPEXEC" => {
                    self.run_sp_cursoropen(&call.params, true, &mut outputs)?;
                }
                "SP_CURSORFETCH" | "DBO.SP_CURSORFETCH" | "SYS.SP_CURSORFETCH" => {
                    self.run_sp_cursorfetch(&call.params, &mut outputs)?;
                }
                "SP_CURSOROPTION" | "DBO.SP_CURSOROPTION" | "SYS.SP_CURSOROPTION" => {
                    outputs.push(ExecOutput::ReturnValue {
                        name: "RETURN_VALUE".into(),
                        sql_type: SqlType::Int,
                        value: SqlValue::Int(0),
                    });
                }
                "SP_CURSORCLOSE" | "DBO.SP_CURSORCLOSE" | "SYS.SP_CURSORCLOSE" => {
                    self.run_sp_cursorclose(&call.params, &mut outputs)?;
                }
                "SP_CURSORPREPARE" | "DBO.SP_CURSORPREPARE" | "SYS.SP_CURSORPREPARE" => {
                    self.run_sp_cursorprepare(&call.params, &mut outputs)?;
                }
                "SP_CURSOREXECUTE" | "DBO.SP_CURSOREXECUTE" | "SYS.SP_CURSOREXECUTE" => {
                    self.run_sp_cursorexecute(&call.params, &mut outputs)?;
                }
                "SP_CURSORUNPREPARE" | "DBO.SP_CURSORUNPREPARE" | "SYS.SP_CURSORUNPREPARE" => {
                    self.run_sp_cursorunprepare(&call.params, &mut outputs)?;
                }
                "SP_CURSOR" | "DBO.SP_CURSOR" | "SYS.SP_CURSOR" => {
                    self.run_sp_cursor(&call.params, &mut outputs)?;
                }
                "SP_CURSOR_LIST" | "DBO.SP_CURSOR_LIST" | "SYS.SP_CURSOR_LIST" => {
                    self.run_sp_cursor_list(&call.params, &mut outputs)?;
                }
                "SP_DESCRIBE_CURSOR" | "DBO.SP_DESCRIBE_CURSOR" | "SYS.SP_DESCRIBE_CURSOR" => {
                    self.run_sp_describe_cursor(&call.params, &mut outputs)?;
                }
                "SP_RESET_CONNECTION" | "DBO.SP_RESET_CONNECTION" | "SYS.SP_RESET_CONNECTION" => {
                    let _ = self.reset_connection(false)?;
                    outputs.push(ExecOutput::ReturnValue {
                        name: "RETURN_VALUE".into(),
                        sql_type: SqlType::Int,
                        value: SqlValue::Int(0),
                    });
                }
                "SP_SET_SESSION_CONTEXT" | "DBO.SP_SET_SESSION_CONTEXT" | "SYS.SP_SET_SESSION_CONTEXT" => {
                    self.run_sp_set_session_context(&call.params)?;
                }
                "SP_GETAPPLOCK" | "SP_RELEASEAPPLOCK" => {
                    let names = || call.params.iter().filter_map(|p| p.name.as_deref()).filter(|name| !name.is_empty());
                    if let Some(name) = names().enumerate().find_map(|(i, name)| names().take(i).any(|n| n.same_name(name)).then_some(name)) {
                        return Err(SqlError::new(8143, 16, 1,
                            format!("Parameter '@{}' was supplied multiple times.", name.trim_start_matches('@'))));
                    }
                    let result = if name_upper == "SP_GETAPPLOCK" {
                        self.run_sp_getapplock(&call.params, &mut outputs)
                    } else {
                        self.run_sp_releaseapplock(&call.params, &mut outputs)
                    };
                    let returned = match result {
                        Ok(code) => code,
                        // The procedure goes on after the error and returns.
                        Err(error) if error.number != 201 && self.cold().try_depth == 0 && !self.xact_abort => {
                            outputs.push(ExecOutput::Error(error));
                            -999
                        }
                        Err(error) => return Err(error),
                    };
                    outputs.push(ExecOutput::ReturnValue {
                        name: "RETURN_VALUE".into(),
                        sql_type: SqlType::Int,
                        value: SqlValue::Int(returned),
                    });
                }
                "SP_DESCRIBE_UNDECLARED_PARAMETERS" | "SYS.SP_DESCRIBE_UNDECLARED_PARAMETERS" => {
                    self.run_sp_describe_undeclared_parameters(&call.params, &mut outputs)?;
                }
                "SP_DESCRIBE_PARAMETER_ENCRYPTION"
                | "DBO.SP_DESCRIBE_PARAMETER_ENCRYPTION"
                | "SYS.SP_DESCRIBE_PARAMETER_ENCRYPTION" => {
                    self.run_sp_describe_parameter_encryption(&call.params, &mut outputs)?;
                }
                "SP_DESCRIBE_FIRST_RESULT_SET" | "SYS.SP_DESCRIBE_FIRST_RESULT_SET" => {
                    self.run_sp_describe_first_result_set(&call.params, &mut outputs)?;
                }
                "SP_TABLECOLLATIONS_100"
                | "DBO.SP_TABLECOLLATIONS_100"
                | "SYS.SP_TABLECOLLATIONS_100"
                | "SP_TABLECOLLATIONS"
                | "DBO.SP_TABLECOLLATIONS"
                | "SYS.SP_TABLECOLLATIONS" => {
                    self.run_sp_tablecollations(&call.params, &mut outputs)?;
                }
                "SP_RENAME" | "DBO.SP_RENAME" | "SYS.SP_RENAME" => {
                    self.run_sp_rename(&call.params, &mut outputs)?;
                    self.invalidate_db_schema();
                }
                "SP_ADDTYPE" | "DBO.SP_ADDTYPE" | "SYS.SP_ADDTYPE" => {
                    let tname_raw = find_param(&call.params, "typename", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_addtype requires @typename."))?
                        .value
                        .to_display_string();
                    let phystype = find_param(&call.params, "phystype", 1)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_addtype requires @phystype."))?
                        .value
                        .to_display_string();
                    let nulltype = find_param(&call.params, "nulltype", 2)
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_else(|| "NULL".into());
                    let nullable = !nulltype.trim().eq_ignore_ascii_case("NOT NULL")
                        && !nulltype.trim().eq_ignore_ascii_case("NONULL");
                    let parsed = parse_batch(&format!("DECLARE @_x {phystype};"))?;
                    let base_ty = match parsed.statements.first() {
                        Some(Stmt::Declare(decls)) if decls[0].table_type.is_some() => return Err(unknown_type(&phystype)),
                        Some(Stmt::Declare(decls)) => decls[0].sql_type.clone(),
                        _ => return Err(SqlError::invalid_syntax(format!("Invalid @phystype '{phystype}'."))),
                    };
                    if let SqlType::UserDefined(name) = &base_ty {
                        return Err(unknown_type(name));
                    }
                    let (sc, tn) = split_two_part_name(&tname_raw);
                    create_alias_type(&self.conn, sc.unwrap_or("dbo"), tn, &base_ty, nullable)?;
                    self.invalidate_db_schema();
                }
                "SP_DROPTYPE" | "DBO.SP_DROPTYPE" | "SYS.SP_DROPTYPE" => {
                    let tname_raw = find_param(&call.params, "typename", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_droptype requires @typename."))?
                        .value
                        .to_display_string();
                    let (sc, tn) = split_two_part_name(&tname_raw);
                    let schema = sc.unwrap_or("dbo");
                    if !drop_alias_type(&self.conn, schema, tn)? {
                        return Err(unknown_type(&tname_raw));
                    }
                    self.invalidate_db_schema();
                }
                "SP_HELP" | "DBO.SP_HELP" | "SYS.SP_HELP" => {
                    self.run_sp_help(&mut outputs)?;
                }
                "SP_ADDROLEMEMBER" | "DBO.SP_ADDROLEMEMBER" | "SYS.SP_ADDROLEMEMBER" => {
                    crate::security::check_security_admin(
                        &self.conn,
                        self.current_user_name(),
                        self.is_current_principal_sysadmin(),
                    )?;
                    let role = find_param(&call.params, "rolename", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_addrolemember requires @rolename."))?
                        .value
                        .to_display_string();
                    let member = find_param(&call.params, "membername", 1)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_addrolemember requires @membername."))?
                        .value
                        .to_display_string();
                    crate::security::exec_alter_role(&self.conn, &role, true, &member)?;
                }
                "SP_DROPROLEMEMBER" | "DBO.SP_DROPROLEMEMBER" | "SYS.SP_DROPROLEMEMBER" => {
                    crate::security::check_security_admin(
                        &self.conn,
                        self.current_user_name(),
                        self.is_current_principal_sysadmin(),
                    )?;
                    let role = find_param(&call.params, "rolename", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_droprolemember requires @rolename."))?
                        .value
                        .to_display_string();
                    let member = find_param(&call.params, "membername", 1)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_droprolemember requires @membername."))?
                        .value
                        .to_display_string();
                    crate::security::exec_alter_role(&self.conn, &role, false, &member)?;
                }
                "SP_ADDSRVROLEMEMBER" | "DBO.SP_ADDSRVROLEMEMBER" | "SYS.SP_ADDSRVROLEMEMBER" => {
                    if !self.is_current_principal_sysadmin() {
                        return Err(SqlError::new(
                            15247,
                            16,
                            1,
                            "User does not have permission to perform this action.",
                        ));
                    }
                    let member = find_param(&call.params, "loginame", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_addsrvrolemember requires @loginame."))?
                        .value
                        .to_display_string();
                    let role = find_param(&call.params, "rolename", 1)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_addsrvrolemember requires @rolename."))?
                        .value
                        .to_display_string();
                    self.instance.alter_server_role_member(&role, true, &member)?;
                    self.sync_server_principals_runtime();
                }
                "SP_DROPSRVROLEMEMBER" | "DBO.SP_DROPSRVROLEMEMBER" | "SYS.SP_DROPSRVROLEMEMBER" => {
                    if !self.is_current_principal_sysadmin() {
                        return Err(SqlError::new(
                            15247,
                            16,
                            1,
                            "User does not have permission to perform this action.",
                        ));
                    }
                    let member = find_param(&call.params, "loginame", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_dropsrvrolemember requires @loginame."))?
                        .value
                        .to_display_string();
                    let role = find_param(&call.params, "rolename", 1)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_dropsrvrolemember requires @rolename."))?
                        .value
                        .to_display_string();
                    self.instance.alter_server_role_member(&role, false, &member)?;
                    self.sync_server_principals_runtime();
                }
                "SP_TABLES" | "DBO.SP_TABLES" | "SYS.SP_TABLES" => {
                    self.run_sp_tables(&call.params, &mut outputs)?;
                }
                "SP_COLUMNS" | "DBO.SP_COLUMNS" | "SYS.SP_COLUMNS" => {
                    self.run_sp_columns(&call.params, false, &mut outputs)?;
                }
                "SP_PKEYS" | "DBO.SP_PKEYS" | "SYS.SP_PKEYS" => {
                    self.run_sp_pkeys(&call.params, &mut outputs)?;
                }
                "SP_FKEYS" | "DBO.SP_FKEYS" | "SYS.SP_FKEYS" => {
                    self.run_sp_fkeys(&call.params, &mut outputs)?;
                }
                "SP_DATATYPE_INFO" | "DBO.SP_DATATYPE_INFO" | "SYS.SP_DATATYPE_INFO" => {
                    self.run_sp_datatype_info(&call.params, true, &mut outputs)?;
                }
                "SP_SERVER_INFO" | "DBO.SP_SERVER_INFO" | "SYS.SP_SERVER_INFO" => {
                    self.run_sp_server_info(&call.params, &mut outputs)?;
                }
                "SP_STATISTICS" | "DBO.SP_STATISTICS" | "SYS.SP_STATISTICS" => {
                    self.run_sp_statistics(&call.params, &mut outputs)?;
                }
                "SP_SPECIAL_COLUMNS" | "DBO.SP_SPECIAL_COLUMNS" | "SYS.SP_SPECIAL_COLUMNS" => {
                    self.run_sp_special_columns(&call.params, &mut outputs)?;
                }
                "SP_STORED_PROCEDURES" | "DBO.SP_STORED_PROCEDURES" | "SYS.SP_STORED_PROCEDURES" => {
                    self.run_sp_stored_procedures(&call.params, &mut outputs)?;
                }
                "SP_SPROC_COLUMNS" | "DBO.SP_SPROC_COLUMNS" | "SYS.SP_SPROC_COLUMNS" => {
                    self.run_sp_sproc_columns(&call.params, &mut outputs)?;
                }
                "SP_LOCK" | "DBO.SP_LOCK" | "SYS.SP_LOCK" => {
                    self.run_sp_lock(&call.params, &mut outputs)?;
                }
                "SP_HELPDB" | "DBO.SP_HELPDB" | "SYS.SP_HELPDB" => {
                    self.run_sp_helpdb(&call.params, &mut outputs)?;
                }
                "SP_HELPFILE" | "DBO.SP_HELPFILE" | "SYS.SP_HELPFILE" => {
                    self.run_sp_helpfile(&call.params, &mut outputs)?;
                }
                "SP_DATABASES" | "DBO.SP_DATABASES" | "SYS.SP_DATABASES" => {
                    self.run_sp_databases(&call.params, &mut outputs)?;
                }
                "SP_COLUMNS_100" | "DBO.SP_COLUMNS_100" | "SYS.SP_COLUMNS_100" => {
                    self.run_sp_columns(&call.params, true, &mut outputs)?;
                }
                "SP_SPROC_COLUMNS_100" | "DBO.SP_SPROC_COLUMNS_100" | "SYS.SP_SPROC_COLUMNS_100" => {
                    self.run_sp_sproc_columns(&call.params, &mut outputs)?;
                }
                "SP_TABLES_INFO_90_ROWSET" | "DBO.SP_TABLES_INFO_90_ROWSET" | "SYS.SP_TABLES_INFO_90_ROWSET" => {
                    self.run_sp_tables_info_90_rowset(&call.params, &mut outputs)?;
                }
                "SP_COLUMN_PRIVILEGES" | "DBO.SP_COLUMN_PRIVILEGES" | "SYS.SP_COLUMN_PRIVILEGES" => {
                    self.run_sp_column_privileges(&call.params, &mut outputs)?;
                }
                "SP_TABLE_PRIVILEGES" | "DBO.SP_TABLE_PRIVILEGES" | "SYS.SP_TABLE_PRIVILEGES" => {
                    self.run_sp_table_privileges(&call.params, &mut outputs)?;
                }
                "SP_REFRESHSQLMODULE" | "DBO.SP_REFRESHSQLMODULE" | "SYS.SP_REFRESHSQLMODULE" => {
                    self.run_sp_refreshsqlmodule(&call.params, &mut outputs)?;
                }
                "SP_HELPROLE" | "DBO.SP_HELPROLE" | "SYS.SP_HELPROLE" => {
                    self.run_sp_helprole(&call.params, &mut outputs)?;
                }
                "SP_HELPROLEMEMBER" | "DBO.SP_HELPROLEMEMBER" | "SYS.SP_HELPROLEMEMBER" => {
                    self.run_sp_helprolemember(&call.params, &mut outputs)?;
                }
                "SP_HELPUSER" | "DBO.SP_HELPUSER" | "SYS.SP_HELPUSER" => {
                    self.run_sp_helpuser(&call.params, &mut outputs)?;
                }
                "SP_ADDUSER" | "DBO.SP_ADDUSER" | "SYS.SP_ADDUSER" | "SP_GRANTDBACCESS" | "DBO.SP_GRANTDBACCESS" | "SYS.SP_GRANTDBACCESS" => {
                    crate::security::check_access_admin(
                        &self.conn,
                        self.current_user_name(),
                        self.is_current_principal_sysadmin(),
                    )?;
                    let login = find_param(&call.params, "loginame", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_adduser requires @loginame."))?
                        .value
                        .to_display_string();
                    let name_in_db = find_param(&call.params, "name_in_db", 1)
                        .filter(|p| !p.value.is_null())
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_else(|| login.clone());
                    let grp = find_param(&call.params, "grpname", 2)
                        .filter(|p| !p.value.is_null())
                        .map(|p| p.value.to_display_string());
                    crate::security::exec_create_user(&self.conn, &name_in_db, Some(&login), None)?;
                    if let Some(role) = grp {
                        crate::security::exec_alter_role(&self.conn, &role, true, &name_in_db)?;
                    }
                }
                "SP_DROPUSER" | "DBO.SP_DROPUSER" | "SYS.SP_DROPUSER" | "SP_REVOKEDBACCESS" | "DBO.SP_REVOKEDBACCESS" | "SYS.SP_REVOKEDBACCESS" => {
                    crate::security::check_access_admin(
                        &self.conn,
                        self.current_user_name(),
                        self.is_current_principal_sysadmin(),
                    )?;
                    let uname = find_param(&call.params, "name_in_db", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_dropuser requires @name_in_db."))?
                        .value
                        .to_display_string();
                    crate::security::exec_drop_user(&self.conn, &uname, false).map_err(|error| if error.number == 15151 {
                        SqlError::new(15008, 16, 1, format!("User '{uname}' does not exist in the current database."))
                    } else { error })?;
                }
                "SP_ADDROLE" | "DBO.SP_ADDROLE" | "SYS.SP_ADDROLE" => {
                    crate::security::check_security_admin(
                        &self.conn,
                        self.current_user_name(),
                        self.is_current_principal_sysadmin(),
                    )?;
                    let role = find_param(&call.params, "rolename", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_addrole requires @rolename."))?
                        .value
                        .to_display_string();
                    if self.transaction.depth() > 0 {
                        return Err(SqlError::new(15002, 16, 1, "The procedure 'sys.sp_addrole' cannot be executed within a transaction."));
                    }
                    crate::security::exec_create_role(&self.conn, &role)
                        .map_err(|error| if error.number == 15023 { SqlError { state: 8, ..error } } else { error })?;
                }
                "SP_DROPROLE" | "DBO.SP_DROPROLE" | "SYS.SP_DROPROLE" => {
                    crate::security::check_security_admin(
                        &self.conn,
                        self.current_user_name(),
                        self.is_current_principal_sysadmin(),
                    )?;
                    let role = find_param(&call.params, "rolename", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_droprole requires @rolename."))?
                        .value
                        .to_display_string();
                    crate::security::exec_drop_role(&self.conn, &role, false)?;
                }
                "SP_DEFAULTDB" | "DBO.SP_DEFAULTDB" | "SYS.SP_DEFAULTDB" => {
                    if !self.is_current_principal_sysadmin() {
                        return Err(SqlError::new(
                            15247,
                            16,
                            1,
                            "User does not have permission to perform this action.",
                        ));
                    }
                    let login = find_param(&call.params, "loginame", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_defaultdb requires @loginame."))?
                        .value
                        .to_display_string();
                    let db = find_param(&call.params, "defdb", 1)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_defaultdb requires @defdb."))?
                        .value
                        .to_display_string();
                    self.instance.set_login_default_db(&login, &db)?;
                }
                "SP_PASSWORD" | "DBO.SP_PASSWORD" | "SYS.SP_PASSWORD" => {
                    let old_pw = find_param(&call.params, "old", 0)
                        .filter(|p| !p.value.is_null())
                        .map(|p| p.value.to_display_string());
                    let new_pw = find_param(&call.params, "new", 1)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_password requires @new."))?
                        .value
                        .to_display_string();
                    let target = find_param(&call.params, "loginame", 2)
                        .filter(|p| !p.value.is_null())
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_else(|| self.runtime.read().login_name.clone());
                    let cur_login = self.runtime.read().login_name.clone();
                    if !self.is_current_principal_sysadmin() {
                        if !target.same_name(&cur_login) {
                            return Err(SqlError::new(
                                15247,
                                16,
                                1,
                                "User does not have permission to perform this action.",
                            ));
                        }
                        self.instance
                            .verify_login(&target, old_pw.as_deref().unwrap_or(""))?;
                    }
                    self.instance.alter_login(&target, Some(&new_pw), None, None)?;
                }
                "SP_CONFIGURE" | "DBO.SP_CONFIGURE" | "SYS.SP_CONFIGURE" => {
                    self.run_sp_configure(&call.params, &mut outputs)?;
                }
                "SP_ADDMESSAGE" | "DBO.SP_ADDMESSAGE" | "SYS.SP_ADDMESSAGE" => {
                    if !self.is_current_principal_sysadmin() {
                        return Err(SqlError::new(
                            15247,
                            16,
                            1,
                            "User does not have permission to perform this action.",
                        ));
                    }
                    let msgnum = find_param(&call.params, "msgnum", 0)
                        .and_then(|p| p.value.as_i64().ok().flatten())
                        .ok_or_else(|| SqlError::invalid_syntax("sp_addmessage requires @msgnum."))?
                        as i32;
                    let severity = find_param(&call.params, "severity", 1)
                        .and_then(|p| p.value.as_i64().ok().flatten())
                        .unwrap_or(16) as i32;
                    let msgtext = find_param(&call.params, "msgtext", 2)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_addmessage requires @msgtext."))?
                        .value
                        .to_display_string();
                    let with_log = find_param(&call.params, "with_log", 4)
                        .filter(|p| !p.value.is_null())
                        .is_some_and(|p| p.value.to_display_string().eq_ignore_ascii_case("true"));
                    let replace = find_param(&call.params, "replace", 5)
                        .filter(|p| !p.value.is_null())
                        .is_some_and(|p| {
                            p.value
                                .to_display_string()
                                .eq_ignore_ascii_case("replace")
                        });
                    self.instance
                        .add_custom_message(msgnum, severity, &msgtext, 1033, with_log, replace)?;
                }
                "SP_DROPMESSAGE" | "DBO.SP_DROPMESSAGE" | "SYS.SP_DROPMESSAGE" => {
                    if !self.is_current_principal_sysadmin() {
                        return Err(SqlError::new(
                            15247,
                            16,
                            1,
                            "User does not have permission to perform this action.",
                        ));
                    }
                    let msgnum = find_param(&call.params, "msgnum", 0)
                        .and_then(|p| p.value.as_i64().ok().flatten())
                        .ok_or_else(|| SqlError::invalid_syntax("sp_dropmessage requires @msgnum."))?
                        as i32;
                    self.instance.drop_custom_message(msgnum)?;
                }
                "SP_TABLEOPTION" | "DBO.SP_TABLEOPTION" | "SYS.SP_TABLEOPTION" => {
                    self.run_sp_tableoption(&call.params, &mut outputs)?;
                }
                "SP_SPACEUSED" | "DBO.SP_SPACEUSED" | "SYS.SP_SPACEUSED" => {
                    self.run_sp_spaceused(&call.params, &mut outputs)?;
                }
                "SP_WHO" | "DBO.SP_WHO" | "SYS.SP_WHO" => {
                    self.run_sp_who(&call.params, &mut outputs)?;
                }
                "SP_WHO2" | "DBO.SP_WHO2" | "SYS.SP_WHO2" => {
                    self.run_sp_who2(&call.params, &mut outputs)?;
                }
                "SP_ADDEXTENDEDPROPERTY" | "DBO.SP_ADDEXTENDEDPROPERTY" | "SYS.SP_ADDEXTENDEDPROPERTY" => {
                    self.run_sp_extendedproperty(&call.params, crate::sys_procs::extended_properties::Change::Add)?;
                }
                "SP_UPDATEEXTENDEDPROPERTY" | "DBO.SP_UPDATEEXTENDEDPROPERTY" | "SYS.SP_UPDATEEXTENDEDPROPERTY" => {
                    self.run_sp_extendedproperty(&call.params, crate::sys_procs::extended_properties::Change::Update)?;
                }
                "SP_DROPEXTENDEDPROPERTY" | "DBO.SP_DROPEXTENDEDPROPERTY" | "SYS.SP_DROPEXTENDEDPROPERTY" => {
                    self.run_sp_extendedproperty(&call.params, crate::sys_procs::extended_properties::Change::Drop)?;
                }
                "SP_REFRESHVIEW" | "DBO.SP_REFRESHVIEW" | "SYS.SP_REFRESHVIEW" => {
                    self.run_sp_refreshview(&call.params)?;
                }
                "SP_BINDEFAULT" | "DBO.SP_BINDEFAULT" | "SYS.SP_BINDEFAULT" => {
                    let def_raw = require_non_null_str_param(&call.params, "defname", 0, "sp_bindefault")?;
                    let obj_raw = require_non_null_str_param(&call.params, "objname", 1, "sp_bindefault")?;
                    self.run_sp_bind_default_or_rule(&def_raw, &obj_raw, true, &mut outputs)?;
                }
                "SP_UNBINDEFAULT" | "DBO.SP_UNBINDEFAULT" | "SYS.SP_UNBINDEFAULT" => {
                    let obj_raw = require_non_null_str_param(&call.params, "objname", 0, "sp_unbindefault")?;
                    self.run_sp_unbind_default_or_rule(&obj_raw, true, &mut outputs)?;
                }
                "SP_BINDRULE" | "DBO.SP_BINDRULE" | "SYS.SP_BINDRULE" => {
                    let rule_raw = require_non_null_str_param(&call.params, "rulename", 0, "sp_bindrule")?;
                    let obj_raw = require_non_null_str_param(&call.params, "objname", 1, "sp_bindrule")?;
                    self.run_sp_bind_default_or_rule(&rule_raw, &obj_raw, false, &mut outputs)?;
                }
                "SP_UNBINDRULE" | "DBO.SP_UNBINDRULE" | "SYS.SP_UNBINDRULE" => {
                    let obj_raw = require_non_null_str_param(&call.params, "objname", 0, "sp_unbindrule")?;
                    self.run_sp_unbind_default_or_rule(&obj_raw, false, &mut outputs)?;
                }
                "SP_ADDLINKEDSERVER"
                | "DBO.SP_ADDLINKEDSERVER"
                | "SYS.SP_ADDLINKEDSERVER" => {
                    let srv = find_param(&call.params, "server", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_addlinkedserver requires @server."))?
                        .value
                        .to_display_string();
                    let product = find_param(&call.params, "srvproduct", 1)
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_default();
                    let provider = find_param(&call.params, "provider", 2)
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_else(|| "SQLNCLI".into());
                    let datasrc = find_param(&call.params, "datasrc", 3)
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_else(|| srv.clone());
                    let catalog = find_param(&call.params, "catalog", 6).and_then(|p| {
                        if p.value.is_null() {
                            None
                        } else {
                            Some(p.value.to_display_string())
                        }
                    });
                    self.instance.add_linked_server(
                        &srv,
                        &product,
                        &provider,
                        &datasrc,
                        catalog.as_deref(),
                    )?;
                    let _ = self.instance.sync_connection_servers_cache(&self.conn);
                    self.invalidate_db_schema();
                }
                "SP_ADDLINKEDSRVLOGIN"
                | "DBO.SP_ADDLINKEDSRVLOGIN"
                | "SYS.SP_ADDLINKEDSRVLOGIN" => {
                    let srv = find_param(&call.params, "rmtsrvname", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_addlinkedsrvlogin requires @rmtsrvname."))?
                        .value
                        .to_display_string();
                    let rmt_user = find_param(&call.params, "rmtuser", 3).and_then(|p| {
                        if p.value.is_null() {
                            None
                        } else {
                            Some(p.value.to_display_string())
                        }
                    });
                    let rmt_pw = find_param(&call.params, "rmtpassword", 4).and_then(|p| {
                        if p.value.is_null() {
                            None
                        } else {
                            Some(p.value.to_display_string())
                        }
                    });
                    self.instance.set_linked_server_login(
                        &srv,
                        rmt_user.as_deref(),
                        rmt_pw.as_deref(),
                    )?;
                    let _ = self.instance.sync_connection_servers_cache(&self.conn);
                }
                "SP_DROPSERVER" | "DBO.SP_DROPSERVER" | "SYS.SP_DROPSERVER" => {
                    let srv = find_param(&call.params, "server", 0)
                        .ok_or_else(|| SqlError::invalid_syntax("sp_dropserver requires @server."))?
                        .value
                        .to_display_string();
                    self.instance.drop_linked_server(&srv)?;
                    let _ = self.instance.sync_connection_servers_cache(&self.conn);
                    self.invalidate_db_schema();
                }
                "SP_DEPENDS" | "DBO.SP_DEPENDS" | "SYS.SP_DEPENDS" => {
                    self.run_sp_depends(&call.params, &mut outputs)?;
                }
                "SP_XML_PREPAREDOCUMENT"
                | "DBO.SP_XML_PREPAREDOCUMENT"
                | "SYS.SP_XML_PREPAREDOCUMENT" => {
                    self.run_sp_xml_preparedocument(&call.params, &mut outputs)?;
                }
                "SP_XML_REMOVEDOCUMENT"
                | "DBO.SP_XML_REMOVEDOCUMENT"
                | "SYS.SP_XML_REMOVEDOCUMENT" => {
                    self.run_sp_xml_removedocument(&call.params)?;
                }
                "SP_ADD_JOB" | "DBO.SP_ADD_JOB" | "MSDB.DBO.SP_ADD_JOB" => {
                    self.run_sp_add_job(&call.params, &mut outputs)?;
                }
                "SP_ADD_JOBSTEP" | "DBO.SP_ADD_JOBSTEP" | "MSDB.DBO.SP_ADD_JOBSTEP" => {
                    self.run_sp_add_jobstep(&call.params)?;
                }
                "SP_ADD_SCHEDULE" | "DBO.SP_ADD_SCHEDULE" | "MSDB.DBO.SP_ADD_SCHEDULE" => {
                    self.run_sp_add_schedule(&call.params, &mut outputs)?;
                }
                "SP_ATTACH_SCHEDULE"
                | "DBO.SP_ATTACH_SCHEDULE"
                | "MSDB.DBO.SP_ATTACH_SCHEDULE" => {
                    self.run_sp_attach_schedule(&call.params)?;
                }
                "SP_START_JOB" | "DBO.SP_START_JOB" | "MSDB.DBO.SP_START_JOB" => {
                    self.run_sp_start_job(&call.params, &mut outputs)?;
                }
                "SP_DELETE_JOB" | "DBO.SP_DELETE_JOB" | "MSDB.DBO.SP_DELETE_JOB" => {
                    self.run_sp_delete_job(&call.params)?;
                }
                "SP_HELP_JOB" | "DBO.SP_HELP_JOB" | "MSDB.DBO.SP_HELP_JOB" => {
                    self.run_sp_help_job(&call.params, &mut outputs)?;
                }
                name if name.contains("SP_CDC_") && self.run_capture_procedure(name, &call.params, &mut outputs)? => {}
                "SP_UPDATESTATS" | "DBO.SP_UPDATESTATS" | "SYS.SP_UPDATESTATS" => {
                    self.run_sp_updatestats(&call.params, &mut outputs)?;
                }
                "SP_CREATESTATS" | "DBO.SP_CREATESTATS" | "SYS.SP_CREATESTATS" => {
                    self.run_sp_createstats(&call.params, &mut outputs)?;
                }
                "SP_MSFOREACHTABLE" | "DBO.SP_MSFOREACHTABLE" | "SYS.SP_MSFOREACHTABLE" => {
                    self.run_sp_msforeachtable(&call.params, &mut outputs)?;
                }
                "SP_MSFOREACHDB" | "DBO.SP_MSFOREACHDB" | "SYS.SP_MSFOREACHDB" => {
                    self.run_sp_msforeachdb(&call.params, &mut outputs)?;
                }
                "SP_CHANGEDBOWNER" | "DBO.SP_CHANGEDBOWNER" | "SYS.SP_CHANGEDBOWNER" => {
                    self.run_sp_changedbowner(&call.params)?;
                }
                "SP_RENAMEDB" | "DBO.SP_RENAMEDB" | "SYS.SP_RENAMEDB" => {
                    self.run_sp_renamedb(&call.params, &mut outputs)?;
                }
                "SP_HELPDBFIXEDROLE" | "DBO.SP_HELPDBFIXEDROLE" | "SYS.SP_HELPDBFIXEDROLE" => {
                    self.run_sp_helpdbfixedrole(&call.params, &mut outputs)?;
                }
                "SP_HELPLOGINS" | "DBO.SP_HELPLOGINS" | "SYS.SP_HELPLOGINS" => {
                    self.run_sp_helplogins(&call.params, &mut outputs)?;
                }
                "SP_HELPSRVROLEMEMBER"
                | "DBO.SP_HELPSRVROLEMEMBER"
                | "SYS.SP_HELPSRVROLEMEMBER" => {
                    self.run_sp_helpsrvrolemember(&call.params, &mut outputs)?;
                }
                "SP_LINKEDSERVERS" | "DBO.SP_LINKEDSERVERS" | "SYS.SP_LINKEDSERVERS" => {
                    self.run_sp_linkedservers(&mut outputs)?;
                }
                "SP_HELPSERVER" | "DBO.SP_HELPSERVER" | "SYS.SP_HELPSERVER" => {
                    self.run_sp_helpserver(&call.params, &mut outputs)?;
                }
                "SP_SERVEROPTION" | "DBO.SP_SERVEROPTION" | "SYS.SP_SERVEROPTION" => {
                    self.run_sp_serveroption(&call.params)?;
                }
                "SP_HELPLINKEDSRVLOGIN"
                | "DBO.SP_HELPLINKEDSRVLOGIN"
                | "SYS.SP_HELPLINKEDSRVLOGIN" => {
                    self.run_sp_helplinkedsrvlogin(&call.params, &mut outputs)?;
                }
                "SP_DROPLINKEDSRVLOGIN"
                | "DBO.SP_DROPLINKEDSRVLOGIN"
                | "SYS.SP_DROPLINKEDSRVLOGIN" => {
                    self.run_sp_droplinkedsrvlogin(&call.params)?;
                }
                "SP_TESTLINKEDSERVER"
                | "DBO.SP_TESTLINKEDSERVER"
                | "SYS.SP_TESTLINKEDSERVER" => {
                    self.run_sp_testlinkedserver(&call.params)?;
                }
                "SP_SETAPPROLE" | "DBO.SP_SETAPPROLE" | "SYS.SP_SETAPPROLE" => {
                    self.run_sp_setapprole(&call.params, &mut outputs)?;
                }
                "SP_UNSETAPPROLE" | "DBO.SP_UNSETAPPROLE" | "SYS.SP_UNSETAPPROLE" => {
                    self.run_sp_unsetapprole(&call.params)?;
                }
                "SP_DATATYPE_INFO_100"
                | "DBO.SP_DATATYPE_INFO_100"
                | "SYS.SP_DATATYPE_INFO_100" => {
                    self.run_sp_datatype_info_100(&call.params, &mut outputs)?;
                }
                "SP_SPECIAL_COLUMNS_100"
                | "DBO.SP_SPECIAL_COLUMNS_100"
                | "SYS.SP_SPECIAL_COLUMNS_100" => {
                    self.run_sp_special_columns_100(&call.params, &mut outputs)?;
                }
                "SP_STATISTICS_100" | "DBO.SP_STATISTICS_100" | "SYS.SP_STATISTICS_100" => {
                    self.run_sp_statistics_100(&call.params, &mut outputs)?;
                }
                "SP_COLUMNS_MANAGED" | "DBO.SP_COLUMNS_MANAGED" | "SYS.SP_COLUMNS_MANAGED" => {
                    self.run_sp_columns_managed(&call.params, &mut outputs)?;
                }
                "SP_PROCEDURE_PARAMS_100_MANAGED"
                | "DBO.SP_PROCEDURE_PARAMS_100_MANAGED"
                | "SYS.SP_PROCEDURE_PARAMS_100_MANAGED" => {
                    self.run_sp_procedure_params_100_managed(&call.params, &mut outputs)?;
                }
                "SP_ENUM_OLEDB_PROVIDERS"
                | "DBO.SP_ENUM_OLEDB_PROVIDERS"
                | "SYS.SP_ENUM_OLEDB_PROVIDERS" => {
                    self.run_sp_enum_oledb_providers(&mut outputs)?;
                }
                "SP_OLEDB_RO_USRNAME"
                | "DBO.SP_OLEDB_RO_USRNAME"
                | "SYS.SP_OLEDB_RO_USRNAME" => {
                    self.run_sp_oledb_ro_usrname(&mut outputs)?;
                }
                "XP_INSTANCE_REGREAD"
                | "DBO.XP_INSTANCE_REGREAD"
                | "SYS.XP_INSTANCE_REGREAD"
                | "MASTER.DBO.XP_INSTANCE_REGREAD" => {
                    self.run_xp_instance_regread(&call.params, &mut outputs)?;
                }
                "XP_QV" | "DBO.XP_QV" | "SYS.XP_QV" | "MASTER.DBO.XP_QV" => {
                    self.run_xp_qv(&mut outputs)?;
                }
                "SP_HELPFILEGROUP" | "DBO.SP_HELPFILEGROUP" | "SYS.SP_HELPFILEGROUP" => {
                    self.run_sp_helpfilegroup(&mut outputs)?;
                }
                "SP_HELPSRVROLE" | "DBO.SP_HELPSRVROLE" | "SYS.SP_HELPSRVROLE" => {
                    self.run_sp_helpsrvrole(&mut outputs)?;
                }
                "SP_HELPLANGUAGE" | "DBO.SP_HELPLANGUAGE" | "SYS.SP_HELPLANGUAGE" => {
                    self.run_sp_helplanguage(&call.params, &mut outputs)?;
                }
                "SP_DBCMPTLEVEL" | "DBO.SP_DBCMPTLEVEL" | "SYS.SP_DBCMPTLEVEL" => {
                    self.run_sp_dbcmptlevel(&call.params, &mut outputs)?;
                }
                "SP_VALIDNAME" | "DBO.SP_VALIDNAME" | "SYS.SP_VALIDNAME" => {
                    self.run_sp_validname(&call.params)?;
                }
                "SP_SEQUENCE_GET_RANGE"
                | "DBO.SP_SEQUENCE_GET_RANGE"
                | "SYS.SP_SEQUENCE_GET_RANGE" => {
                    self.run_sp_sequence_get_range(&call.params, &mut outputs)?;
                }
                "SP_SETTRIGGERORDER" | "DBO.SP_SETTRIGGERORDER" | "SYS.SP_SETTRIGGERORDER" => {
                    self.run_sp_settriggerorder(&call.params)?;
                }
                "SP_ADDLOGIN" | "DBO.SP_ADDLOGIN" | "SYS.SP_ADDLOGIN" => {
                    self.run_sp_addlogin(&call.params)?;
                }
                "SP_DROPLOGIN" | "DBO.SP_DROPLOGIN" | "SYS.SP_DROPLOGIN" => {
                    self.run_sp_droplogin(&call.params)?;
                }
                "SP_QUERY_STORE_FLUSH_DB"
                | "DBO.SP_QUERY_STORE_FLUSH_DB"
                | "SYS.SP_QUERY_STORE_FLUSH_DB" => {
                    self.flush_query_store_for_current_db()?;
                }
                "XP_MSVER" | "DBO.XP_MSVER" | "SYS.XP_MSVER" | "MASTER.DBO.XP_MSVER" => {
                    self.run_xp_msver(&mut outputs)?;
                }
                _other => {
                    let (schema_opt, proc_name) = split_two_part_name(&call.proc_name);
                    let schema_opt = schema_opt.filter(|schema| !schema.is_empty());
                    let schema = schema_opt.unwrap_or("dbo");
                    let mod_opt = self.find_module_cached(schema, proc_name, Some("P"))?.or_else(|| {
                        if schema_opt.is_none() {
                            self.find_module_cached("dbo", proc_name, Some("P"))
                                .ok()
                                .flatten()
                        } else {
                            None
                        }
                    });
                    if let Some(m) = mod_opt {
                        let db_now = self.current_db();
                        if !proc_name.starts_with('#') && !self.is_current_principal_sysadmin() {
                            crate::security::check_object_permission_with_chain(
                                &self.conn,
                                &db_now,
                                self.current_user_name(),
                                m.object_id,
                                "EXECUTE",
                                self.cold().ownership_chain_schema.as_deref(),
                            )
                            .map_err(|error| error.in_module(Some(call.proc_name.as_str().into())))?;
                        }
                        self.run_user_procedure(&m.definition, &call.params, m.object_id, &m.schema_name, &call.proc_name, &mut outputs)
                            .map_err(|mut error| {
                                // What fails before the body belongs to line 0.
                                error.locate(0, Some(&call.proc_name.as_str().into()));
                                error
                            })?;
                    } else if let Some(fn_mod) = self
                        .find_module_cached(schema, proc_name, Some("FN"))?
                        .or_else(|| {
                            if schema_opt.is_none() {
                                self.find_module_cached("dbo", proc_name, Some("FN"))
                                    .ok()
                                    .flatten()
                            } else {
                                None
                            }
                        })
                    {
                        let db_now = self.current_db();
                        if !self.is_current_principal_sysadmin() {
                            crate::security::check_object_permission_with_chain(
                                &self.conn,
                                &db_now,
                                self.current_user_name(),
                                fn_mod.object_id,
                                "EXECUTE",
                                self.cold().ownership_chain_schema.as_deref(),
                            )?;
                        }
                        if self.has_staged_ops() {
                            self.materialize_tx_to_sqlite()?;
                        }
                        self.exec_scalar_udf_as_proc(
                            &fn_mod.definition,
                            fn_mod.object_id,
                            &fn_mod.schema_name,
                            &call.proc_name,
                            &call.params,
                            &mut outputs,
                        )?;
                    } else if let Some(error) = self.uncallable(&call.proc_name)? {
                        return Err(error);
                    } else {
                        return Err(SqlError::new(
                            2812,
                            16,
                            62,
                            format!("Could not find stored procedure '{}'.", call.proc_name),
                        ));
                    }
                }
            }
            Ok(())
        })();
        let elapsed_us = started.elapsed().as_micros() as u64;
        if self
            .shared
            .metrics
            .record_query_duration_for_session(self.session_id, elapsed_us)
        {
            tracing::warn!(
                spid = self.session_id,
                elapsed_ms = elapsed_us / 1000,
                rpc = %name_upper,
                "Slow RPC execution"
            );
            if let Some(statement) = &statement {
                tracing::warn!(spid = self.session_id, %statement, "Slow statement");
            }
        }
        if crate::sys_procs::scripts::sends_no_counts(&name_upper) {
            for output in outputs {
                let rows = matches!(output, ExecOutput::ResultSet(_));
                out_vec.push(output);
                if rows {
                    out_vec.push(ExecOutput::Uncounted);
                }
            }
        } else {
            out_vec.extend(outputs);
        }
        if let Err(e) = rpc_res {
            self.shared.metrics.record_error(e.number);
            return Err(e);
        }
        Ok(())
    }


    /// The procedure that `EXEC @name` runs.
    fn named_procedure(&self, variable: &str) -> Result<ObjectName, SqlError> {
        let (sql_type, value) = self.cold().vars.get(&variable.name_key())
            .ok_or_else(|| SqlError::undeclared_variable(variable))?;
        if !matches!(sql_type, SqlType::Char(_) | SqlType::VarChar(_) | SqlType::NChar(_) | SqlType::NVarChar(_)) {
            return Err(ends_batch(SqlError::new(8199, 16, 1,
                "In EXECUTE <procname>, procname can only be a literal or variable of type char, varchar, nchar, or nvarchar.")));
        }
        if value.is_null() {
            return Ok(ObjectName::single(""));
        }
        let text = value.to_display_string();
        match pockettsql_parser::parse_object_name(&text) {
            Ok(name) if name.parts.len() <= 4 => Ok(name),
            Err(_) if !text.is_empty() && !text.contains('.') => Ok(ObjectName::single(text)),
            _ => Err(ends_batch(SqlError::new(203, 16, 2, format!("The name '{text}' is not a valid identifier.")))),
        }
    }

    /// The other database whose procedure EXEC runs.
    fn called_database(&self, name: &ObjectName) -> Result<Option<String>, SqlError> {
        let bare = name.table_name().to_ascii_lowercase();
        let Some(database) = name.db_name().filter(|db| !db.is_empty() && !db.same_name(&self.current_db_cached))
        else { return Ok(None) };
        // The other system procedures do not depend on the database here.
        if !reads_database(&bare) && (bare.starts_with("sp_") || bare.starts_with("xp_")) {
            return Ok(None);
        }
        if self.instance.resolve_database_name(database)?.is_none() {
            return Err(SqlError::new(911, 16, 4, format!(
                "Database '{database}' does not exist. Make sure that the name is entered correctly.")));
        }
        Ok(Some(database.to_owned()))
    }

    pub(super) fn run_exec_stmt(
        &mut self,
        exec_stmt: &ExecStmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if let Some(variable) = &exec_stmt.name_variable {
            let named = ExecStmt {
                name_variable: None, proc_name: self.named_procedure(variable)?, ..exec_stmt.clone()
            };
            return self.run_exec_stmt(&named, outputs);
        }
        if let Some(user) = &exec_stmt.as_user {
            // The user lasts as long as the batch, also when it fails.
            let depth = self.cold().user_stack.len();
            self.exec_stmt(&Stmt::ExecuteAsUser(user.clone()), &mut Vec::new())?;
            let batch = ExecStmt { as_user: None, ..exec_stmt.clone() };
            let result = self.run_exec_stmt(&batch, outputs);
            self.cold_mut().user_stack.truncate(depth);
            self.sync_runtime_user();
            return result;
        }
        if let Some(srv_name) = &exec_stmt.at_server {
            let cfg = self.instance.get_linked_server(srv_name)?.ok_or_else(|| {
                SqlError::new(
                    7202,
                    11,
                    2,
                    format!(
                        "Could not find server '{srv_name}' in sys.servers. Verify that the correct server name was specified."
                    ),
                )
            })?;
            let sql_template = exec_stmt
                .args
                .first()
                .map(|a| self.eval_expr_typed(&a.value, None))
                .transpose()?
                .map(|v| v.to_display_string())
                .unwrap_or_default();
            let mut param_vals = Vec::with_capacity(exec_stmt.args.len().saturating_sub(1));
            for arg in exec_stmt.args.iter().skip(1) {
                param_vals.push(self.eval_expr_typed(&arg.value, None)?);
            }
            let rendered = render_positional_placeholders(&sql_template, &param_vals);
            let is_local = cfg.data_source.is_empty()
                || cfg.data_source.eq_ignore_ascii_case("localhost")
                || cfg.data_source.eq_ignore_ascii_case("127.0.0.1")
                || cfg.data_source.eq_ignore_ascii_case("(local)")
                || self
                    .instance
                    .resolve_database_name(&cfg.data_source)
                    .ok()
                    .flatten()
                    .is_some();
            if is_local {
                let prev_db = self.current_db();
                let target_db = cfg
                    .catalog
                    .clone()
                    .filter(|c| !c.is_empty())
                    .or_else(|| {
                        if !cfg.data_source.is_empty()
                            && !cfg.data_source.eq_ignore_ascii_case("localhost")
                            && !cfg.data_source.eq_ignore_ascii_case("127.0.0.1")
                            && !cfg.data_source.eq_ignore_ascii_case("(local)")
                        {
                            Some(cfg.data_source.clone())
                        } else {
                            None
                        }
                    });
                if let Some(ref tdb) = target_db
                    && !tdb.same_name(&prev_db)
                {
                    self.execute_batch(&format!("USE [{}]", tdb.replace(']', "]]")))?;
                }
                let exec_res = self.execute_batch(&rendered);
                if target_db.is_some() && !self.current_db().same_name(&prev_db) {
                    let _ = self.execute_batch(&format!("USE [{}]", prev_db.replace(']', "]]")));
                }
                outputs.extend(exec_res?);
            } else {
                let client = self.instance.linked_server_client().ok_or_else(|| {
                    SqlError::internal("No LinkedServerClient configured on server instance.")
                })?;
                let rs = client.execute_query(&cfg, &rendered)?;
                self.rowcount = rs.rows.len() as i32;
                outputs.push(ExecOutput::ResultSet(rs));
            }
            return Ok(());
        }
        if let Some(rv) = &exec_stmt.return_var
            && !self.cold().vars.contains_key(&rv.name_key())
        {
            return Err(SqlError::undeclared_variable(rv));
        }
        let mut rpc_params = Vec::with_capacity(exec_stmt.args.len());
        let mut caller_var_refs: Vec<(usize, String)> = Vec::new();
        let mut cursor_out_targets: Vec<(Option<String>, usize, String)> = Vec::new();
        let mut cursor_arguments = Vec::new();
        for (idx, arg) in exec_stmt.args.iter().enumerate() {
            if let Expr::Var(v) = &arg.value {
                let vkey = v.name_key();
                if self.cold().cursor_vars.contains_key(&vkey) {
                    cursor_arguments.push((idx, vkey.clone()));
                    if arg.is_output {
                        cursor_out_targets.push((
                            arg.name.as_ref().map(|n| n.trim_start_matches('@').name_key()),
                            idx,
                            vkey,
                        ));
                    }
                    rpc_params.push(RpcParam::simple(
                        arg.name.clone().map(|n| format!("@{n}")),
                        SqlValue::Null,
                        SqlType::NVarChar(None),
                        arg.is_output,
                    ));
                    continue;
                }
                let tv_key = format!("@{vkey}");
                if let Some(tm) = self.cold().temp_tables.get(&tv_key).cloned() {
                    let rows = self.read_all_table_rows(&tm)?;
                    let cols = tm
                        .columns
                        .iter()
                        .map(|c| (c.name.clone(), c.sql_type.clone()))
                        .collect();
                    rpc_params.push(RpcParam {
                        name: arg.name.clone().map(|n| format!("@{n}")),
                        value: SqlValue::Null,
                        sql_type: SqlType::NVarChar(None),
                        is_output: false,
                        is_encrypted: false,
                        use_default: false,
                        tvp_type: Some(tm.table_name.clone()),
                        tvp_cols: cols,
                        tvp_rows: Some(rows),
                    });
                    continue;
                }
            }
            if matches!(arg.value, Expr::Default) {
                let mut param = RpcParam::simple(
                    arg.name.clone().map(|n| format!("@{n}")), SqlValue::Null, SqlType::Null, false);
                param.use_default = true;
                rpc_params.push(param);
                continue;
            }
            let value = &arg.value;
            let val = if exec_stmt.dynamic && idx == 0 {
                self.dynamic_text(value)?
            } else {
                self.eval_expr_typed(value, None)?
            };
            if arg.is_output
                && let Expr::Var(v) = &arg.value {
                    caller_var_refs.push((idx, v.clone()));
                }
            let sql_type = match value {
                Expr::Var(name) => self.cold().vars.get(&name.name_key()).map(|(ty, _)| ty.clone()).unwrap_or_else(|| val.default_type()),
                _ => argument_type(value).unwrap_or_else(|| val.default_type()),
            };
            rpc_params.push(RpcParam::simple(
                arg.name.clone().map(|n| format!("@{n}")),
                val,
                sql_type,
                arg.is_output,
            ));
        }

        let proc_name = exec_stmt.proc_name.display();
        // The text is a level of its own, below that of sp_executesql.
        let levels = if exec_stmt.dynamic {
            1
        } else if exec_stmt.proc_name.table_name().eq_ignore_ascii_case("sp_executesql") {
            check_statement_types(&rpc_params)?;
            2
        } else {
            0
        };
        if levels > 0 && self.cold().nestlevel + levels > 32 {
            return Err(SqlError::new(217, 16, 1,
                "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32)."))
                .map_err(|e: SqlError| if levels == 2 { e.with_line(1).in_module(Some("sp_executesql".into())) } else { e });
        }
        // The procedure of another database runs in that database.
        let database = self.current_db();
        if let Some(other) = self.called_database(&exec_stmt.proc_name)? {
            self.require_cross_db_access(&other)?;
            self.switch_database_internal(&other)?;
        }
        self.cold_mut().cursor_output_handoff.clear();
        let mut rpc_outputs = Vec::new();
        // EXEC accumulates results in a child vector before appending them
        // to its caller. Keep lifecycle events relative to the outer stream.
        let parent_base = self.cold_mut().transaction_trace.as_mut().map(|trace| {
            std::mem::replace(&mut trace.base, trace.position)
        });
        self.cold_mut().cursor_arguments = if levels == 2 { cursor_arguments } else { Vec::new() };
        self.cold_mut().nestlevel += levels;
        let rpc_res = if exec_stmt.dynamic {
            self.enter_module_users(0, None).and_then(|users| {
                let res = self.execute_rpc_into(
                    RpcCall {
                        proc_name,
                        proc_id: None,
                        params: rpc_params,
                    },
                    &mut rpc_outputs,
                );
                self.leave_module_users(users);
                res
            })
        } else {
            self.execute_rpc_into(
                RpcCall {
                    proc_name,
                    proc_id: None,
                    params: rpc_params,
                },
                &mut rpc_outputs,
            )
        };
        self.cold_mut().nestlevel -= levels;
        let returned = if self.current_db() != database {
            self.switch_database_internal(&database)
        } else {
            Ok(())
        };
        if let (Some(trace), Some(base)) = (&mut self.cold_mut().transaction_trace, parent_base) {
            trace.base = base;
            trace.position = base + outputs.len() + rpc_outputs.len();
        }
        returned?;
        let handoff = std::mem::take(&mut self.cold_mut().cursor_output_handoff);
        if !handoff.is_empty() && !cursor_out_targets.is_empty() {
            let mut pos_cur_idx = 0usize;
            for (param_key, cur_state) in handoff {
                let pclean = param_key.trim_start_matches('@');
                let target_vkey = cursor_out_targets
                    .iter()
                    .find(|(aname, _, _)| aname.as_deref() == Some(pclean))
                    .map(|(_, _, vk)| vk.clone())
                    .or_else(|| {
                        let res = cursor_out_targets
                            .iter()
                            .filter(|(aname, _, _)| aname.is_none())
                            .nth(pos_cur_idx)
                            .map(|(_, _, vk)| vk.clone());
                        if res.is_some() {
                            pos_cur_idx += 1;
                        }
                        res
                    });
                if let Some(vk) = target_vkey {
                    self.cold_mut().cursor_vars.insert(vk, Some(cur_state));
                }
            }
            self.sync_cursor_status();
        }

        // Copy OUTPUT values in call-site order. On failure SQL Server
        // keeps earlier assignments and leaves the status slot untouched.
        let mut return_val = None;
        let mut returned = Vec::new();
        rpc_outputs.retain(|out| match out {
            ExecOutput::ScalarReturn { value, .. } => {
                return_val = Some(value.clone());
                false
            }
            ExecOutput::ReturnValue { name, value, sql_type } => {
                if name == "RETURN_VALUE" {
                    return_val = Some(value.clone());
                } else {
                    returned.push((name.trim_start_matches('@').to_owned(), sql_type.clone(), value.clone()));
                }
                false
            }
            _ => true,
        });
        let mut positional = 0;
        for (idx, caller) in caller_var_refs {
            let slot = if let Some(name) = &exec_stmt.args[idx].name {
                returned.iter().find(|(n, _, _)| n.same_name(name.trim_start_matches('@')))
            } else {
                let result = returned.get(positional);
                positional += 1;
                result
            };
            if let Some((_, source, value)) = slot
                && let Some((target, current)) = self.cold_mut().vars.get_mut(&caller.name_key())
            {
                *current = super::rpc_arguments::convert_parameter(value.clone(), source, target, 2)
                    // The procedure has run, so the error ends the batch and its transaction.
                    .map_err(|error| SqlError { aborts_batch: true, ..error })?;
            }
        }
        // A failed status/functional return conversion leaves the caller's
        // value unchanged. Never store the source in a differently typed slot.
        let assign_return = |session: &mut Self, status: Option<SqlValue>| -> Result<(), SqlError> {
            if let Some(rv) = &exec_stmt.return_var {
                let (ty, current) = session.cold_mut().vars.get_mut(&rv.name_key())
                    .ok_or_else(|| SqlError::undeclared_variable(rv))?;
                match coerce_value(status.or(return_val).unwrap_or(SqlValue::Int(0)), ty) {
                    Ok(value) => *current = value,
                    Err(err) if matches!(err.number, 220 | 244 | 245 | 248 | 8114 | 8115) => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        };
        if let Err(e) = rpc_res {
            outputs.extend(rpc_outputs);
            if e.number == 266 {
                assign_return(self, (levels > 0).then_some(SqlValue::Int(266)))?;
            } else if super::stmt_dispatch::raised_by_procedure(e.number) && !super::stmt_dispatch::runs_statements(exec_stmt) {
                assign_return(self, Some(SqlValue::Int(1)))?;
            } else if self.ends_scope_only(&e) {
                // A text that ended early returns the error. A procedure leaves the variable alone.
                if levels > 0 {
                    assign_return(self, Some(SqlValue::Int(e.number)))?;
                }
            }
            return Err(e);
        }

        if let Some(rs_spec) = &exec_stmt.result_sets {
            self.apply_result_sets_spec(&mut rpc_outputs, rs_spec)
                .map_err(|e| {
                    let is_text = exec_stmt.proc_name.table_name().eq_ignore_ascii_case("sp_executesql");
                    if is_text { e } else { e.with_line(1).in_module(Some(exec_stmt.proc_name.display().into())) }
                })?;
        }
        outputs.extend(rpc_outputs);

        // The status of a text is its last @@ERROR.
        let status = (levels > 0).then_some(SqlValue::Int(self.last_error));
        assign_return(self, status)?;
        Ok(())
    }

    pub(super) fn run_sp_executesql_rpc(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let Some(stmt_param) = params.first() else {
            let mut error = SqlError::new(201, 16, 10,
                "Procedure or function 'sp_executesql' expects parameter '@statement', which was not supplied.");
            error.locate(1, Some(&"sp_executesql".into()));
            return Err(error);
        };
        let stmt_sql = stmt_param.value.to_display_string();

        let signature = params.get(1).filter(|p| !p.value.is_null()).map(|p| p.value.to_display_string());
        let declared = match signature.as_deref().map(str::trim).filter(|s| !s.is_empty())
            .map(|s| self.parse_pdef_shared(s)).transpose()
        {
            Ok(d) => d,
            Err(err) if err.number == 10725 => {
                if let Ok(parsed) = self.parse_dynamic_text(&stmt_sql, std::iter::empty())
                    && let [batch] = parsed.batches.as_slice()
                    && let Err(var_err) = batch.variables.check_with_tables(std::iter::empty())
                {
                    return Err(err.followed_by(var_err));
                }
                return Err(err);
            }
            Err(err) => return Err(err),
        };
        let names = || declared.iter().flat_map(|list| list.iter().map(|d| (d.orig_name.as_ref(), d.is_table)));
        let parsed = self.parse_dynamic_text(&stmt_sql, names())?;
        if let [batch] = parsed.batches.as_slice() {
            batch.variables.check_with_tables(names())?;
            self.check_batch(batch)?;
            let parameters = declared.iter().flat_map(|list| list.iter())
                .filter(|d| !d.is_table).map(|d| (d.orig_name.to_string(), d.sql_type.clone()));
            self.check_text(&stmt_sql, &batch.statements, parameters)?;
        }
        if self.needs_replica_boundary(&parsed) && !self.statement_publication(&parsed) {
            let start = outputs.len();
            let result = self.with_replica_boundary(|session| {
                let outcome = session.run_parsed_rpc(params, outputs, stmt_sql, &parsed);
                match outcome {
                    Err(error) if !session.cold().approved_prefix => Err(error),
                    _ => Ok(outcome),
                }
            });
            if result.is_err() { outputs.truncate(start); }
            return result?;
        }
        self.run_parsed_rpc(params, outputs, stmt_sql, &parsed)
    }

    /// The name of a table type that a parameter declares, if it is one.
    pub(super) fn table_type_name(&self, declared: &SqlType) -> Result<Option<ObjectName>, SqlError> {
        let SqlType::UserDefined(name) = declared else { return Ok(None) };
        let name = pockettsql_parser::parse_object_name(name)?;
        if self.resolve_alias_obj(&name)?.is_some() {
            return Ok(None);
        }
        let found = find_table_type(&self.conn, name.schema_name().unwrap_or("dbo"), name.table_name())?.is_some();
        Ok(found.then_some(name))
    }

    fn run_parsed_rpc(&mut self, params: &[RpcParam], outputs: &mut Vec<ExecOutput>, stmt_sql: String, parsed: &ParsedBatchEntry) -> Result<(), SqlError> {
        let start = outputs.len();
        let cursor_arguments = std::mem::take(&mut self.cold_mut().cursor_arguments);
        let batches = &parsed.batches;
        let has_write = parsed.has_write;
        if has_write
            && !self.skips_request(parsed)
            && !self.in_execute_batch
            && !self.replication_suppressed
            && let Some(hook) = self.instance.replication_hook()
            && !hook.is_leader()
        {
            return Err(SqlError::new(
                3906,
                16,
                1,
                format!(
                    "Failed to update database \"{}\" because the database is read-only.",
                    self.current_db()
                ),
            ));
        }

        let needs_wal_sql = self.replay_request(parsed);
        let mut child_vars = HashMap::new();
        let mut decl_inits: Vec<String> = Vec::new();
        let mut table_params: Vec<(String, ObjectName, Option<&RpcParam>)> = Vec::new();
        let mut output_names: Vec<(String, Option<String>)> = Vec::new();
        // The cursor variables of the text and the ones of the caller that they stand for.
        let mut cursor_params: Vec<(String, String, bool)> = Vec::new();

        let pdef_str = params.get(1).filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string()).unwrap_or_default();
        let pdef_trimmed = pdef_str.trim();
        let arguments = params.get(2..).unwrap_or_default();
        // An empty text does not look at its arguments.
        if !pdef_trimmed.is_empty() || !arguments.is_empty() && !stmt_sql.trim().is_empty() {
            use crate::engine::BoundSignature;
            let key = self.signature_key(None, &stmt_sql, pdef_trimmed);
            let (decls, cached) = match self.shared.pdef_cache.signature(&key) {
                Some(BoundSignature::Dynamic(decls)) => (decls, true),
                _ if pdef_trimmed.is_empty() => (Arc::default(), false),
                _ => (self.parse_pdef_shared(pdef_trimmed)?, false),
            };
            let bindings = super::rpc_arguments::bind(
                "", &decls, |d| &d.name_lower, arguments, super::rpc_arguments::rpc_name,
                |d| d.default_init.is_none().then(|| d.missing_argument(pdef_trimmed, &stmt_sql)),
            )?;
            child_vars.reserve(decls.len());
            for (i, d) in decls.iter().enumerate() {
                bindings.check_direction(i, arguments, &d.orig_name, d.is_output)?;
                if d.is_cursor {
                    if bindings.position(i).is_none() {
                        return Err(d.missing_argument(pdef_trimmed, &stmt_sql));
                    }
                    let given = bindings.position(i).and_then(|pos| cursor_arguments.iter().find(|(at, _)| *at == pos + 2));
                    if let Some((at, variable)) = given {
                        let is_output = params[*at].is_output;
                        if is_output && matches!(self.cold().cursor_vars.get(variable), Some(Some(_))) {
                            return Err(SqlError::new(16951, 16, 1, format!(
                                "The variable '@{variable}' cannot be used as a parameter because a CURSOR OUTPUT parameter must not have a cursor allocated to it before execution of the procedure.")));
                        }
                        cursor_params.push((d.name_lower.to_string(), variable.clone(), is_output));
                    }
                    continue;
                }
                if let Some(table_type) = self.table_type_name(&d.sql_type)? {
                    let provided = bindings.given(i, arguments);
                    if needs_wal_sql {
                        decl_inits.push(self.table_parameter_sql(&d.orig_name, &table_type, provided)?);
                    }
                    table_params.push((d.orig_name.to_string(), table_type, provided));
                    continue;
                }
                let (target, _) = resolve_sql_type_alias(&self.conn, &d.sql_type)?;
                let provided = bindings.position(i).map(|pos| &arguments[pos]);
                let (var_type, val) = match provided.filter(|p| !p.use_default) {
                    Some(p)
                        if p.is_encrypted
                            || (matches!(&p.value, SqlValue::Binary(_))
                                && !matches!(
                                    &target,
                                    SqlType::Binary(_)
                                        | SqlType::VarBinary(_)
                                        | SqlType::RowVersion
                                )) =>
                    {
                        (SqlType::VarBinary(Some(8000)), p.value.clone())
                    }
                    Some(p) => (
                        target.clone(),
                        super::rpc_arguments::input(p, &target, cached)?,
                    ),
                    None => {
                        if let Some(def_expr) = &d.default_init {
                            let dv = self.eval_expr_typed(def_expr, Some(&target))?;
                            (target.clone(), dv)
                        } else {
                            return Err(d.missing_argument(pdef_trimmed, &stmt_sql));
                        }
                    }
                };
                if provided.map(|p| p.is_output).unwrap_or(false) {
                    output_names.push((
                        d.orig_name.to_string(),
                        provided.and_then(|p| p.name.clone()),
                    ));
                }
                if needs_wal_sql {
                    let clean_name = d.orig_name.trim_start_matches('@');
                    decl_inits.push(format!(
                        "DECLARE @{clean_name} {} = {};",
                        var_type.serialize_spec(),
                        render_tsql_literal(&val)
                    ));
                }
                child_vars.insert(
                    d.name_lower.to_string(),
                    (var_type, val),
                );
            }
            if !cached && !self.transaction.schema_changed() {
                self.shared.pdef_cache.publish_signature(key, BoundSignature::Dynamic(decls));
            }
        }

        if contains_ascii_ignore_case(&stmt_sql, "query_store") && !parsed.has_ddl {
            let _ = self.flush_query_store_for_current_db();
        }

        let db_at_start = self.current_db();
        let replay_sql = self.execution_mode().replay_sql(&stmt_sql);
        // Split writes declare current values, including reassigned parameters.
        let sources = self.publication_sources(parsed, &stmt_sql, &replay_sql)?;
        let replay_sql = if needs_wal_sql && !decl_inits.is_empty() {
            std::borrow::Cow::Owned(format!("{}\n{replay_sql}", decl_inits.join("\n")))
        } else { replay_sql };
        let armed = needs_wal_sql && self.arm_terminal_commit(parsed, &replay_sql);
        let saved_vars = std::mem::replace(&mut self.cold_mut().vars, child_vars);
        let own_cursors = cursor_params.iter().map(|(name, variable, is_output)| {
            let cursor = if *is_output { None } else { self.cold_mut().cursor_vars.get_mut(variable).and_then(Option::take) };
            (name.clone(), cursor)
        }).collect();
        let cursors = self.enter_cursor_scope(own_cursors);
        let caller = self.cold_mut().module_name.take();
        let module_schema = self.cold_mut().module_schema.take();
        let saved_scope_id = self.cold_mut().scope_identity.take();
        let saved_chain = self.cold_mut().ownership_chain_schema.take();
        let entry_trancount = self.transaction.depth();
        let mut progress = 0;
        let parent_batch = self.in_execute_batch;
        self.in_execute_batch |= needs_wal_sql;
        let tables = self.enter_table_scope();
        // USE lasts until the end of the batch that has it. The client does
        // not see the change.
        let database = self.current_db();
        let nested = std::mem::replace(&mut self.cold_mut().quiet_database_change, true);
        let last_res = self.with_module_options(|session| {
            for (name, table_type, argument) in table_params {
                session.bind_table_parameter(&name, &table_type, argument)?;
            }
            let mut last_res = Ok(FlowSignal::None);
            for b in batches.iter() {
                if let Some(c) = session.cold.as_deref_mut() {
                    c.scope_identity = None;
                }
                session.hoist_declares(&b.statements);
                let parsing = session.parseonly;
                session.parseonly = b.parse_only.unwrap_or(parsing);
                if !session.parseonly && !b.ignored_databases.is_empty() {
                    outputs.extend(b.ignored_databases.iter().map(|name| {
                        ExecOutput::info(2701, 0, 99, format!(
                            "Database name '{name}' ignored, referencing object in tempdb."
                        ))
                    }));
                }
                let prev_froid = std::mem::replace(&mut session.cold_mut().froid_in_scope, false);
                last_res = session.exec_stmt_list_tracked(&b.statements, outputs, &mut progress, sources.as_deref());
                session.cold_mut().froid_in_scope = prev_froid;
                session.parseonly = parsing;
                if last_res.is_err() {
                    break;
                }
            }
            last_res
        });
        self.cold_mut().quiet_database_change = nested;
        // Restore caller's database context even when inside an open transaction.
        let last_res = if self.current_db() != database {
            self.switch_database_internal(&database).and(last_res)
        } else {
            last_res
        };
        self.leave_table_scope(tables);
        self.in_execute_batch = parent_batch;
        self.cold_mut().ownership_chain_schema = saved_chain;
        self.cold_mut().scope_identity = saved_scope_id;
        let final_child_vars = std::mem::replace(&mut self.cold_mut().vars, saved_vars);
        let names: Vec<String> = cursor_params.iter().map(|(name, ..)| name.clone()).collect();
        let mut returned = self.leave_cursor_scope(cursors, &names);
        if !cursor_params.is_empty() {
            for (name, variable, _) in cursor_params {
                if let Some(cursor) = returned.remove(&name) {
                    self.cold_mut().cursor_vars.insert(variable, cursor);
                }
            }
            self.sync_cursor_status();
        }
        self.cold_mut().module_name = caller;
        self.cold_mut().module_schema = module_schema;

        let needs_wal_sql = needs_wal_sql && !self.disarm_terminal_commit(armed) && sources.is_none();
        if let Err(err) = last_res {
            if needs_wal_sql {
                self.journal_failed_request(&db_at_start, &stmt_sql, &replay_sql, parsed, progress, entry_trancount)?;
            }
            return Err(err);
        }
        if needs_wal_sql && self.transaction.depth() == 0 && !self.conn.is_autocommit()
            && let Some(ExecOutput::Error(err)) = outputs[start..].iter().find(|out| matches!(out, ExecOutput::Error(_)))
        {
            return Err(err.clone());
        }

        if needs_wal_sql {
            self.journal_request(&db_at_start, &replay_sql, has_write)?;
        }

        for (local_name, out_name) in output_names {
            if let Some((ty, val)) = final_child_vars.get(&local_name.name_key()) {
                outputs.push(ExecOutput::ReturnValue {
                    name: out_name.unwrap_or_else(|| format!("@{local_name}")),
                    sql_type: ty.clone(),
                    value: val.clone(),
                });
            }
        }

        self.check_execution_depth(entry_trancount)
    }

    fn ensure_column_bindings_table(&self) -> Result<(), SqlError> {
        self.conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS __sys_column_bindings (
                    table_object_id INTEGER NOT NULL,
                    column_id INTEGER NOT NULL,
                    kind TEXT NOT NULL,
                    module_object_id INTEGER NOT NULL,
                    PRIMARY KEY (table_object_id, column_id, kind)
                )",
            )
            .map_err(|e| self.map_sqlite_err(e))
    }

    fn has_column_bindings_table(&self) -> Result<bool, SqlError> {
        self.conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='__sys_column_bindings')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| self.map_sqlite_err(e))
    }

    pub(super) fn is_module_bound(&self, module_object_id: i64, kind: &str) -> Result<bool, SqlError> {
        if !self.has_column_bindings_table()? {
            return Ok(false);
        }
        self.conn
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM __sys_column_bindings b
                    JOIN __sys_columns c ON c.object_id = b.table_object_id AND c.column_id = b.column_id
                    WHERE b.module_object_id = ?1 AND b.kind = ?2
                )",
                params![module_object_id, kind],
                |r| r.get(0),
            )
            .map_err(|e| self.map_sqlite_err(e))
    }

    pub(super) fn clear_module_bindings(&self, module_object_id: i64) -> Result<(), SqlError> {
        if !self.has_column_bindings_table()? {
            return Ok(());
        }
        self.conn
            .execute(
                "DELETE FROM __sys_column_bindings WHERE module_object_id = ?1",
                params![module_object_id],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(())
    }

    pub(super) fn clear_table_bindings(&self, table_object_id: i64) -> Result<(), SqlError> {
        if !self.has_column_bindings_table()? {
            return Ok(());
        }
        self.conn
            .execute(
                "DELETE FROM __sys_column_bindings WHERE table_object_id = ?1",
                params![table_object_id],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(())
    }

    fn find_bound_constraint_name(&self, table_object_id: i64, column_id: i32, is_default: bool) -> Result<Option<String>, SqlError> {
        if is_default {
            self.conn
                .query_row(
                    "SELECT default_constraint_name FROM __sys_columns
                     WHERE object_id = ?1 AND column_id = ?2
                       AND COALESCE(default_constraint_name, '') LIKE '__pql_df_bind_%'",
                    params![table_object_id, column_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| self.map_sqlite_err(e))
        } else {
            self.conn
                .query_row(
                    "SELECT name FROM __sys_check_constraints
                     WHERE parent_object_id = ?1 AND parent_column_id = ?2
                       AND name LIKE '__pql_rl_bind_%'
                     LIMIT 1",
                    params![table_object_id, column_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| self.map_sqlite_err(e))
        }
    }

    fn resolve_bind_target(&self, obj_raw: &str) -> Result<(TableMeta, ColumnCatalogMeta), SqlError> {
        let parsed = pockettsql_parser::parse_object_name(obj_raw).map_err(|_| {
            SqlError::new(15253, 11, 1, format!("Syntax error parsing SQL identifier '{obj_raw}'."))
        })?;
        let default_schema = || {
            self.default_schema_of_user()
                .ok()
                .flatten()
                .map(|(s, _)| s.to_string())
                .unwrap_or_else(|| "dbo".to_string())
        };
        let (tbl_schema, tbl_name, col_name) = match parsed.parts.as_slice() {
            [t, c] => (default_schema(), t.clone(), c.clone()),
            [s, t, c] => (
                if s.is_empty() { "dbo".to_string() } else { s.clone() },
                t.clone(),
                c.clone(),
            ),
            _ => {
                return Err(SqlError::new(
                    15009,
                    16,
                    1,
                    format!(
                        "The object '{obj_raw}' does not exist in database '{}' or is invalid for this operation.",
                        self.current_db()
                    ),
                ));
            }
        };
        let meta = self.find_table_cached(&tbl_schema, &tbl_name)?.ok_or_else(|| {
            SqlError::new(
                15009,
                16,
                1,
                format!(
                    "The object '{obj_raw}' does not exist in database '{}' or is invalid for this operation.",
                    self.current_db()
                ),
            )
        })?;
        let col = meta
            .columns
            .iter()
            .find(|c| c.name.same_name(&col_name))
            .cloned()
            .ok_or_else(|| {
                SqlError::new(
                    15148,
                    16,
                    1,
                    format!(
                        "The data type or table column '{obj_raw}' does not exist or you do not have permission."
                    ),
                )
            })?;
        Ok((meta, col))
    }

    fn run_sp_bind_default_or_rule(
        &mut self,
        def_or_rule_raw: &str,
        obj_raw: &str,
        is_default: bool,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let def_parsed = pockettsql_parser::parse_object_name(def_or_rule_raw).map_err(|_| {
            SqlError::new(
                15253,
                11,
                1,
                format!("Syntax error parsing SQL identifier '{def_or_rule_raw}'."),
            )
        })?;
        let missing_def = || {
            SqlError::new(
                15016,
                16,
                1,
                format!(
                    "The {} '{def_or_rule_raw}' does not exist.",
                    if is_default { "default" } else { "rule" }
                ),
            )
        };
        let (def_schema, def_name, allow_dbo_fallback) = match def_parsed.parts.as_slice() {
            [n] => (
                self.default_schema_of_user()
                    .ok()
                    .flatten()
                    .map(|(s, _)| s.to_string())
                    .unwrap_or_else(|| "dbo".to_string()),
                n.as_str(),
                true,
            ),
            [s, n] => (
                if s.is_empty() { "dbo".to_string() } else { s.clone() },
                n.as_str(),
                false,
            ),
            _ => return Err(missing_def()),
        };
        let expected_type = if is_default { "D" } else { "R" };
        let module = match pockettsql_catalog::find_module(&self.conn, &def_schema, def_name, Some(expected_type))? {
            Some(m) => m,
            None if allow_dbo_fallback && !def_schema.same_name("dbo") => {
                pockettsql_catalog::find_module(&self.conn, "dbo", def_name, Some(expected_type))?
                    .ok_or_else(missing_def)?
            }
            None => return Err(missing_def()),
        };
        // Extract the expression after top-level `AS` using the real lexer.
        let expr_sql = extract_as_expr(&module.definition).ok_or_else(|| {
            SqlError::internal(format!(
                "Malformed {} definition for '{def_name}'.",
                if is_default { "DEFAULT" } else { "RULE" }
            ))
        })?;
        let (meta, col) = self.resolve_bind_target(obj_raw)?;
        let cname = if is_default {
            format!("__pql_df_bind_{}_{}_{}", meta.object_id, module.object_id, col.name.to_ascii_lowercase())
        } else {
            format!("__pql_rl_bind_{}_{}_{}", meta.object_id, module.object_id, col.name.to_ascii_lowercase())
        };
        let table_obj = ObjectName::from(vec![meta.schema_name.clone(), meta.table_name.clone()]);
        let add_action = if is_default {
            let expr = pockettsql_parser::parser::parse_expr_str(expr_sql)?;
            pockettsql_parser::AlterTableAction::AddConstraint(pockettsql_parser::TableConstraint::Default {
                name: Some(cname.clone()),
                definition: format!("({expr_sql})"),
                column: col.name.clone(),
                expr,
            })
        } else {
            let cond_sql = substitute_rule_var(expr_sql, &col.name)?;
            let expr = pockettsql_parser::parser::parse_expr_str(&cond_sql)?;
            pockettsql_parser::AlterTableAction::AddConstraintWithCheck {
                constraint: pockettsql_parser::TableConstraint::Check {
                    name: Some(cname.clone()),
                    expr,
                },
                with_check: false,
            }
        };
        let add_stmt = Stmt::AlterTable(pockettsql_parser::AlterTableStmt {
            name: table_obj.clone(),
            actions: vec![add_action],
            text: String::new(),
        });
        let prior_cname = self.find_bound_constraint_name(meta.object_id, col.column_id, is_default)?;
        let drop_stmt = prior_cname.as_ref().filter(|_| !is_default).map(|old_name| {
            Stmt::AlterTable(pockettsql_parser::AlterTableStmt {
                name: table_obj.clone(),
                actions: vec![pockettsql_parser::AlterTableAction::DropConstraint {
                    name: old_name.clone(),
                    if_exists: true,
                }],
                text: String::new(),
            })
        });
        let clear_prior_default = is_default && prior_cname.is_some();

        let db_now = self.current_db();
        let is_ro = self.instance.database_options.is_on(&db_now, "is_read_only");
        if !is_ro {
            if self.transaction.depth() > 0 && !self.transaction.storage_active() {
                self.materialize_tx_to_sqlite()?;
            } else if self.implicit_transactions && self.transaction.depth() == 0 {
                self.prepare_statement_transaction(&add_stmt)?;
            }
        }
        let reserve = self.transaction.depth() == 0;
        let res = self.with_statement_boundary(reserve, |session| {
            if clear_prior_default {
                // Enforce ALTER permission, schema locks, and read-only guard via exec_stmt
                // before clearing the prior bound default on __sys_columns.
                let guard_stmt = Stmt::AlterTable(pockettsql_parser::AlterTableStmt {
                    name: table_obj.clone(),
                    actions: vec![pockettsql_parser::AlterTableAction::DropConstraint {
                        name: "__pql_df_bind_guard".to_string(),
                        if_exists: true,
                    }],
                    text: String::new(),
                });
                session.exec_stmt(&guard_stmt, &mut Vec::new())?;
                if is_ro {
                    return Err(SqlError::new(
                        3906,
                        16,
                        1,
                        format!("Failed to update database \"{db_now}\" because the database is read-only."),
                    ));
                }
                session
                    .conn
                    .execute(
                        "UPDATE __sys_columns
                         SET default_expr = NULL, default_definition = NULL, default_constraint_name = NULL
                         WHERE object_id = ?1 AND column_id = ?2
                           AND COALESCE(default_constraint_name, '') LIKE '__pql_df_bind_%'",
                        params![meta.object_id, col.column_id],
                    )
                    .map_err(|e| session.map_sqlite_err(e))?;
                session.invalidate_db_schema();
            } else if let Some(ref ds) = drop_stmt {
                session.exec_stmt(ds, &mut Vec::new())?;
            }
            session.exec_stmt(&add_stmt, &mut Vec::new())?;
            if !is_default {
                session
                    .conn
                    .execute(
                        "UPDATE __sys_check_constraints SET parent_column_id = ?1 WHERE parent_object_id = ?2 AND name = ?3",
                        params![col.column_id, meta.object_id, cname],
                    )
                    .map_err(|e| session.map_sqlite_err(e))?;
            }
            session.ensure_column_bindings_table()?;
            session
                .conn
                .execute(
                    "INSERT OR REPLACE INTO __sys_column_bindings (table_object_id, column_id, kind, module_object_id) VALUES (?1, ?2, ?3, ?4)",
                    params![meta.object_id, col.column_id, expected_type, module.object_id],
                )
                .map_err(|e| session.map_sqlite_err(e))?;
            Ok(())
        });
        self.invalidate_db_schema();
        res?;
        if !self.in_execute_batch && self.replay_enabled() {
            let proc_name = if is_default { "sys.sp_bindefault" } else { "sys.sp_bindrule" };
            let replay_sql = format!(
                "EXEC {proc_name} N'{}', N'{}';",
                def_or_rule_raw.replace('\'', "''"),
                obj_raw.replace('\'', "''"),
            );
            self.journal_request(&self.current_db(), &replay_sql, true)?;
        }
        outputs.push(ExecOutput::Done);
        Ok(())
    }

    fn run_sp_unbind_default_or_rule(
        &mut self,
        obj_raw: &str,
        is_default: bool,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let (meta, col) = self.resolve_bind_target(obj_raw)?;
        let expected_type = if is_default { "D" } else { "R" };
        let existing = self.find_bound_constraint_name(meta.object_id, col.column_id, is_default)?;
        let cname = if is_default {
            "__pql_df_bind_guard".to_string()
        } else {
            existing.clone().unwrap_or_else(|| {
                format!("__pql_rl_bind_{}_0_{}", meta.object_id, col.name.to_ascii_lowercase())
            })
        };
        let table_obj = ObjectName::from(vec![meta.schema_name.clone(), meta.table_name.clone()]);
        let drop_stmt = Stmt::AlterTable(pockettsql_parser::AlterTableStmt {
            name: table_obj,
            actions: vec![pockettsql_parser::AlterTableAction::DropConstraint {
                name: cname,
                if_exists: true,
            }],
            text: String::new(),
        });
        let db_now = self.current_db();
        let is_ro = self.instance.database_options.is_on(&db_now, "is_read_only");
        if !is_ro {
            if self.transaction.depth() > 0 && !self.transaction.storage_active() {
                self.materialize_tx_to_sqlite()?;
            } else if self.implicit_transactions && self.transaction.depth() == 0 {
                self.prepare_statement_transaction(&drop_stmt)?;
            }
        }
        let reserve = self.transaction.depth() == 0;
        let res = self.with_statement_boundary(reserve, |session| {
            session.exec_stmt(&drop_stmt, &mut Vec::new())?;
            if is_ro {
                return Err(SqlError::new(
                    3906,
                    16,
                    1,
                    format!("Failed to update database \"{db_now}\" because the database is read-only."),
                ));
            }
            if is_default && existing.is_some() {
                session
                    .conn
                    .execute(
                        "UPDATE __sys_columns
                         SET default_expr = NULL, default_definition = NULL, default_constraint_name = NULL
                         WHERE object_id = ?1 AND column_id = ?2
                           AND COALESCE(default_constraint_name, '') LIKE '__pql_df_bind_%'",
                        params![meta.object_id, col.column_id],
                    )
                    .map_err(|e| session.map_sqlite_err(e))?;
            }
            if session.has_column_bindings_table()? {
                session
                    .conn
                    .execute(
                        "DELETE FROM __sys_column_bindings WHERE table_object_id = ?1 AND column_id = ?2 AND kind = ?3",
                        params![meta.object_id, col.column_id, expected_type],
                    )
                    .map_err(|e| session.map_sqlite_err(e))?;
            }
            Ok(())
        });
        self.invalidate_db_schema();
        res?;
        if !self.in_execute_batch && self.replay_enabled() {
            let proc_name = if is_default { "sys.sp_unbindefault" } else { "sys.sp_unbindrule" };
            let replay_sql = format!("EXEC {proc_name} N'{}';", obj_raw.replace('\'', "''"));
            self.journal_request(&self.current_db(), &replay_sql, true)?;
        }
        outputs.push(ExecOutput::Done);
        Ok(())
    }

    /// The columns of a text with one query, without rows. This also finds the
    /// errors of its names.
    fn describe_prepared(&mut self, pdef: &str, sql: &str, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let batch = parse_batch(sql)?;
        let mut statements = &batch.statements;
        while let (1, Some(Stmt::BeginEnd(inner))) = (statements.len(), statements.first()) {
            statements = inner;
        }
        let (1, Some(Stmt::Select(_))) = (statements.len(), statements.first()) else { return Ok(()) };
        let text = |name: &str, value: &str| RpcParam::simple(Some(name.into()), SqlValue::String(value.into()), SqlType::NVarChar(None), false);
        let mut params = vec![text("@statement", sql), text("@params", pdef)];
        if !pdef.trim().is_empty() {
            for declared in self.parse_pdef_shared(pdef.trim())?.iter() {
                if self.table_type_name(&declared.sql_type)?.is_some() {
                    return Ok(());
                }
                params.push(RpcParam::simple(Some(declared.orig_name.to_string()), SqlValue::Null, declared.sql_type.clone(), false));
            }
        }
        let before = std::mem::replace(&mut self.fmtonly, true);
        let result = self.run_sp_executesql_rpc(&params, outputs);
        self.fmtonly = before;
        result
    }

    pub(super) fn run_sp_prepare(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        // sp_prepare(@handle OUTPUT, @params, @stmt [, @options])
        check_prepared_types(params)?;
        if params.get(3).is_some_and(|options| !options.sql_type.is_integer() || !matches!(options.value.as_i64(), Ok(Some(1)))) {
            return Err(SqlError::new(214, 16, 3, "Procedure expects parameter '@options' of type 'int'."));
        }
        let pdef = params
            .get(1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let stmt_sql = params
            .get(2)
            .ok_or_else(|| SqlError::invalid_syntax("sp_prepare requires @stmt."))?
            .value
            .to_display_string();
        let handle = match self.describe_prepared(&pdef, &stmt_sql, outputs) {
            Ok(()) => {
                let handle = reserve_handle(&mut self.cold_mut().next_prep_handle)?;
                let prep = self.prepare_sql(pdef, stmt_sql);
                self.cold_mut().prepared.insert(handle, prep);
                SqlValue::Int(handle)
            }
            Err(error) => {
                let error = error.followed_by(SqlError::new(8180, 16, 1, "Statement(s) could not be prepared."));
                if self.cold().try_depth > 0 || error.is_attention() {
                    return Err(error);
                }
                self.record_statement_error(&error);
                outputs.push(ExecOutput::Error(error));
                SqlValue::Null
            }
        };
        let out_name = params
            .first()
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| "@handle".into());
        outputs.push(ExecOutput::ReturnValue {
            name: out_name,
            sql_type: SqlType::Int,
            value: handle,
        });
        Ok(())
    }

    pub(super) fn run_sp_execute(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let handle = prepared_handle(params)?;
        let (pdef, stmt_sql) = self.prepared_sql(handle)?;
        let mut synth = vec![
            RpcParam::simple(
                Some("@statement".into()),
                SqlValue::String(stmt_sql.to_owned()),
                SqlType::NVarChar(None),
                false,
            ),
            RpcParam::simple(
                Some("@params".into()),
                if pdef.is_empty() {
                    SqlValue::Null
                } else {
                    SqlValue::String(pdef.to_owned())
                },
                SqlType::NVarChar(None),
                false,
            ),
        ];
        synth.extend(params.iter().skip(1).cloned());
        self.run_sp_executesql_rpc(&synth, outputs)
    }

    pub(super) fn run_sp_prepexec(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        check_prepared_types(params)?;
        let pdef = params
            .get(1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let stmt_sql = params
            .get(2)
            .ok_or_else(|| SqlError::invalid_syntax("sp_prepexec requires @stmt."))?
            .value
            .to_display_string();
        let handle = reserve_handle(&mut self.cold_mut().next_prep_handle)?;
        let statement = self.prepare_sql(pdef, stmt_sql);
        let mut synth = vec![
            RpcParam::simple(
                Some("@statement".into()),
                SqlValue::String(statement.sql.clone()),
                SqlType::NVarChar(None),
                false,
            ),
            RpcParam::simple(
                Some("@params".into()),
                if statement.parameters.is_empty() {
                    SqlValue::Null
                } else {
                    SqlValue::String(statement.parameters.clone())
                },
                SqlType::NVarChar(None),
                false,
            ),
        ];
        synth.extend(params.iter().skip(3).cloned());
        let start = outputs.len();
        self.run_sp_executesql_rpc(&synth, outputs)?;
        self.cold_mut().prepared.insert(handle, statement);
        let out_name = params
            .first()
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| "@handle".into());
        // The handle is the first parameter, so it is also the first value.
        let first = outputs[start..].iter().position(|o| matches!(o, ExecOutput::ReturnValue { .. }))
            .map_or(outputs.len(), |at| start + at);
        outputs.insert(first, ExecOutput::ReturnValue {
            name: out_name,
            sql_type: SqlType::Int,
            value: SqlValue::Int(handle),
        });
        Ok(())
    }

    pub(super) fn run_sp_unprepare(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let handle = prepared_handle(params)?;
        self.cold_mut().prepared.remove(&handle).ok_or_else(|| missing_handle(handle, 8))?;
        Ok(())
    }


}

fn ends_batch(mut error: SqlError) -> SqlError {
    error.aborts_batch = true;
    error
}

impl Session {
    /// The text of `EXEC(...)`: strings and variables of any type, joined. A
    /// NULL adds nothing.
    fn dynamic_text(&mut self, expr: &Expr) -> Result<SqlValue, SqlError> {
        let mut terms = Vec::new();
        let mut rest = expr;
        while let Expr::BinaryOp { op: pockettsql_parser::BinaryOp::Add, left, right } = rest {
            terms.push(&**right);
            rest = left;
        }
        terms.push(rest);
        let mut text = String::new();
        for term in terms.into_iter().rev() {
            // A literal keeps every character, also without the N.
            if let Expr::String { value, .. } = term {
                text.push_str(value);
                continue;
            }
            let mut value = self.eval_expr_typed(term, None)?;
            if !matches!(value, SqlValue::Null | SqlValue::String(_)) {
                let cast = Expr::Cast { expr: Box::new(term.clone()), sql_type: SqlType::VarChar(None), is_try: false };
                value = self.eval_expr_typed(&cast, None)?;
            }
            if !value.is_null() {
                text.push_str(&value.to_display_string());
            }
        }
        Ok(SqlValue::String(text))
    }
}

/// The handle is an integer, and the texts of sp_prepare and sp_prepexec are Unicode.
fn check_prepared_types(params: &[RpcParam]) -> Result<(), SqlError> {
    let unicode = |p: &RpcParam| matches!(p.sql_type, SqlType::NVarChar(_) | SqlType::NChar(_) | SqlType::NText);
    let expects = |state, what: &str| Err(SqlError::new(214, 16, state, format!("Procedure expects parameter {what}.")));
    if params.first().is_some_and(|p| p.sql_type.is_string()) {
        return expects(2, "'@handle' of type 'int'");
    }
    if params.get(1).is_some_and(|p| !p.value.is_null() && !unicode(p)) {
        return expects(3, "'params' of type 'ntext/nchar/nvarchar'");
    }
    if params.get(2).is_some_and(|p| p.value.is_null() || !unicode(p)) {
        return expects(2, "'@statement' of type 'ntext/nchar/nvarchar'");
    }
    Ok(())
}

/// `EXEC(...)` accepts any text, but sp_executesql only Unicode.
fn check_statement_types(params: &[RpcParam]) -> Result<(), SqlError> {
    for (param, name, state) in [(params.first(), "@statement", 2), (params.get(1), "@params", 3)] {
        let Some(param) = param else { continue };
        if (state == 2 || !param.value.is_null()) && !matches!(param.sql_type, SqlType::NVarChar(_) | SqlType::NChar(_) | SqlType::NText) {
            let mut error = SqlError::new(214, 16, state, format!(
                "Procedure expects parameter '{name}' of type 'ntext/nchar/nvarchar'."));
            error.locate(1, Some(&"sp_executesql".into()));
            return Err(error);
        }
    }
    Ok(())
}

/// What a request shows as its text: the statement of `sp_executesql` after its
/// declarations, and the name of any other procedure.
fn requested_text(call: &RpcCall) -> String {
    let dynamic = call.proc_id == Some(10) || call.proc_name.eq_ignore_ascii_case("sp_executesql");
    match call.params.as_slice() {
        [statement, rest @ ..] if dynamic => {
            let declared = rest.first().map(|p| format!("({})", p.value.to_display_string())).unwrap_or_default();
            declared + &statement.value.to_display_string()
        }
        _ => call.proc_name.clone(),
    }
}

/// The system procedures that read or change the database they are called in.
fn reads_database(name: &str) -> bool {
    matches!(name, "sp_executesql" | "sp_columns" | "sp_columns_100" | "sp_tables" | "sp_pkeys" | "sp_fkeys" | "sp_statistics"
        | "sp_statistics_100" | "sp_special_columns" | "sp_stored_procedures" | "sp_sproc_columns" | "sp_spaceused" | "sp_rename"
        | "sp_addextendedproperty" | "sp_updateextendedproperty" | "sp_dropextendedproperty" | "sp_refreshview" | "sp_refreshsqlmodule"
        | "sp_bindefault" | "sp_unbindefault" | "sp_bindrule" | "sp_unbindrule"
        | "sp_helpuser" | "sp_helprole" | "sp_helprolemember" | "sp_addrolemember" | "sp_droprolemember" | "sp_depends")
        || crate::sys_procs::scripts::definition(&name.to_ascii_uppercase(), 1).is_some()
}

fn unknown_type(name: &str) -> SqlError {
    SqlError::new(15036, 16, 1, format!("The data type '{name}' does not exist or you do not have permission."))
}

fn require_non_null_str_param(
    params: &[RpcParam],
    name: &str,
    pos: usize,
    proc_name: &str,
) -> Result<String, SqlError> {
    let param = find_param(params, name, pos).ok_or_else(|| {
        SqlError::new(
            201,
            16,
            4,
            format!("Procedure or function '{proc_name}' expects parameter '@{name}', which was not supplied."),
        )
    })?;
    if matches!(param.value, SqlValue::Null) {
        return Err(SqlError::new(15004, 16, 1, "Name cannot be NULL."));
    }
    Ok(param.value.to_display_string())
}

/// Extracts the expression text following the top-level `AS` keyword in a
/// `CREATE DEFAULT` or `CREATE RULE` definition using the T-SQL lexer.
fn extract_as_expr(def: &str) -> Option<&str> {
    let tokens = pockettsql_parser::tokenize(def).ok()?;
    for tok in tokens.iter().skip(2) {
        if let pockettsql_parser::TokenKind::Ident(ref kw) = tok.kind
            && kw.eq_ignore_ascii_case("AS")
        {
            return Some(def[tok.span.end..].trim());
        }
    }
    None
}

/// Replaces `@var` placeholders outside comments, string literals, bracket/quoted
/// identifiers, and `@@sysvar` system functions in a `CREATE RULE` predicate
/// with `[col_name]` (escaping `]` -> `]]`) so it can be enforced as a `CHECK`.
fn substitute_rule_var(expr_sql: &str, col_name: &str) -> Result<String, SqlError> {
    let tokens = pockettsql_parser::tokenize(expr_sql)?;
    let escaped_col = format!("[{}]", col_name.replace(']', "]]"));
    let mut out = String::with_capacity(expr_sql.len() + 16);
    let mut cursor = 0usize;
    for tok in &tokens {
        if matches!(tok.kind, pockettsql_parser::TokenKind::Var(_)) {
            out.push_str(&expr_sql[cursor..tok.span.start]);
            out.push_str(&escaped_col);
            cursor = tok.span.end;
        }
    }
    out.push_str(&expr_sql[cursor..]);
    Ok(out)
}

/// The type of a constant in the arguments of EXEC.
fn argument_type(value: &Expr) -> Option<SqlType> {
    match value {
        Expr::String { value, is_unicode: false } => Some(SqlType::VarChar(
            u16::try_from(value.chars().count().max(1)).ok().filter(|n| *n <= 8000))),
        Expr::Money(_) => Some(SqlType::Money),
        Expr::Float(text) => SqlValue::numeric_literal(text).ok().map(|(ty, _)| ty),
        Expr::Unary { expr, .. } => argument_type(expr),
        _ => None,
    }
}
