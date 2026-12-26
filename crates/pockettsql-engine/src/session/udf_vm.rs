use pockettsql_types::collation::Name;
use super::execution_context::inside_function;
use super::fast_path::builtin_static_sys_var;
use super::format_mstvf::*;
use super::function_tables::{FunctionTable, FunctionTables, ROW_INDEX};
use super::helpers::*;
use super::*;

impl Session {
    pub(super) fn attach_scalar_udf_hook(&self) {
        if let Some(slot) = self.conn.runtime_slot() {
            register_scalar_udf_hook(&self.conn, slot, self.shared.parse_cache.clone());
        }
    }
}

thread_local! {
    static SCALAR_UDF_DEPTH: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

pub(super) struct UdfDepthGuard;

impl UdfDepthGuard {
    pub(super) fn enter() -> Result<Self, String> {
        let cur = SCALAR_UDF_DEPTH.with(|d| d.get());
        if cur >= 32 {
            return Err(
                "TSQL_ERR_217_16_1:Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32)."
                    .into(),
            );
        }
        SCALAR_UDF_DEPTH.with(|d| d.set(cur + 1));
        Ok(Self)
    }
}

impl Drop for UdfDepthGuard {
    fn drop(&mut self) {
        SCALAR_UDF_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Results of the functions that the running SELECT has called. All its rows
/// read the same data, so equal arguments give the same result, unless the
/// function reads the time or a random number.
#[derive(Default)]
struct CallResults {
    spid: u64,
    read_id: u64,
    bytes: usize,
    results: HashMap<Vec<u8>, rusqlite::types::Value>,
}

impl CallResults {
    const MAX_BYTES: usize = 8 << 20;

    fn key(ctx: &rusqlite::functions::Context<'_>, user: &str) -> Vec<u8> {
        use rusqlite::types::ValueRef;
        let mut key = Vec::with_capacity(64);
        // @@NESTLEVEL and active user differ between depths/contexts.
        key.push(SCALAR_UDF_DEPTH.with(std::cell::Cell::get));
        key.extend(user.len().to_le_bytes());
        key.extend(user.as_bytes());
        for i in 0..ctx.len() {
            let (tag, bytes): (u8, &[u8]) = match ctx.get_raw(i) {
                ValueRef::Null => (0, &[]),
                ValueRef::Integer(n) => { key.push(1); key.extend(n.to_le_bytes()); continue }
                ValueRef::Real(n) => { key.push(2); key.extend(n.to_bits().to_le_bytes()); continue }
                ValueRef::Text(text) => (3, text),
                ValueRef::Blob(blob) => (4, blob),
            };
            key.push(tag);
            key.extend(bytes.len().to_le_bytes());
            key.extend(bytes);
        }
        key
    }

    fn call(
        results: &parking_lot::Mutex<Self>, spid: u64, clock: &pockettsql_catalog::functions::SessionClock, user: &str, ctx: &rusqlite::functions::Context<'_>,
        run: impl FnOnce() -> rusqlite::Result<rusqlite::types::Value>,
    ) -> rusqlite::Result<rusqlite::types::Value> {
        use rusqlite::types::Value;
        let Some(read_id) = clock.read_id() else { return run() };
        let key = Self::key(ctx, user);
        {
            let mut results = results.lock();
            if results.spid != spid || results.read_id != read_id {
                *results = Self { spid, read_id, ..Self::default() };
            } else if let Some(value) = results.results.get(&key) {
                return Ok(value.clone());
            }
        }
        let changing = pockettsql_catalog::functions::changing_values();
        // The function can call others, so the lock is free while it runs.
        let value = run()?;
        if pockettsql_catalog::functions::changing_values() == changing {
            let size = 64 + key.len() + match &value {
                Value::Text(text) => text.len(),
                Value::Blob(blob) => blob.len(),
                _ => 0,
            };
            let mut results = results.lock();
            if results.spid == spid && results.read_id == read_id && results.bytes + size <= Self::MAX_BYTES {
                results.bytes += size;
                results.results.insert(key, value.clone());
            }
        }
        Ok(value)
    }
}

pub(super) fn register_scalar_udf_hook(
    conn: &Connection,
    runtime_slot: pockettsql_catalog::RuntimeSlot,
    parse_cache: ParseCache,
) {
    let slot_scalar = runtime_slot.clone();
    let pc_scalar = parse_cache.clone();
    let results = parking_lot::Mutex::new(CallResults::default());
    let table_results = parking_lot::Mutex::new(CallResults::default());
    let _ = pockettsql_catalog::functions::reg_volatile(
        conn,
        "tsql_eval_scalar_udf",
        -1,
        move |ctx| {
            if ctx.len() < 2 {
                return Err(rusqlite::Error::UserFunctionError(
                    "tsql_eval_scalar_udf requires schema and function name".into(),
                ));
            }
            let rt_scalar = slot_scalar.get();
            let (session_id, cur_user, clock) = {
                let r = rt_scalar.read();
                (r.spid, r.current_user_name.clone(), Arc::clone(&r.clock))
            };
            CallResults::call(&results, session_id, &clock, &cur_user, ctx, || {
                let _depth_guard = UdfDepthGuard::enter()
                    .map_err(|msg| rusqlite::Error::UserFunctionError(msg.into()))?;
                let _clock = clock.enter(false);
                let depth = SCALAR_UDF_DEPTH.with(|d| d.get()) as i32;
                let schema: String = ctx.get(0)?;
                let fn_name: String = ctx.get(1)?;
                let mut raw_args = Vec::with_capacity(ctx.len() - 2);
                for i in 2..ctx.len() {
                    raw_args.push(ctx.get::<rusqlite::types::Value>(i)?);
                }
                // SAFETY: `ConnectionRef` is non-owning and stays strictly on the current
                // thread for the duration of this synchronous SQLite scalar UDF callback.
                let conn_ref = unsafe { ctx.get_connection()? };
                eval_scalar_udf_on_conn(
                    &conn_ref,
                    session_id,
                    &rt_scalar,
                    &pc_scalar,
                    &schema,
                    &fn_name,
                    &raw_args,
                    depth,
                )
                .map_err(|e| {
                    rusqlite::Error::UserFunctionError(
                        e.inside_function().storage_function_text().into(),
                    )
                })
            })
        },
    );
    let _ = conn.create_scalar_function(
        "tsql_eval_mstvf_json",
        -1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
        move |ctx| {
            if ctx.len() < 2 {
                return Err(rusqlite::Error::UserFunctionError(
                    "tsql_eval_mstvf_json requires schema and function name".into(),
                ));
            }
            let runtime = runtime_slot.get();
            let (session_id, cur_user, table_clock) = {
                let r = runtime.read();
                (r.spid, r.current_user_name.clone(), Arc::clone(&r.clock))
            };
            CallResults::call(&table_results, session_id, &table_clock, &cur_user, ctx, || {
                let _depth_guard = UdfDepthGuard::enter()
                    .map_err(|msg| rusqlite::Error::UserFunctionError(msg.into()))?;
                let _clock = table_clock.enter(false);
                let depth = SCALAR_UDF_DEPTH.with(|d| d.get()) as i32;
                let schema: String = ctx.get(0)?;
                let fn_name: String = ctx.get(1)?;
                let mut raw_args = Vec::with_capacity(ctx.len() - 2);
                for i in 2..ctx.len() {
                    raw_args.push(ctx.get::<rusqlite::types::Value>(i)?);
                }
                // SAFETY: `ConnectionRef` is non-owning and stays strictly on the current
                // thread for the duration of this synchronous SQLite scalar UDF callback.
                let conn_ref = unsafe { ctx.get_connection()? };
                eval_mstvf_json_on_conn(
                    &conn_ref,
                    session_id,
                    &runtime,
                    &parse_cache,
                    &schema,
                    &fn_name,
                    &raw_args,
                    depth,
                )
                .map(rusqlite::types::Value::Text)
                .map_err(|e| {
                    rusqlite::Error::UserFunctionError(
                        e.inside_function().storage_function_text().into(),
                    )
                })
            })
        },
    );
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bind_and_run_udf<'c>(
    conn: &'c Connection,
    session_id: u64,
    runtime: &'c Arc<RwLock<SessionRuntimeInfo>>,
    params: &[ProcParam],
    raw_args: &[rusqlite::types::Value],
    return_type: SqlType,
    nestlevel: i32,
    init_table_vars: FunctionTables,
    body: &pockettsql_parser::StmtList,
    schema: Option<&str>,
) -> Result<(FlowSignal, ScalarUdfVm<'c>), SqlError> {
    if super::inline_budget::must_stop(conn) {
        return Err(SqlError::cancelled());
    }
    let mut vars: HashMap<String, (SqlType, SqlValue)> = HashMap::new();
    for (i, p) in params.iter().enumerate() {
        let (eff_ty, _) = resolve_sql_type_alias(conn, &p.sql_type)?;
        let coerced = match raw_args.get(i) {
            // An integer takes the last bytes of a binary value.
            Some(rusqlite::types::Value::Blob(bytes)) if eff_ty.is_integer() => {
                let last = bytes[bytes.len().saturating_sub(8)..].iter().fold(0u64, |n, b| n << 8 | u64::from(*b));
                match eff_ty {
                    SqlType::Bit => SqlValue::Bit(last != 0),
                    SqlType::TinyInt => SqlValue::TinyInt(last as u8),
                    SqlType::SmallInt => SqlValue::SmallInt(last as i16),
                    SqlType::Int => SqlValue::Int(last as i32),
                    _ => SqlValue::BigInt(last as i64),
                }
            }
            Some(v) => {
                let sql_val =
                    sqlite_value_to_sql_value(rusqlite::types::ValueRef::from(v), &eff_ty)?;
                coerce_value(sql_val, &eff_ty)?
            }
            None => SqlValue::Null,
        };
        vars.insert(p.name.name_key(), (eff_ty, coerced));
    }
    let current_user = runtime.read().current_user_name.clone();
    let user_schema: Option<(Arc<str>, bool)> = if current_user.eq_ignore_ascii_case("dbo") {
        None
    } else {
        conn.query_row(
            "SELECT p.default_schema_name, EXISTS(SELECT 1 FROM main.__sys_schemas s WHERE s.name = p.default_schema_name)
             FROM main.__sys_principals p WHERE p.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                AND p.default_schema_name <> 'dbo' COLLATE SQL_Latin1_General_CP1_CI_AS",
            [&current_user],
            |row| Ok((row.get::<_, String>(0)?.into(), row.get(1)?)),
        )
        .optional()
        .ok()
        .flatten()
    };
    let mut vm = ScalarUdfVm {
        conn,
        session_id,
        runtime,
        current_user,
        user_schema,
        vars,
        table_vars: init_table_vars,
        cursors: HashMap::new(),
        fetch_status: -1,
        rowcount: 0,
        last_error: 0,
        last_catch_error: None,
        return_type,
        nestlevel,
        entering: None,
        schema: schema.map(Into::into),
    };
    vm.hoist_declares(body);
    let sig = vm.exec_stmt_list(body)?;
    Ok((sig, vm))
}

pub(super) fn load_parsed_udf(
    conn: &Connection,
    parse_cache: &ParseCache,
    schema: &str,
    fn_name: &str,
    expected_kind: &str,
) -> Result<(i64, String, ParsedBatchEntry), SqlError> {
    let m_opt = find_module(conn, schema, fn_name, Some(expected_kind))?.or_else(|| {
        if !schema.eq_ignore_ascii_case("dbo") {
            find_module(conn, "dbo", fn_name, Some(expected_kind))
                .ok()
                .flatten()
        } else {
            None
        }
    });
    let Some(m) = m_opt else {
        return Err(SqlError::invalid_object(&format!("{schema}.{fn_name}")));
    };
    if let Some(cached) = parse_cache.get(&m.definition) {
        return Ok((m.object_id, m.schema_name, cached));
    }
    let entry = build_parsed_batch_entry(parse_batches(&m.definition)?);
    if m.definition.len() <= 8192 {
        parse_cache.insert(&m.definition, entry.clone());
    }
    Ok((m.object_id, m.schema_name, entry))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn eval_scalar_udf_on_conn(
    conn: &Connection,
    session_id: u64,
    runtime: &Arc<RwLock<SessionRuntimeInfo>>,
    parse_cache: &ParseCache,
    schema: &str,
    fn_name: &str,
    raw_args: &[rusqlite::types::Value],
    nestlevel: i32,
) -> Result<rusqlite::types::Value, SqlError> {
    let (oid, mod_schema, parsed) = load_parsed_udf(conn, parse_cache, schema, fn_name, "FN").map_err(|_| {
        SqlError::new(
            4121,
            16,
            1,
            format!("Cannot find either column \"{schema}\" or the user-defined function or aggregate \"{schema}.{fn_name}\", or the name is ambiguous."),
        )
    })?;
    let Some(Stmt::CreateFunction(cf)) = parsed.batches.first().and_then(|b| b.statements.first())
    else {
        return Err(SqlError::internal(format!(
            "Invalid definition for scalar UDF '{schema}.{fn_name}'"
        )));
    };
    let FunctionKind::Scalar { return_type, body } = &cf.kind else {
        return Err(SqlError::internal(format!(
            "Function '{schema}.{fn_name}' is not a scalar function"
        )));
    };

    let (eff_ret_ty, _) = resolve_sql_type_alias(conn, return_type)?;
    let run_res = inside_function(conn, runtime, oid, cf.execute_as.as_ref(), || bind_and_run_udf(
        conn,
        session_id,
        runtime,
        &cf.params,
        raw_args,
        eff_ret_ty.clone(),
        nestlevel,
        HashMap::new(),
        body,
        Some(&mod_schema),
    ));
    let (sig, _) = run_res?;
    match sig {
        FlowSignal::Return(Some(v)) => {
            let coerced = coerce_value(v, &eff_ret_ty)?;
            Ok(sql_value_to_sqlite_param(&coerced))
        }
        _ => Ok(rusqlite::types::Value::Null),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn eval_mstvf_json_on_conn(
    conn: &Connection,
    session_id: u64,
    runtime: &Arc<RwLock<SessionRuntimeInfo>>,
    parse_cache: &ParseCache,
    schema: &str,
    fn_name: &str,
    raw_args: &[rusqlite::types::Value],
    nestlevel: i32,
) -> Result<String, SqlError> {
    let (oid, mod_schema, parsed) = load_parsed_udf(conn, parse_cache, schema, fn_name, "TF")?;
    let Some(Stmt::CreateFunction(cf)) = parsed.batches.first().and_then(|b| b.statements.first())
    else {
        return Err(SqlError::internal(format!(
            "Invalid definition for MSTVF '{schema}.{fn_name}'"
        )));
    };
    let FunctionKind::MultiStatementTable { return_var, columns, constraints, body } = &cf.kind else {
        return Err(SqlError::internal(format!(
            "Function '{schema}.{fn_name}' is not a multi-statement table-valued function"
        )));
    };

    let ret_key = normalize_tv_name(return_var);
    let database = runtime.read().db_name.clone();
    let result = FunctionTable::new(
        &ret_key, columns, constraints, Some((&database, &mod_schema, cf.name.table_name())), conn)?;
    let init_tvs = FunctionTables::from([(ret_key.clone(), result)]);

    let run_res = inside_function(conn, runtime, oid, cf.execute_as.as_ref(), || bind_and_run_udf(
        conn,
        session_id,
        runtime,
        &cf.params,
        raw_args,
        SqlType::Int,
        nestlevel,
        init_tvs,
        body,
        Some(&mod_schema),
    ));
    let (_, mut vm) = run_res?;

    let rows = vm.table_vars.remove(&ret_key).map(|t| t.rows).unwrap_or_default();
    let json_rows = rows.into_iter().map(|row| {
        row.into_iter().map(sql_value_to_mstvf_json_cell)
            .collect::<Result<Vec<_>, _>>().map(serde_json::Value::Array)
    }).collect::<Result<Vec<_>, _>>()?;
    Ok(serde_json::Value::Array(json_rows).to_string())
}

pub(super) fn normalize_tv_name(raw: &str) -> String {
    let t = raw.trim().trim_start_matches('@').name_key();
    format!("@{t}")
}

pub(super) fn resolve_tv_target_key(target: &ObjectName, from: &[TableRef]) -> String {
    if target.table_name().starts_with('@') {
        return normalize_tv_name(target.table_name());
    }
    let want = target.table_name();
    for tr in from {
        for f in tr.relations() {
            if let TableFactor::Table { name, alias, .. } = f
                && alias
                    .as_deref()
                    .is_some_and(|a| a.same_name(want))
            {
                return normalize_tv_name(name.table_name());
            }
        }
    }
    normalize_tv_name(want)
}

fn sql_value_to_mstvf_json_cell(val: SqlValue) -> Result<serde_json::Value, SqlError> {
    use pockettsql_catalog::functions::apply::{pack, PackedCell};
    let stored = sql_value_to_sqlite_param(&val);
    Ok(match pack((&stored).into()).map_err(|_| SqlError::internal("Invalid table function text."))? {
        PackedCell::Null => serde_json::Value::Null,
        PackedCell::Integer(i) => serde_json::Value::Number(i.into()),
        PackedCell::Tagged(s) => serde_json::Value::String(s),
    })
}

pub(super) type UdfCursorState = Option<(Vec<Vec<SqlValue>>, isize)>;

pub(super) struct ScalarUdfVm<'c> {
    pub(super) conn: &'c Connection,
    session_id: u64,
    pub(super) runtime: &'c Arc<RwLock<SessionRuntimeInfo>>,
    current_user: String,
    user_schema: Option<(Arc<str>, bool)>,
    vars: HashMap<String, (SqlType, SqlValue)>,
    pub(super) table_vars: FunctionTables,
    cursors: HashMap<String, (SelectStmt, UdfCursorState)>,
    fetch_status: i32,
    rowcount: i32,
    last_error: i32,
    last_catch_error: Option<SqlError>,
    return_type: SqlType,
    nestlevel: i32,
    /// The label that GOTO looks for inside the next statement.
    entering: Option<String>,
    /// The schema of the function.
    schema: Option<Box<str>>,
}

impl SessionVarsView for ScalarUdfVm<'_> {
    fn get_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
        self.vars.get(&name.name_key()).cloned()
    }

    fn get_sys_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
        match name.to_ascii_uppercase().as_str() {
            "ROWCOUNT" => Some((SqlType::Int, SqlValue::Int(self.rowcount))),
            "ERROR" => Some((SqlType::Int, SqlValue::Int(self.last_error))),
            "NESTLEVEL" => Some((SqlType::Int, SqlValue::Int(self.nestlevel))),
            "SPID" => Some((SqlType::Int, SqlValue::Int(self.session_id as i32))),
            "PROCID" => Some((SqlType::Int, SqlValue::Int(self.runtime.read().proc_id as i32))),
            "MAX_PRECISION" => Some((SqlType::TinyInt, SqlValue::TinyInt(38))),
            "SERVICENAME" => Some((
                SqlType::NVarChar(Some(128)),
                SqlValue::String("MSSQLSERVER".into()),
            )),
            "TRANCOUNT" => Some((SqlType::Int, SqlValue::Int(self.runtime.read().trancount))),
            "FETCH_STATUS" => Some((SqlType::Int, SqlValue::Int(self.fetch_status))),
            "OPTIONS" => Some((SqlType::Int, SqlValue::Int(self.runtime.read().options_bitmask))),
            "DATEFIRST" => Some((
                SqlType::TinyInt,
                SqlValue::TinyInt(self.runtime.read().datefirst as u8),
            )),
            "LANGUAGE" => Some((
                SqlType::NVarChar(Some(128)),
                SqlValue::String(self.runtime.read().language.clone()),
            )),
            "LOCK_TIMEOUT" => Some((
                SqlType::Int,
                SqlValue::Int(self.runtime.read().lock_timeout_ms as i32),
            )),
            "TEXTSIZE" => Some((
                SqlType::Int,
                SqlValue::Int(self.runtime.read().textsize as i32),
            )),
            "MICROSOFTVERSION" => Some((SqlType::Int, SqlValue::Int(0x1000_03E8_u32 as i32))),
            "VERSION" => Some((
                SqlType::NVarChar(Some(300)),
                SqlValue::String(
                    "Microsoft SQL Server 2022 (RTM) - 16.0.1000.6 (X64)\n\tCopyright (C) 2022 Microsoft Corporation\n\tpockettsql SQL Server Compatible Engine".into(),
                ),
            )),
            "SERVERNAME" => Some((
                SqlType::NVarChar(Some(128)),
                SqlValue::String("pockettsql".into()),
            )),
            "DBTS" => Some((SqlType::VarBinary(Some(8)), SqlValue::Binary(vec![0, 0, 0, 0, 0, 0, 0, 1]))),
            "CURSOR_ROWS" => Some((SqlType::Int, SqlValue::Int(0))),
            "IDENTITY" => Some((SqlType::BigInt, SqlValue::Null)),
            other => builtin_static_sys_var(other),
        }
    }

    fn last_identity(&self) -> Option<i64> {
        None
    }

    fn last_catch_error(&self) -> Option<&SqlError> {
        self.last_catch_error.as_ref()
    }

    fn trigger_nestlevel(&self, obj_id: Option<i64>, kind: Option<&str>) -> i32 {
        let type_filter = kind.and_then(|k| {
            let up = k.trim().to_ascii_uppercase();
            if up == "INSTEAD OF" {
                Some(true)
            } else if up == "AFTER" {
                Some(false)
            } else {
                None
            }
        });
        self.runtime
            .read()
            .trigger_stack
            .iter()
            .filter(|(oid, is_io)| {
                obj_id.is_none_or(|f| *oid == f) && type_filter.is_none_or(|io| *is_io == io)
            })
            .count() as i32
    }

    fn current_user(&self) -> &str {
        &self.current_user
    }

    fn user_schema(&self) -> (&str, bool) {
        self.user_schema.as_ref().map_or(("dbo", true), |(schema, exists)| (schema, *exists))
    }

    fn compat_level(&self) -> i32 {
        self.runtime.read().compat_level
    }

    fn server_level(&self) -> i32 {
        self.runtime.read().server_version.default_compat_level()
    }

    fn arithabort(&self) -> bool {
        self.runtime.read().arithabort
    }

    fn arithignore(&self) -> bool {
        self.runtime.read().arithignore
    }

    fn ansi_warnings(&self) -> bool {
        self.runtime.read().ansi_warnings
    }

    fn datefirst(&self) -> i32 {
        self.runtime.read().datefirst
    }

    fn current_database(&self) -> String {
        self.runtime.read().db_name.clone()
    }
}

pub(super) fn map_sqlite_err_simple(err: rusqlite::Error) -> SqlError {
    let msg = err.to_string();
    if let Some(error) = SqlError::from_storage_function(&msg) {
        return error;
    }
    SqlError::internal(msg)
}

impl ScalarUdfVm<'_> {
    /// A loop runs a declaration again. The table keeps its rows.
    fn declare_table(&mut self, name: &str, columns: &[ColumnDef], constraints: &[TableConstraint]) -> Result<(), SqlError> {
        let key = normalize_tv_name(name);
        if !self.table_vars.contains_key(&key) {
            let table = FunctionTable::new(&key, columns, constraints, None, self.conn)?;
            self.table_vars.insert(key, table);
        }
        Ok(())
    }

    pub(super) fn hoist_declares(&mut self, stmts: &[Stmt]) {
        for s in stmts {
            match s {
                Stmt::Declare(decls) => {
                    for d in decls {
                        if let Some(tt_obj) = &d.table_type {
                            if let Some((cols, keys)) = resolve_table_type_cols(self.conn, tt_obj).ok().flatten() {
                                let _ = self.declare_table(&d.name, &cols, &keys);
                            } else if let Some(base_ty) = resolve_alias_obj_on_conn(self.conn, tt_obj).ok().flatten() {
                                self.vars
                                    .entry(d.name.name_key())
                                    .or_insert_with(|| (base_ty, SqlValue::Null));
                            }
                        } else {
                            let base_ty = resolve_sql_type_alias(self.conn, &d.sql_type)
                                .map(|(t, _)| t)
                                .unwrap_or_else(|_| d.sql_type.clone());
                            self.vars
                                .entry(d.name.name_key())
                                .or_insert_with(|| (base_ty, SqlValue::Null));
                        }
                    }
                }
                Stmt::BeginEnd(inner) => self.hoist_declares(inner),
                Stmt::If {
                    then_branch,
                    else_branch,
                    ..
                } => {
                    self.hoist_declares(then_branch);
                    if let Some(eb) = else_branch {
                        self.hoist_declares(eb);
                    }
                }
                Stmt::While { body, .. } => {
                    self.hoist_declares(body);
                }
                Stmt::TryCatch {
                    try_body,
                    catch_body,
                } => {
                    self.hoist_declares(try_body);
                    self.hoist_declares(catch_body);
                }
                _ => {}
            }
        }
    }

    pub(super) fn run_query(&self, sel: &SelectStmt) -> Result<ResultSet, SqlError> {
        let tv_sel = if self.table_vars.is_empty() {
            None
        } else {
            Some(rewrite_select_for_tv(sel, &self.table_vars, None))
        };
        self.run_query_raw(tv_sel.as_ref().unwrap_or(sel))
    }

    pub(super) fn run_query_raw(&self, sel: &SelectStmt) -> Result<ResultSet, SqlError> {
        let rw_sel = pockettsql_planner::rewrite_select(sel);
        let eff_sel = rw_sel.as_ref().unwrap_or(sel);
        let bound = bind_select(eff_sel, self.conn, self)?;
        let mut stmt = self
            .conn
            .prepare(&bound.sql)
            .map_err(map_sqlite_err_simple)?;
        let sqlite_params: Vec<rusqlite::types::Value> = bound
            .params
            .iter()
            .map(sql_value_to_sqlite_param)
            .collect();
        let mut rows_iter = stmt
            .query(rusqlite::params_from_iter(sqlite_params.iter()))
            .map_err(map_sqlite_err_simple)?;
        let mut rows = Vec::new();
        while let Some(row) = rows_iter.next().map_err(map_sqlite_err_simple)? {
            let mut vals = Vec::with_capacity(bound.columns.len());
            for (idx, col) in bound.columns.iter().enumerate() {
                let raw = row.get_ref(idx).map_err(map_sqlite_err_simple)?;
                vals.push(sqlite_value_to_sql_value(raw, &col.sql_type)?);
            }
            rows.push(vals);
        }
        Ok(ResultSet {
            columns: bound.columns,
            rows,
        })
    }

    pub(super) fn eval_expr(&self, expr: &Expr, expected: Option<&SqlType>) -> Result<SqlValue, SqlError> {
        let eff_expr = if self.table_vars.is_empty() {
            expr.clone()
        } else {
            rewrite_expr_for_tv(expr, &self.table_vars)
        };
        let bound = bind_with_target(&eff_expr, expected, |e| {
            let sel = SelectStmt {
                ctes: Vec::new(),
                xml_namespaces: Vec::new(),
                body: SetExpr::Query(QuerySpec {
                    distinct: false,
                    top: None,
                    projection: vec![SelectItem::Expr {
                        expr: e.clone(),
                        alias: None,
                    }],
                    into: None,
                    from: Vec::new(),
                    where_clause: None,
                    group_by: Vec::new(),
                    group_by_sets: None,
                    group_all: false,
                    having: None,
                    window_defs: Vec::new(),
                }),
                order_by: Vec::new(),
                offset: None,
                fetch: None,
                for_json: None,
                for_xml: None,
                max_recursion: None,
                query_hints: Default::default(),
            };
            bind_select(&sel, self.conn, self)
        })?;
        let mut stmt = self
            .conn
            .prepare(&bound.sql)
            .map_err(map_sqlite_err_simple)?;
        let sqlite_params: Vec<rusqlite::types::Value> = bound
            .params
            .iter()
            .map(sql_value_to_sqlite_param)
            .collect();
        let mut rows = stmt
            .query(rusqlite::params_from_iter(sqlite_params.iter()))
            .map_err(map_sqlite_err_simple)?;
        let Some(row) = rows.next().map_err(map_sqlite_err_simple)? else {
            return Ok(SqlValue::Null);
        };
        let raw = row.get_ref(0).map_err(map_sqlite_err_simple)?;
        let inferred = expected.unwrap_or_else(|| {
            bound
                .columns
                .first()
                .map(|c| &c.sql_type)
                .unwrap_or(&SqlType::NVarChar(None))
        });
        let val = sqlite_value_to_sql_value(raw, inferred)?;
        if let Some(exp) = expected {
            coerce_value(val, exp)
        } else {
            Ok(val)
        }
    }

    pub(super) fn eval_condition(&self, cond: &Expr) -> Result<bool, SqlError> {
        let wrapped = Expr::Case {
            operand: None,
            when_clauses: vec![(cond.clone(), Expr::Int("1".into()))],
            else_clause: Some(Box::new(Expr::Int("0".into()))),
        };
        Ok(self
            .eval_expr(&wrapped, Some(&SqlType::Int))?
            .as_i64()?
            .unwrap_or(0)
            != 0)
    }

    pub(super) fn exec_stmt_list(&mut self, stmts: &pockettsql_parser::StmtList) -> Result<FlowSignal, SqlError> {
        let mut pc = match self.entering.take() {
            Some(label) => label_place(stmts, &label).inspect(|_| self.entering = Some(label)).unwrap_or_default(),
            None => 0,
        };
        while pc < stmts.len() {
            if matches!(stmts[pc], Stmt::Label(_)) {
                self.entering = None;
            }
            let changes_rows = matches!(stmts[pc], Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_));
            let signal = self.exec_stmt(&stmts[pc]).map_err(|mut e| {
                if let Some(line) = stmts.line(pc) {
                    e.locate(line, None);
                }
                if changes_rows { e.with_origin(pockettsql_types::error::ErrorOrigin::Dml) } else { e }
            })?;
            match signal {
                FlowSignal::None => {
                    pc += 1;
                }
                FlowSignal::Goto(target) => {
                    if let Some(pos) = label_place(stmts, &target) {
                        if super::inline_budget::must_stop(self.conn) {
                            return Err(SqlError::cancelled());
                        }
                        self.entering = Some(target);
                        pc = pos;
                    } else {
                        return Ok(FlowSignal::Goto(target));
                    }
                }
                sig => return Ok(sig),
            }
        }
        Ok(FlowSignal::None)
    }

    pub(super) fn exec_stmt(&mut self, stmt: &Stmt) -> Result<FlowSignal, SqlError> {
        let own = pockettsql_binder::binder::module_statement(stmt, self.schema.as_deref(), self.conn, self);
        match own.as_ref().unwrap_or(stmt) {
            Stmt::NoOp | Stmt::SetOption(_) | Stmt::Label(_) => Ok(FlowSignal::None),
            Stmt::Goto(lbl) => Ok(FlowSignal::Goto(lbl.clone())),
            Stmt::Break => Ok(FlowSignal::Break),
            Stmt::Continue => Ok(FlowSignal::Continue),
            Stmt::BeginEnd(inner) => self.exec_stmt_list(inner),
            Stmt::TryCatch {
                try_body,
                catch_body,
            } => match self.exec_stmt_list(try_body) {
                Ok(sig) => Ok(sig),
                Err(err) => {
                    self.last_error = err.number;
                    let prev = self.last_catch_error.replace(err);
                    let res = self.exec_stmt_list(catch_body);
                    self.last_catch_error = prev;
                    res
                }
            },
            Stmt::Declare(decls) => {
                for d in decls {
                    if let Some(tt_obj) = &d.table_type {
                        if let Some((cols, keys)) = resolve_table_type_cols(self.conn, tt_obj)? {
                            self.declare_table(&d.name, &cols, &keys)?;
                            continue;
                        }
                        if let Some(base_ty) = resolve_alias_obj_on_conn(self.conn, tt_obj)? {
                            let val = if let Some(expr) = &d.init {
                                self.eval_expr(expr, Some(&base_ty))?
                            } else {
                                SqlValue::Null
                            };
                            self.vars
                                .insert(d.name.name_key(), (base_ty, val));
                            continue;
                        }
                        return Err(SqlError::new(
                            2715,
                            16,
                            3,
                            format!(
                                "Column, parameter, or variable : Cannot find data type {}.",
                                tt_obj.display()
                            ),
                        ));
                    }
                    let (eff_ty, _) = resolve_sql_type_alias(self.conn, &d.sql_type)?;
                    let val = if let Some(expr) = &d.init {
                        self.eval_expr(expr, Some(&eff_ty))?
                    } else {
                        SqlValue::Null
                    };
                    self.vars
                        .insert(d.name.name_key(), (eff_ty, val));
                }
                Ok(FlowSignal::None)
            }
            Stmt::SetVar { name, value } => {
                let key = name.name_key();
                let Some((ty, _)) = self.vars.get(&key).cloned() else {
                    return Err(undeclared_target(name));
                };
                let next = self.eval_expr(value, Some(&ty))?;
                self.vars.insert(key, (ty, next));
                Ok(FlowSignal::None)
            }
            Stmt::SelectAssign(sa) => {
                let assigned_names: Vec<String> = sa
                    .assignments
                    .iter()
                    .map(|(n, _)| n.name_key())
                    .collect();
                let is_self_ref = (!sa.from.is_empty() || sa.assignments.len() > 1)
                    && sa
                        .assignments
                        .iter()
                        .any(|(_, e)| expr_references_any_var(e, &assigned_names));
                if is_self_ref {
                    for (var_name, _) in &sa.assignments {
                        if !self.vars.contains_key(&var_name.name_key()) {
                            return Err(undeclared_target(var_name));
                        }
                    }
                    let mut col_proj: Vec<Expr> = Vec::new();
                    let rewritten_rhs: Vec<Expr> = sa
                        .assignments
                        .iter()
                        .map(|(_, e)| {
                            extract_col_exprs_for_select_assign(e, &assigned_names, &mut col_proj)
                        })
                        .collect();
                    if col_proj.is_empty() {
                        col_proj.push(Expr::Int("1".into()));
                    }
                    let temp_count = col_proj.len();
                    let projection: Vec<SelectItem> = col_proj
                        .into_iter()
                        .map(|e| SelectItem::Expr {
                            expr: e,
                            alias: None,
                        })
                        .collect();
                    let sel = SelectStmt {
                        ctes: sa.ctes.clone(),
                        xml_namespaces: Vec::new(),
                        body: SetExpr::Query(QuerySpec {
                            distinct: sa.distinct,
                            top: sa.top.clone(),
                            projection,
                            into: None,
                            from: sa.from.clone(),
                            where_clause: sa.where_clause.clone(),
                            group_by: sa.group_by.clone(),
                            group_by_sets: sa.group_by_sets.clone(),
                            group_all: false,
                            having: sa.having.clone(),
                            window_defs: Vec::new(),
                        }),
                        order_by: sa.order_by.clone(),
                        offset: sa.offset.clone(),
                        fetch: sa.fetch.clone(),
                        for_json: None,
                        for_xml: None,
                        max_recursion: sa.max_recursion,
                        query_hints: Default::default(),
                    };
                    let rs = self.run_query(&sel)?;
                    self.rowcount = rs.rows.len() as i32;
                    let loop_res: Result<(), SqlError> = (|| {
                        for row in rs.rows {
                            for (idx, val) in row.into_iter().enumerate() {
                                let tk = format!("__sa_{idx}");
                                let ty = match &rs.columns[idx].sql_type {
                            SqlType::Null => val.default_type(),
                            ty => ty.clone(),
                        };
                        self.vars.insert(tk, (ty, val));
                            }
                            for ((var_name, _), rw_e) in
                                sa.assignments.iter().zip(rewritten_rhs.iter())
                            {
                                let key = var_name.name_key();
                                let Some((ty, _)) = self.vars.get(&key).cloned() else {
                                    return Err(undeclared_target(var_name));
                                };
                                let next = self.eval_expr(rw_e, Some(&ty))?;
                                self.vars.insert(key, (ty, next));
                            }
                        }
                        Ok(())
                    })();
                    for idx in 0..temp_count {
                        self.vars.remove(&format!("__sa_{idx}"));
                    }
                    loop_res?;
                    return Ok(FlowSignal::None);
                }

                let projection: Vec<SelectItem> = sa
                    .assignments
                    .iter()
                    .map(|(_, e)| SelectItem::Expr {
                        expr: e.clone(),
                        alias: None,
                    })
                    .collect();
                let sel = SelectStmt {
                    ctes: sa.ctes.clone(),
                    xml_namespaces: Vec::new(),
                    body: SetExpr::Query(QuerySpec {
                        distinct: sa.distinct,
                        top: sa.top.clone(),
                        projection,
                        into: None,
                        from: sa.from.clone(),
                        where_clause: sa.where_clause.clone(),
                        group_by: sa.group_by.clone(),
                        group_by_sets: sa.group_by_sets.clone(),
                        group_all: false,
                        having: sa.having.clone(),
                        window_defs: Vec::new(),
                    }),
                    order_by: sa.order_by.clone(),
                    offset: sa.offset.clone(),
                    fetch: sa.fetch.clone(),
                    for_json: None,
                    for_xml: None,
                    max_recursion: sa.max_recursion,
                    query_hints: Default::default(),
                };
                let rs = self.run_query(&sel)?;
                self.rowcount = rs.rows.len() as i32;
                for row in rs.rows {
                    for (((var_name, _), val), column) in sa.assignments.iter().zip(row).zip(&rs.columns) {
                        let key = var_name.name_key();
                        let Some((ty, _)) = self.vars.get(&key).cloned() else {
                            return Err(undeclared_target(var_name));
                        };
                        let next = assigned_value(val, &column.sql_type, &ty)?;
                        self.vars.insert(key, (ty, next));
                    }
                }
                Ok(FlowSignal::None)
            }
            Stmt::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let holds = match &self.entering {
                    Some(label) => label_place(then_branch, label).is_some(),
                    None => self.eval_condition(condition)?,
                };
                if holds {
                    self.exec_stmt_list(then_branch)
                } else if let Some(el) = else_branch {
                    self.exec_stmt_list(el)
                } else {
                    Ok(FlowSignal::None)
                }
            }
            Stmt::While { condition, body } => {
                while self.entering.is_some() || self.eval_condition(condition)? {
                    // The interrupt of the calling statement reaches this loop.
                    if super::inline_budget::must_stop(self.conn) {
                        return Err(SqlError::cancelled());
                    }
                    match self.exec_stmt_list(body)? {
                        FlowSignal::None | FlowSignal::Continue => continue,
                        FlowSignal::Break => break,
                        sig @ (FlowSignal::Return(_) | FlowSignal::Goto(_)) => return Ok(sig),
                    }
                }
                Ok(FlowSignal::None)
            }
            Stmt::Exec(exec_stmt) => {
                let pname = exec_stmt.proc_name.display().to_ascii_uppercase();
                if matches!(
                    pname.as_str(),
                    "XP_REGREAD" | "DBO.XP_REGREAD" | "MASTER.DBO.XP_REGREAD"
                ) {
                    let val_name = exec_stmt
                        .args
                        .get(2)
                        .map(|a| self.eval_expr(&a.value, None))
                        .transpose()?
                        .map(|v| v.to_display_string())
                        .unwrap_or_default();
                    let reg_val = if val_name.eq_ignore_ascii_case("TimeZoneKeyName") {
                        SqlValue::String("UTC".into())
                    } else {
                        SqlValue::Null
                    };
                    if let Some(out_arg) = exec_stmt.args.iter().find(|a| a.is_output)
                        && let Expr::Var(vname) = &out_arg.value
                    {
                        let key = vname.name_key();
                        if let Some((ty, _)) = self.vars.get(&key).cloned() {
                            let coerced = coerce_value(reg_val, &ty)?;
                            self.vars.insert(key, (ty, coerced));
                        }
                    }
                    if let Some(rv) = &exec_stmt.return_var {
                        let key = rv.name_key();
                        let ty = self
                            .vars
                            .get(&key)
                            .map(|(t, _)| t.clone())
                            .unwrap_or(SqlType::Int);
                        self.vars.insert(key, (ty, SqlValue::Int(0)));
                    }
                    return Ok(FlowSignal::None);
                }
                // EXEC can call another function here, but no procedure.
                let named = exec_stmt.args.iter().any(|arg| arg.name.is_some() || arg.is_output);
                let name = &exec_stmt.proc_name;
                let schema = name.schema_name().filter(|schema| !schema.is_empty()).unwrap_or("dbo").to_owned();
                let is_function = pockettsql_catalog::schema::find_module(self.conn, &schema, name.table_name(), Some("FN"))?.is_some();
                if !is_function && exec_stmt.name_variable.is_none() && !exec_stmt.dynamic
                    && !["sp_", "xp_"].iter().any(|prefix| name.table_name().name_key().starts_with(prefix))
                    && pockettsql_catalog::schema::find_module(self.conn, &schema, name.table_name(), None)?.is_none()
                {
                    return Err(SqlError::new(2812, 16, 62, format!("Could not find stored procedure '{}'.", name.display())));
                }
                if named || !is_function || exec_stmt.name_variable.is_some() {
                    return Err(SqlError::new(557, 16, 2,
                        "Only functions and some extended stored procedures can be executed from within a function."));
                }
                let call = Expr::FunctionCall {
                    name: ObjectName::from(vec![schema, name.table_name().to_owned()]),
                    distinct: false,
                    args: exec_stmt.args.iter().map(|arg| pockettsql_parser::FunctionArg::Expr(arg.value.clone())).collect(),
                    within_group: None,
                    over: None,
                    ignore_nulls: false,
                };
                let value = self.eval_expr(&call, None)?;
                if let Some(target) = &exec_stmt.return_var {
                    let key = target.name_key();
                    if let Some((ty, _)) = self.vars.get(&key).cloned() {
                        let value = coerce_value(value, &ty)?;
                        self.vars.insert(key, (ty, value));
                    }
                }
                Ok(FlowSignal::None)
            }
            Stmt::DeclareTable { name, columns, constraints } => {
                self.declare_table(name, columns, constraints)?;
                Ok(FlowSignal::None)
            }
            Stmt::Insert(ins) => {
                let tv_key = normalize_tv_name(ins.table.table_name());
                let table = self.table_vars.get(&tv_key)
                    .ok_or_else(|| SqlError::invalid_object(&ins.table.display()))?;
                let mut positions = table.positions(&ins.columns)?;
                let mut added = Vec::new();
                match &ins.source {
                    pockettsql_parser::InsertSource::Values(val_rows) => {
                        for vrow in val_rows {
                            added.push(positions.iter().zip(vrow)
                                .map(|(&ci, expr)| self.assigned(table, ci, expr)).collect::<Result<Vec<_>, _>>()?);
                        }
                    }
                    pockettsql_parser::InsertSource::Select(sel) => {
                        for row in self.run_query(sel)?.rows {
                            added.push(positions.iter().zip(row)
                                .map(|(&ci, value)| self.stored(table, ci, value)).collect::<Result<Vec<_>, _>>()?);
                        }
                    }
                    pockettsql_parser::InsertSource::DefaultValues => {
                        positions.clear();
                        added.push(Vec::new());
                    }
                    pockettsql_parser::InsertSource::Exec(_) => {
                        return Err(SqlError::internal(
                            "INSERT ... EXEC inside UDF table variable is not supported.",
                        ));
                    }
                }
                if let Some(top) = &ins.top {
                    let n = self
                        .eval_expr(&top.expr, Some(&SqlType::BigInt))?
                        .as_i64()?
                        .unwrap_or(0);
                    let keep = if top.percent {
                        ((added.len() as f64) * (n as f64) / 100.0).ceil().max(0.0) as usize
                    } else {
                        n.max(0) as usize
                    };
                    added.truncate(keep);
                }
                let changes = self.insert_rows(&tv_key, &positions, added)?;
                self.output_into(&tv_key, ins.output.as_ref(), &changes)?;
                self.rowcount = changes.len() as i32;
                Ok(FlowSignal::None)
            }
            Stmt::Update(upd) => {
                let tv_key = resolve_tv_target_key(&upd.target, &upd.from);
                let Some(table) = self.table_vars.get(&tv_key) else {
                    return Err(SqlError::invalid_object(&upd.target.display()));
                };
                let cols_def = &table.columns;
                let mut target_col_indices = Vec::with_capacity(upd.assignments.len());
                let mut proj = vec![SelectItem::Expr {
                    expr: Expr::Ident(ROW_INDEX.into()),
                    alias: Some(ROW_INDEX.into()),
                }];
                for (cname, rhs_expr) in &upd.assignments {
                    let pos = cols_def
                        .iter()
                        .position(|c| c.name.same_name(cname))
                        .ok_or_else(|| SqlError::invalid_column(cname))?;
                    target_col_indices.push(pos);
                    let value = match rhs_expr {
                        Expr::Default => cols_def[pos].default.clone().unwrap_or(Expr::Null),
                        other => other.clone(),
                    };
                    proj.push(SelectItem::Expr {
                        expr: value,
                        alias: None,
                    });
                }
                let eff_from = if upd.from.is_empty() {
                    vec![pockettsql_parser::TableRef {
                        factor: TableFactor::Table {
                            name: upd.target.clone(),
                            system_time: None,
                            tablesample: None,
                            hints: Vec::new(),
                            alias: upd.alias.clone(),
                        },
                        joins: Vec::new(),
                    }]
                } else {
                    upd.from.clone()
                };
                let sel = SelectStmt {
                    ctes: upd.ctes.clone(),
                    xml_namespaces: Vec::new(),
                    body: SetExpr::Query(QuerySpec {
                        distinct: false,
                        top: upd.top.clone(),
                        projection: proj,
                        into: None,
                        from: eff_from,
                        where_clause: upd.where_clause.clone(),
                        group_by: Vec::new(),
                        group_by_sets: None,
                        group_all: false,
                        having: None,
                        window_defs: Vec::new(),
                    }),
                    order_by: Vec::new(),
                    offset: None,
                    fetch: None,
                    for_json: None,
                    for_xml: None,
                    max_recursion: upd.max_recursion,
                    query_hints: Default::default(),
                };
                let rw = rewrite_select_for_tv(&sel, &self.table_vars, Some(&tv_key));
                let rs = self.run_query_raw(&rw)?;
                let mut seen = HashSet::new();
                let mut changed = Vec::new();
                for row in rs.rows {
                    let index = row.first().and_then(|v| v.as_i64().ok().flatten()).and_then(|i| usize::try_from(i).ok());
                    // A join can find a row more than once. The first match counts.
                    let Some(index) = index.filter(|i| *i < table.rows.len() && seen.insert(*i)) else { continue };
                    let mut new = table.rows[index].clone();
                    for (&column, value) in target_col_indices.iter().zip(row.into_iter().skip(1)) {
                        new[column] = self.stored(table, column, value)?;
                    }
                    changed.push((index, new));
                }
                let changes = self.replace_rows(&tv_key, changed)?;
                self.output_into(&tv_key, upd.output.as_ref(), &changes)?;
                self.rowcount = changes.len() as i32;
                Ok(FlowSignal::None)
            }
            Stmt::Delete(del) => {
                let tv_key = resolve_tv_target_key(&del.target, &del.from);
                if !self.table_vars.contains_key(&tv_key) {
                    return Err(SqlError::invalid_object(&del.target.display()));
                }
                if del.where_clause.is_none() && del.from.is_empty() && del.top.is_none() && del.output.is_none() {
                    if let Some(table) = self.table_vars.get_mut(&tv_key) {
                        self.rowcount = table.rows.len() as i32;
                        table.rows.clear();
                    }
                    return Ok(FlowSignal::None);
                }
                let eff_from = if del.from.is_empty() {
                    vec![pockettsql_parser::TableRef {
                        factor: TableFactor::Table {
                            name: del.target.clone(),
                            system_time: None,
                            tablesample: None,
                            hints: Vec::new(),
                            alias: del.alias.clone(),
                        },
                        joins: Vec::new(),
                    }]
                } else {
                    del.from.clone()
                };
                let sel = SelectStmt {
                    ctes: del.ctes.clone(),
                    xml_namespaces: Vec::new(),
                    body: SetExpr::Query(QuerySpec {
                        distinct: false,
                        top: del.top.clone(),
                        projection: vec![SelectItem::Expr {
                            expr: Expr::Ident(ROW_INDEX.into()),
                            alias: Some(ROW_INDEX.into()),
                        }],
                        into: None,
                        from: eff_from,
                        where_clause: del.where_clause.clone(),
                        group_by: Vec::new(),
                        group_by_sets: None,
                        group_all: false,
                        having: None,
                        window_defs: Vec::new(),
                    }),
                    order_by: Vec::new(),
                    offset: None,
                    fetch: None,
                    for_json: None,
                    for_xml: None,
                    max_recursion: del.max_recursion,
                    query_hints: Default::default(),
                };
                let rw = rewrite_select_for_tv(&sel, &self.table_vars, Some(&tv_key));
                let rs = self.run_query_raw(&rw)?;
                let mut to_del: HashSet<usize> = HashSet::new();
                for row in rs.rows {
                    if let Some(i) = row
                        .first()
                        .and_then(|v| v.as_i64().ok().flatten())
                        .and_then(|n| usize::try_from(n).ok())
                    {
                        to_del.insert(i);
                    }
                }
                let mut changes = Vec::new();
                if let Some(table) = self.table_vars.get_mut(&tv_key) {
                    let rows = std::mem::take(&mut table.rows);
                    for (idx, row) in rows.into_iter().enumerate() {
                        if to_del.contains(&idx) {
                            changes.push((Some(row), None));
                        } else {
                            table.rows.push(row);
                        }
                    }
                }
                self.output_into(&tv_key, del.output.as_ref(), &changes)?;
                self.rowcount = changes.len() as i32;
                Ok(FlowSignal::None)
            }
            Stmt::DeclareCursor { name, cursor, .. } => {
                self.cursors
                    .insert(name.name_key(), (cursor.query.clone(), None));
                Ok(FlowSignal::None)
            }
            Stmt::OpenCursor { name, .. } => {
                let key = name.name_key();
                let Some(q) = self.cursors.get(&key).map(|(q, _)| q.clone()) else {
                    return Err(SqlError::new(
                        16916,
                        16,
                        1,
                        format!("A cursor with the name '{name}' does not exist."),
                    ));
                };
                let rs = self.run_query(&q)?;
                if let Some((_, st)) = self.cursors.get_mut(&key) {
                    *st = Some((rs.rows, -1));
                }
                Ok(FlowSignal::None)
            }
            Stmt::FetchCursor {
                orientation,
                name,
                into_vars,
                ..
            } => {
                let key = name.name_key();
                let fetched: Option<Vec<SqlValue>> = {
                    let pre_step = match orientation {
                        FetchOrientation::Absolute(e) | FetchOrientation::Relative(e) => {
                            Some(self.eval_expr(e, Some(&SqlType::Int))?.as_i64()?.unwrap_or(0) as isize)
                        }
                        _ => None,
                    };
                    let Some((_, Some((rows, pos)))) = self.cursors.get_mut(&key) else {
                        self.fetch_status = -1;
                        return Ok(FlowSignal::None);
                    };
                    let n = rows.len() as isize;
                    let next_pos = match orientation {
                        FetchOrientation::Next => *pos + 1,
                        FetchOrientation::Prior => *pos - 1,
                        FetchOrientation::First => 0,
                        FetchOrientation::Last => n - 1,
                        FetchOrientation::Absolute(_) => {
                            let step = pre_step.unwrap_or(0);
                            if step > 0 { step - 1 } else if step < 0 { n + step } else { -1 }
                        }
                        FetchOrientation::Relative(_) => {
                            *pos + pre_step.unwrap_or(0)
                        }
                    };
                    if next_pos >= 0 && next_pos < n {
                        *pos = next_pos;
                        Some(rows[next_pos as usize].clone())
                    } else {
                        *pos = next_pos;
                        None
                    }
                };
                if let Some(vals) = fetched {
                    self.fetch_status = 0;
                    for (vname, val) in into_vars.iter().zip(vals) {
                        let vkey = vname.name_key();
                        if let Some((ty, _)) = self.vars.get(&vkey).cloned() {
                            let coerced = coerce_value(val, &ty)?;
                            self.vars.insert(vkey, (ty, coerced));
                        }
                    }
                } else {
                    self.fetch_status = -1;
                }
                Ok(FlowSignal::None)
            }
            Stmt::CloseCursor { name, .. } => {
                let key = name.name_key();
                if let Some((_, st)) = self.cursors.get_mut(&key) {
                    *st = None;
                }
                Ok(FlowSignal::None)
            }
            Stmt::DeallocateCursor { name, .. } => {
                self.cursors.remove(&name.name_key());
                Ok(FlowSignal::None)
            }
            Stmt::Return(expr) => {
                let val = match expr {
                    Some(e) => Some(self.eval_expr(e, Some(&self.return_type))?),
                    None => None,
                };
                Ok(FlowSignal::Return(val))
            }
            other => Err(SqlError::internal(format!(
                "Statement not supported in scalar UDF: {other:?}"
            ))),
        }
    }
}

/// The columns and constraints of a declared table.
type TableShape = (Vec<ColumnDef>, Vec<TableConstraint>);

pub(super) fn resolve_table_type_cols(
    conn: &Connection,
    tt_obj: &ObjectName,
) -> Result<Option<TableShape>, SqlError> {
    let schema = tt_obj.schema_name().unwrap_or("dbo");
    let tbl = tt_obj.table_name();
    let Some((_, json_str)) = find_table_type(conn, schema, tbl)?.or_else(|| {
        if tt_obj.schema_name().is_none() {
            find_table_type(conn, "dbo", tbl).ok().flatten()
        } else {
            None
        }
    }) else {
        return Ok(None);
    };
    let val: serde_json::Value = serde_json::from_str(&json_str)
        .map_err(|e| SqlError::internal(format!("Corrupt table type metadata: {e}")))?;
    let ddl = val
        .get("ddl")
        .and_then(|v| v.as_str())
        .ok_or_else(|| SqlError::internal("Missing ddl in table type metadata."))?;
    let batch = parse_batch(ddl)?;
    if let Some(Stmt::CreateTable(ct)) = batch.statements.first() {
        Ok(Some((ct.columns.clone(), ct.constraints.clone())))
    } else {
        Ok(None)
    }
}

pub(super) fn sql_value_to_expr(v: &SqlValue) -> Expr {
    let cast = |expr: Expr, ty: &SqlType| Expr::Cast { expr: Box::new(expr), sql_type: ty.clone(), is_try: false };
    let text = |v: &SqlValue| Expr::String { value: v.to_display_string(), is_unicode: true };
    match v {
        SqlValue::Null => Expr::Null,
        SqlValue::Bit(b) => Expr::Int(if *b { "1" } else { "0" }.into()),
        SqlValue::TinyInt(n) => Expr::Int(n.to_string()),
        SqlValue::SmallInt(n) => Expr::Int(n.to_string()),
        SqlValue::Int(n) => Expr::Int(n.to_string()),
        SqlValue::BigInt(n) => Expr::Int(n.to_string()),
        SqlValue::Real(f) => Expr::Float(format!("{f:e}")),
        SqlValue::Float(f) => Expr::Float(format!("{f:e}")),
        SqlValue::Decimal(d) => Expr::Float(d.to_string()),
        SqlValue::Binary(b) => Expr::Binary(b.clone()),
        SqlValue::Variant { base_type, value } => cast(sql_value_to_expr(value), base_type),
        SqlValue::String(s) => Expr::String { value: s.clone(), is_unicode: true },
        // The newer date types read this form in every language.
        SqlValue::Date(_) => cast(text(v), &SqlType::Date),
        SqlValue::DateTime2(_) => cast(text(v), &SqlType::DateTime2(7)),
        SqlValue::DateTimeOffset { .. } => cast(text(v), &SqlType::DateTimeOffset(7)),
        SqlValue::Guid(_) => text(v),
    }
}

pub(super) fn rewrite_select_for_tv(
    sel: &SelectStmt,
    tvs: &FunctionTables,
    inject_idx_for: Option<&str>,
) -> SelectStmt {
    let mut out = sel.clone();
    out.ctes = out
        .ctes
        .into_iter()
        .map(|mut c| {
            c.query = Box::new(rewrite_select_for_tv(&c.query, tvs, inject_idx_for));
            c
        })
        .collect();
    out.body = rewrite_set_expr_for_tv(&out.body, tvs, inject_idx_for);
    out
}

pub(super) fn rewrite_expr_for_tv(
    e: &Expr,
    tvs: &FunctionTables,
) -> Expr {
    match e {
        Expr::Subquery(sq) => Expr::Subquery(Box::new(rewrite_select_for_tv(sq, tvs, None))),
        Expr::Exists { subquery, negated } => Expr::Exists {
            subquery: Box::new(rewrite_select_for_tv(subquery, tvs, None)),
            negated: *negated,
        },
        Expr::InSubquery {
            expr,
            subquery,
            negated,
        } => Expr::InSubquery {
            expr: Box::new(rewrite_expr_for_tv(expr, tvs)),
            subquery: Box::new(rewrite_select_for_tv(subquery, tvs, None)),
            negated: *negated,
        },
        Expr::QuantifiedCompare {
            left,
            op,
            quantifier,
            subquery,
        } => Expr::QuantifiedCompare {
            left: Box::new(rewrite_expr_for_tv(left, tvs)),
            op: *op,
            quantifier: *quantifier,
            subquery: Box::new(rewrite_select_for_tv(subquery, tvs, None)),
        },
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(rewrite_expr_for_tv(expr, tvs)),
        },
        Expr::BinaryOp { op, left, right } => Expr::BinaryOp {
            op: *op,
            left: Box::new(rewrite_expr_for_tv(left, tvs)),
            right: Box::new(rewrite_expr_for_tv(right, tvs)),
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(rewrite_expr_for_tv(expr, tvs)),
            negated: *negated,
        },
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Expr::IsDistinctFrom {
            left: Box::new(rewrite_expr_for_tv(left, tvs)),
            right: Box::new(rewrite_expr_for_tv(right, tvs)),
            negated: *negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(rewrite_expr_for_tv(expr, tvs)),
            low: Box::new(rewrite_expr_for_tv(low, tvs)),
            high: Box::new(rewrite_expr_for_tv(high, tvs)),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(rewrite_expr_for_tv(expr, tvs)),
            list: list.iter().map(|x| rewrite_expr_for_tv(x, tvs)).collect(),
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            escape,
            negated,
        } => Expr::Like {
            expr: Box::new(rewrite_expr_for_tv(expr, tvs)),
            pattern: Box::new(rewrite_expr_for_tv(pattern, tvs)),
            escape: escape
                .as_ref()
                .map(|x| Box::new(rewrite_expr_for_tv(x, tvs))),
            negated: *negated,
        },
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        } => Expr::Cast {
            expr: Box::new(rewrite_expr_for_tv(expr, tvs)),
            sql_type: sql_type.clone(),
            is_try: *is_try,
        },
        Expr::Convert {
            sql_type,
            expr,
            style,
            is_try,
        } => Expr::Convert {
            sql_type: sql_type.clone(),
            expr: Box::new(rewrite_expr_for_tv(expr, tvs)),
            style: style
                .as_ref()
                .map(|x| Box::new(rewrite_expr_for_tv(x, tvs))),
            is_try: *is_try,
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(rewrite_expr_for_tv(expr, tvs)),
            collation: collation.clone(),
        },
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|x| Box::new(rewrite_expr_for_tv(x, tvs))),
            when_clauses: when_clauses
                .iter()
                .map(|(w, t)| (rewrite_expr_for_tv(w, tvs), rewrite_expr_for_tv(t, tvs)))
                .collect(),
            else_clause: else_clause
                .as_ref()
                .map(|x| Box::new(rewrite_expr_for_tv(x, tvs))),
        },
        Expr::FunctionCall {
            name,
            distinct,
            args,
            within_group,
            over,
            ignore_nulls,
        } => Expr::FunctionCall {
            name: name.clone(),
            distinct: *distinct,
            args: args
                .iter()
                .map(|a| match a {
                    pockettsql_parser::FunctionArg::Expr(ex) => {
                        pockettsql_parser::FunctionArg::Expr(rewrite_expr_for_tv(ex, tvs))
                    }
                    pockettsql_parser::FunctionArg::Star => pockettsql_parser::FunctionArg::Star,
                })
                .collect(),
            within_group: within_group.clone(),
            over: over.clone(),
            ignore_nulls: *ignore_nulls,
        },
        Expr::MethodCall {
            target,
            method,
            args,
            call,
        } => Expr::MethodCall {
            call: *call,
            target: Box::new(rewrite_expr_for_tv(target, tvs)),
            method: method.clone(),
            args: args.iter().map(|a| rewrite_expr_for_tv(a, tvs)).collect(),
        },
        Expr::AtTimeZone { expr, tz } => Expr::AtTimeZone {
            expr: Box::new(rewrite_expr_for_tv(expr, tvs)),
            tz: Box::new(rewrite_expr_for_tv(tz, tvs)),
        },
        _ => e.clone(),
    }
}

pub(super) fn rewrite_set_expr_for_tv(
    se: &SetExpr,
    tvs: &FunctionTables,
    inject_idx_for: Option<&str>,
) -> SetExpr {
    match se {
        SetExpr::Query(q) => {
            let mut nq = q.clone();
            nq.projection = q
                .projection
                .iter()
                .map(|item| match item {
                    SelectItem::Expr { expr, alias } => SelectItem::Expr {
                        expr: rewrite_expr_for_tv(expr, tvs),
                        alias: alias.clone(),
                    },
                    other => other.clone(),
                })
                .collect();
            nq.where_clause = q
                .where_clause
                .as_ref()
                .map(|w| rewrite_expr_for_tv(w, tvs));
            nq.having = q.having.as_ref().map(|h| rewrite_expr_for_tv(h, tvs));
            nq.from = q
                .from
                .iter()
                .map(|tr| rewrite_table_ref_for_tv(tr, tvs, inject_idx_for))
                .collect();
            SetExpr::Query(nq)
        }
        SetExpr::SetOp { op, all, left, right } => SetExpr::SetOp {
            op: *op,
            all: *all,
            left: Box::new(rewrite_set_expr_for_tv(left, tvs, inject_idx_for)),
            right: Box::new(rewrite_set_expr_for_tv(right, tvs, inject_idx_for)),
        },
        SetExpr::Parenthesized(s) => SetExpr::Parenthesized(Box::new(rewrite_select_for_tv(
            s,
            tvs,
            inject_idx_for,
        ))),
    }
}

fn rewrite_table_ref_for_tv(
    tr: &TableRef,
    tvs: &FunctionTables,
    inject_idx_for: Option<&str>,
) -> TableRef {
    TableRef {
        factor: rewrite_factor_for_tv(&tr.factor, tvs, inject_idx_for),
        joins: tr
            .joins
            .iter()
            .map(|j| pockettsql_parser::Join {
                join_type: j.join_type,
                hint: j.hint,
                right: rewrite_factor_for_tv(&j.right, tvs, inject_idx_for),
                on: j.on.as_ref().map(|o| rewrite_expr_for_tv(o, tvs)),
            })
            .collect(),
    }
}

pub(super) fn rewrite_factor_for_tv(
    tf: &TableFactor,
    tvs: &FunctionTables,
    inject_idx_for: Option<&str>,
) -> TableFactor {
    match tf {
        TableFactor::Nested(inner) => TableFactor::Nested(Box::new(rewrite_table_ref_for_tv(inner, tvs, inject_idx_for))),
        TableFactor::Table { name, alias, .. } if name.parts.len() == 1 => {
            let tv_key = normalize_tv_name(name.table_name());
            let Some(table) = tvs.get(&tv_key) else {
                return tf.clone();
            };
            let qual = alias.as_deref().unwrap_or_else(|| name.table_name());
            table.relation(qual, inject_idx_for.is_some_and(|k| k == tv_key))
        }
        TableFactor::Derived {
            query,
            alias,
            columns,
        } => TableFactor::Derived {
            query: Box::new(rewrite_select_for_tv(query, tvs, inject_idx_for)),
            alias: alias.clone(),
            columns: columns.clone(),
        },
        _ => tf.clone(),
    }
}
