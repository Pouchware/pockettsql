use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use pockettsql_binder::{
    BoundParamOrigin, EmptySessionVars, SessionVarsView, bind_delete, bind_insert,
    bind_insert_with_identity, bind_select, bind_update, build_temp_table_ddl,
    describe_undeclared_parameters, describe_undeclared_parameters_with_conn, execute_alter_table,
    execute_create_index,
    execute_create_index_on_meta, execute_create_schema, execute_create_statistics,
    execute_create_table, execute_drop_index, execute_drop_index_on_meta, execute_drop_schema,
    execute_drop_statistics, execute_drop_table, sql_value_to_sqlite_param, sqlite_ident,
    sqlite_table_ref, sqlite_value_to_sql_value,
};
use pockettsql_catalog::{
    ColumnCatalogMeta, DbCatalogCache, DbQueryStore, Instance, IsolationLevel, LockKey, LockMode,
    LockOwner, ModuleMeta, ParamCatalogMeta, SecurityPolicyMeta, SequenceState, SessionRuntimeInfo,
    TableMeta, TemporalMeta, TriggerMeta, create_alias_type, create_fulltext_catalog,
    create_fulltext_index_meta, create_synonym, create_table_type, drop_alias_type,
    drop_fulltext_catalog, drop_fulltext_index_meta, drop_module, drop_synonym,
    drop_table_type, drop_trigger, find_active_rls_policies, find_alias_type,
    find_ddl_triggers, find_fulltext_index, find_module, find_synonym, find_table,
    find_table_type, find_temporal_meta, find_triggers_for_table, resolve_sql_type_alias,
    set_trigger_disabled, sync_configs_cache, sync_dm_hadr_replica_states_cache,
    sync_dm_tran_locks_cache, sync_messages_cache, sync_server_role_members_cache,
    sync_syslogins_cache, upsert_module, upsert_module_parameters, upsert_trigger_with_scope,
};
use pockettsql_parser::{
    AlterIndexAction, AssignOp, ColumnDef, CreateTableStmt, DbccStmt, DeleteStmt, ExecStmt, Expr,
    FetchOrientation, ForJsonSpec, ForXmlMode, ForXmlSpec, FunctionKind, InsertStmt, ObjectName,
    ProcParam, QuerySpec, ResultSetsSpec, SelectItem, SelectStmt, SetExpr, Stmt, TableConstraint,
    TableFactor, TableRef, TriggerEvent, TriggerScope, UpdateStmt, parse_batch, parse_batches,
    parse_batches_with_options,
};
use pockettsql_types::{
    ColumnCryptoMeta, ColumnMeta, ExecOutput, ResultSet, SqlDecimal, SqlError, SqlType, SqlValue,
};
use parking_lot::RwLock;
use rusqlite::{Connection, OptionalExtension, params};

use crate::engine::{
    CachedVarDecl, CompiledParamSlot, CompiledSelectPlan, EngineMetrics, ParseCache,
    ParsedBatchEntry, SharedParseCache, SharedPdefCache, SharedPlanCache,
    build_parsed_batch_entry, hash_plan_key, stmt_is_ddl_like,
};
use crate::rpc::{CompiledRowSink, FastCellRef, FastRpcVal, RpcCall, RpcParam};

#[derive(Debug, Clone)]
struct CursorState {
    query: Box<SelectStmt>,
    columns: Vec<ColumnMeta>,
    rows: Vec<Vec<SqlValue>>,
    pos: isize,
    is_open: bool,
    scrollable: bool,
}

#[derive(Debug, Clone)]
struct ApiCursorState {
    stmt_sql: String,
    columns: Vec<ColumnMeta>,
    rows: Vec<Vec<SqlValue>>,
    pos: usize,
    last_start: usize,
}

#[derive(Debug, Clone)]
pub struct PendingBulkInsert {
    pub table_schema: String,
    pub table_name: String,
    pub columns: Vec<String>,
    pub keep_identity: bool,
    pub is_temp: bool,
}

#[derive(Debug, Clone)]
enum FlowSignal {
    None,
    Break,
    Continue,
    Goto(String),
    Return(#[allow(dead_code)] Option<SqlValue>),
}

fn is_temp_or_var_obj(name: &ObjectName) -> bool {
    let t = name.table_name();
    t.starts_with('#') || t.starts_with('@')
}

#[inline]
pub(crate) fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

#[inline]
fn hash_str_fnv64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h = (h ^ (*b as u64)).wrapping_mul(0x1000_0000_01b3);
    }
    h
}

type LocalParseCache = RefCell<(u64, Vec<(u64, Arc<str>, ParsedBatchEntry)>)>;
type LocalPlanL1Entry = (u64, u64, Arc<str>, Arc<str>, Arc<str>, Arc<CompiledSelectPlan>);

pub struct Session {
    pub session_id: u64,
    pub(crate) instance: Arc<Instance>,
    pub(crate) runtime: Arc<RwLock<SessionRuntimeInfo>>,
    fast_stmts: FastStmtCache,
    pub(crate) conn: Connection,
    pub(crate) vars: HashMap<String, (SqlType, SqlValue)>,
    pub(crate) rowcount: i32,
    trancount: i32,
    last_identity: Option<i64>,
    last_error: i32,
    try_depth: usize,
    pub(crate) nocount: bool,
    last_catch_error: Option<SqlError>,
    prepared: HashMap<i32, (String, String)>,
    next_prep_handle: i32,
    temp_tables: HashMap<String, TableMeta>,
    temp_counter: u64,
    initial_db: String,
    xact_abort: bool,
    xact_uncommittable: bool,
    identity_insert_table: Option<String>,
    attached_dbs: RefCell<HashMap<String, String>>,
    trigger_depth: u8,
    nestlevel: i32,
    active_instead_of: Vec<i64>,
    xml_docs: HashMap<i32, String>,
    next_xml_doc: i32,
    pending_bulk: Option<PendingBulkInsert>,
    pub(crate) cancel_flag: Arc<AtomicBool>,
    fmtonly: bool,
    noexec: bool,
    showplan_all: bool,
    textsize: i64,
    cursors: HashMap<String, CursorState>,
    global_cursors: HashMap<String, CursorState>,
    cursor_vars: HashMap<String, Option<CursorState>>,
    cursor_output_handoff: HashMap<String, CursorState>,
    last_cursor_rows: i32,
    api_cursors: HashMap<i32, ApiCursorState>,
    api_prepared_cursors: HashMap<i32, (String, String)>,
    next_api_cursor_handle: i32,
    fetch_status: i32,
    proc_id_stack: Vec<i64>,
    pub(crate) user_stack: Vec<String>,
    metrics: Arc<EngineMetrics>,
    parse_cache: ParseCache,
    local_parse_cache: LocalParseCache,
    pdef_cache: Arc<SharedPdefCache>,
    plan_cache: Arc<SharedPlanCache>,
    local_plan_l1: Vec<LocalPlanL1Entry>,
    db_schema_ver: Arc<AtomicU64>,
    tx_had_ddl: bool,
    catalog_cache: Arc<DbCatalogCache>,
    current_db_cached: String,
    current_db_lower: String,
    query_store: Arc<DbQueryStore>,
    param_scratch: Vec<rusqlite::types::Value>,
    current_dml_verb: &'static str,
    current_dml_target_oid: Option<i64>,
    isolation_level: IsolationLevel,
    lock_timeout_ms: i64,
    tx_snapshot_ver: Option<u64>,
    tx_touched_rows: Vec<(i64, String)>,
    tx_has_writes: bool,
    tx_sqlite_active: bool,
    tx_staged_ops: Vec<StagedTxOp>,
    stats_io: bool,
    stats_time: bool,
    showplan_text: bool,
    showplan_xml: bool,
    archiving_suppressed: bool,
    replication_suppressed: bool,
    in_execute_batch: bool,
    pending_wal_batches: Vec<(String, String)>,
    language: String,
    implicit_transactions: bool,
    rowcount_limit: i64,
    datefirst: i32,
    dateformat: String,
    ansi_nulls: bool,
    concat_null_yields_null: bool,
    quoted_identifier: bool,
    arithabort: bool,
    arithignore: bool,
    ansi_warnings: bool,
    ansi_padding: bool,
    ansi_null_dflt_on: bool,
    cursor_close_on_commit: bool,
    numeric_roundabort: bool,
    parseonly: bool,
    context_info: Option<Vec<u8>>,
    proc_stack: Vec<String>,
    error_origin_proc: Option<String>,
    last_catch_procedure: Option<String>,
    active_trigger_stack: Vec<(i64, bool)>,
    ownership_chain_schema: Option<String>,
    synced_db_catalog_ver: u64,
    deadlock_priority: i8,
    last_input_sql: String,
    in_ddl_trigger: bool,
    ddl_trigger_rolled_back: bool,
    outer_tx_name: Option<String>,
    pub(crate) app_role_cookie: Option<(String, Vec<u8>)>,
}

type TableVarSnapshot = (String, String, Vec<String>, Vec<Vec<rusqlite::types::Value>>);

#[derive(Debug, Clone)]
struct StagedWrite {
    target_oid: i64,
    bound: pockettsql_binder::BoundWrite,
    params: Vec<rusqlite::types::Value>,
}

#[derive(Debug, Clone)]
enum StagedTxOp {
    Write(StagedWrite),
    Savepoint(String),
}

const MAX_FAST_STMTS: usize = 32;

struct FastStmtEntry {
    plan: Arc<CompiledSelectPlan>,
    schema_ver: u64,
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
}

struct FastStmtCache {
    entries: Vec<FastStmtEntry>,
}

// SAFETY: Owned exclusively by a single `!Sync` `Session` (same guarantee as `rusqlite::StatementCache`).
unsafe impl Send for FastStmtCache {}

impl FastStmtCache {
    fn new() -> Self {
        Self {
            entries: Vec::with_capacity(8),
        }
    }

    fn clear(&mut self) {
        for entry in self.entries.drain(..) {
            if !entry.stmt.is_null() {
                unsafe {
                    rusqlite::ffi::sqlite3_finalize(entry.stmt);
                }
            }
        }
    }

    fn get_or_prepare(
        &mut self,
        conn: &Connection,
        plan: &Arc<CompiledSelectPlan>,
        schema_ver: u64,
    ) -> Result<*mut rusqlite::ffi::sqlite3_stmt, rusqlite::Error> {
        for entry in &self.entries {
            if entry.schema_ver == schema_ver && Arc::ptr_eq(&entry.plan, plan) {
                return Ok(entry.stmt);
            }
        }
        // Evict stale-schema entries first if schema version bumped, else FIFO at capacity.
        let mut idx = 0;
        while idx < self.entries.len() {
            if self.entries[idx].schema_ver != schema_ver {
                let old = self.entries.swap_remove(idx);
                if !old.stmt.is_null() {
                    unsafe {
                        rusqlite::ffi::sqlite3_finalize(old.stmt);
                    }
                }
            } else {
                idx += 1;
            }
        }
        if self.entries.len() >= MAX_FAST_STMTS {
            let evicted = self.entries.remove(0);
            if !evicted.stmt.is_null() {
                unsafe {
                    rusqlite::ffi::sqlite3_finalize(evicted.stmt);
                }
            }
        }
        let sql = &plan.sqlite_sql;
        let sql_len = i32::try_from(sql.len()).unwrap_or(i32::MAX);
        let mut raw_stmt: *mut rusqlite::ffi::sqlite3_stmt = std::ptr::null_mut();
        let rc = unsafe {
            rusqlite::ffi::sqlite3_prepare_v3(
                conn.handle(),
                sql.as_ptr().cast::<std::ffi::c_char>(),
                sql_len,
                rusqlite::ffi::SQLITE_PREPARE_PERSISTENT,
                &mut raw_stmt,
                std::ptr::null_mut(),
            )
        };
        if rc != rusqlite::ffi::SQLITE_OK || raw_stmt.is_null() {
            if !raw_stmt.is_null() {
                unsafe {
                    rusqlite::ffi::sqlite3_finalize(raw_stmt);
                }
            }
            return Err(raw_sqlite_error(conn, rc));
        }
        self.entries.push(FastStmtEntry {
            plan: Arc::clone(plan),
            schema_ver,
            stmt: raw_stmt,
        });
        Ok(raw_stmt)
    }
}

impl Drop for FastStmtCache {
    fn drop(&mut self) {
        self.clear();
    }
}

struct FastStmtGuard(*mut rusqlite::ffi::sqlite3_stmt);

impl Drop for FastStmtGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                rusqlite::ffi::sqlite3_reset(self.0);
                rusqlite::ffi::sqlite3_clear_bindings(self.0);
            }
        }
    }
}

fn raw_sqlite_error(conn: &Connection, rc: std::ffi::c_int) -> rusqlite::Error {
    let msg = unsafe {
        let p = rusqlite::ffi::sqlite3_errmsg(conn.handle());
        if p.is_null() {
            None
        } else {
            Some(std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
        }
    };
    rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rc), msg)
}

#[inline]
unsafe fn raw_col_value_ref<'a>(
    raw_stmt: *mut rusqlite::ffi::sqlite3_stmt,
    col_idx: std::ffi::c_int,
) -> rusqlite::types::ValueRef<'a> {
    use rusqlite::ffi;
    use rusqlite::types::ValueRef;

    match unsafe { ffi::sqlite3_column_type(raw_stmt, col_idx) } {
        ffi::SQLITE_NULL => ValueRef::Null,
        ffi::SQLITE_INTEGER => {
            ValueRef::Integer(unsafe { ffi::sqlite3_column_int64(raw_stmt, col_idx) })
        }
        ffi::SQLITE_FLOAT => ValueRef::Real(unsafe { ffi::sqlite3_column_double(raw_stmt, col_idx) }),
        ffi::SQLITE_TEXT => unsafe {
            let ptr = ffi::sqlite3_column_text(raw_stmt, col_idx);
            let len = ffi::sqlite3_column_bytes(raw_stmt, col_idx);
            if ptr.is_null() || len <= 0 {
                ValueRef::Text(&[])
            } else {
                ValueRef::Text(std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize))
            }
        },
        ffi::SQLITE_BLOB => unsafe {
            let ptr = ffi::sqlite3_column_blob(raw_stmt, col_idx);
            let len = ffi::sqlite3_column_bytes(raw_stmt, col_idx);
            if ptr.is_null() || len <= 0 {
                ValueRef::Blob(&[])
            } else {
                ValueRef::Blob(std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize))
            }
        },
        _ => ValueRef::Null,
    }
}

impl Session {
    pub fn new(
        instance: Arc<Instance>,
        session_id: u64,
        db_name: &str,
        login_name: &str,
    ) -> Result<Self, SqlError> {
        Self::new_with_shared(
            instance,
            session_id,
            db_name,
            login_name,
            Arc::new(EngineMetrics::default()),
            Arc::new(SharedParseCache::default()),
            Arc::new(SharedPdefCache::default()),
            Arc::new(SharedPlanCache::default()),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_shared(
        instance: Arc<Instance>,
        session_id: u64,
        db_name: &str,
        login_name: &str,
        metrics: Arc<EngineMetrics>,
        parse_cache: ParseCache,
        pdef_cache: Arc<SharedPdefCache>,
        plan_cache: Arc<SharedPlanCache>,
    ) -> Result<Self, SqlError> {
        Self::new_with_shared_inner(
            instance,
            session_id,
            db_name,
            login_name,
            metrics,
            parse_cache,
            pdef_cache,
            plan_cache,
            false,
        )
    }

    pub fn new_replay_session(
        instance: Arc<Instance>,
        db_name: &str,
        metrics: Arc<EngineMetrics>,
        parse_cache: ParseCache,
    ) -> Result<Self, SqlError> {
        let mut s = Self::new_with_shared_inner(
            instance,
            0,
            db_name,
            "sa",
            metrics,
            parse_cache,
            Arc::new(SharedPdefCache::default()),
            Arc::new(SharedPlanCache::default()),
            true,
        )?;
        s.set_replay_mode(true);
        Ok(s)
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_shared_inner(
        instance: Arc<Instance>,
        session_id: u64,
        db_name: &str,
        login_name: &str,
        metrics: Arc<EngineMetrics>,
        parse_cache: ParseCache,
        pdef_cache: Arc<SharedPdefCache>,
        plan_cache: Arc<SharedPlanCache>,
        bypass_restoring: bool,
    ) -> Result<Self, SqlError> {
        let initial_db = if db_name.trim().is_empty() {
            "master"
        } else {
            db_name.trim()
        };
        let mut rt_info = SessionRuntimeInfo::new(
            initial_db,
            if login_name.trim().is_empty() {
                "sa"
            } else {
                login_name.trim()
            },
        );
        rt_info.spid = session_id;
        rt_info.principals = instance.shared_principals();
        rt_info.app_locks = Some(Arc::clone(&instance.app_locks));
        let runtime = Arc::new(RwLock::new(rt_info));
        let (canonical, conn) = if bypass_restoring {
            instance.open_database_connection_bypass_restoring(initial_db, Arc::clone(&runtime))?
        } else {
            instance.open_database_connection(initial_db, Arc::clone(&runtime))?
        };
        let db_compat = instance
            .get_database_compat_level(&canonical)
            .unwrap_or_else(|_| instance.sql_version().default_compat_level());
        runtime.write().compat_level = db_compat;
        let db_schema_ver = instance.db_schema_version_handle(&canonical);
        let catalog_cache = instance.db_catalog_cache(&canonical);
        let query_store = instance.query_store_handle(&canonical);
        let current_db_cached = canonical.clone();
        let current_db_lower = canonical.to_ascii_lowercase();
        let synced_db_catalog_ver = instance.db_catalog_version();
        let sess = Self {
            session_id,
            instance,
            runtime,
            fast_stmts: FastStmtCache::new(),
            conn,
            vars: HashMap::new(),
            rowcount: 0,
            trancount: 0,
            last_identity: None,
            last_error: 0,
            try_depth: 0,
            nocount: false,
            last_catch_error: None,
            prepared: HashMap::new(),
            next_prep_handle: 1,
            temp_tables: HashMap::new(),
            temp_counter: 0,
            initial_db: canonical,
            xact_abort: false,
            xact_uncommittable: false,
            identity_insert_table: None,
            attached_dbs: RefCell::new(HashMap::new()),
            trigger_depth: 0,
            nestlevel: 0,
            active_instead_of: Vec::new(),
            xml_docs: HashMap::new(),
            next_xml_doc: 1,
            pending_bulk: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            fmtonly: false,
            noexec: false,
            showplan_all: false,
            textsize: 2_147_483_647,
            cursors: HashMap::new(),
            global_cursors: HashMap::new(),
            cursor_vars: HashMap::new(),
            cursor_output_handoff: HashMap::new(),
            last_cursor_rows: 0,
            api_cursors: HashMap::new(),
            api_prepared_cursors: HashMap::new(),
            next_api_cursor_handle: 180150001,
            fetch_status: -1,
            proc_id_stack: Vec::new(),
            user_stack: Vec::new(),
            metrics,
            parse_cache,
            local_parse_cache: RefCell::new((0, Vec::with_capacity(16))),
            pdef_cache,
            plan_cache,
            local_plan_l1: Vec::with_capacity(8),
            db_schema_ver,
            tx_had_ddl: false,
            catalog_cache,
            current_db_cached,
            current_db_lower,
            query_store,
            param_scratch: Vec::with_capacity(16),
            current_dml_verb: "INSERT",
            current_dml_target_oid: None,
            isolation_level: IsolationLevel::ReadCommitted,
            lock_timeout_ms: -1,
            tx_snapshot_ver: None,
            tx_touched_rows: Vec::new(),
            tx_has_writes: false,
            tx_sqlite_active: false,
            tx_staged_ops: Vec::new(),
            stats_io: false,
            stats_time: false,
            showplan_text: false,
            showplan_xml: false,
            archiving_suppressed: false,
            replication_suppressed: false,
            in_execute_batch: false,
            pending_wal_batches: Vec::new(),
            language: "us_english".into(),
            implicit_transactions: false,
            rowcount_limit: 0,
            datefirst: 7,
            dateformat: "mdy".into(),
            ansi_nulls: true,
            concat_null_yields_null: true,
            quoted_identifier: true,
            arithabort: true,
            arithignore: false,
            ansi_warnings: true,
            ansi_padding: true,
            ansi_null_dflt_on: true,
            cursor_close_on_commit: false,
            numeric_roundabort: false,
            parseonly: false,
            context_info: None,
            proc_stack: Vec::new(),
            error_origin_proc: None,
            last_catch_procedure: None,
            active_trigger_stack: Vec::new(),
            ownership_chain_schema: None,
            synced_db_catalog_ver,
            deadlock_priority: 0,
            last_input_sql: String::new(),
            in_ddl_trigger: false,
            ddl_trigger_rolled_back: false,
            outer_tx_name: None,
            app_role_cookie: None,
        };
        sess.attach_scalar_udf_hook();
        sess.sync_runtime_set_options();
        Ok(sess)
    }

    pub fn set_network_endpoints(&self, local_ip: String, local_port: i32, client_ip: String) {
        let mut rt = self.runtime.write();
        rt.local_net_address = local_ip;
        rt.local_tcp_port = local_port;
        rt.client_net_address = client_ip;
    }

    fn sync_server_principals_runtime(&self) {
        self.instance.refresh_principals_cache();
        let _ = pockettsql_catalog::sync_server_principals_cache(
            &self.conn,
            &self.instance.server_principal_rows(),
        );
    }

    pub(crate) fn is_current_principal_sysadmin(&self) -> bool {
        let rt = self.runtime.read();
        let who = self
            .user_stack
            .last()
            .map(|s| s.as_str())
            .unwrap_or(rt.login_name.as_str())
            .to_ascii_lowercase();
        who == "sa"
            || who == "dbo"
            || rt
                .principals
                .read()
                .memberships
                .iter()
                .any(|(r, m)| r == "sysadmin" && m == &who)
    }

    pub fn set_replay_mode(&mut self, enabled: bool) {
        self.archiving_suppressed = enabled;
        self.replication_suppressed = enabled;
    }

    fn parse_cached(&self, sql: &str) -> Result<ParsedBatchEntry, SqlError> {
        if !self.quoted_identifier {
            let parsed = parse_batches_with_options(sql, false)?;
            return Ok(build_parsed_batch_entry(parsed));
        }
        if sql.len() <= 8192 {
            let epoch = self.parse_cache.epoch();
            let h = hash_str_fnv64(sql);
            {
                let mut l1 = self.local_parse_cache.borrow_mut();
                if l1.0 != epoch {
                    l1.0 = epoch;
                    l1.1.clear();
                } else if let Some((_, _, cached)) = l1
                    .1
                    .iter()
                    .find(|(eh, ek, _)| *eh == h && &**ek == sql)
                {
                    return Ok(cached.clone());
                }
            }
            if let Some((k_arc, cached)) = self.parse_cache.get_keyed(sql) {
                let mut l1 = self.local_parse_cache.borrow_mut();
                if l1.0 == epoch {
                    if l1.1.len() >= 16 {
                        l1.1.remove(0);
                    }
                    l1.1.push((h, k_arc, cached.clone()));
                }
                return Ok(cached);
            }
        }
        let parsed = parse_batches(sql)?;
        let entry = build_parsed_batch_entry(parsed);
        if sql.len() <= 8192 {
            let epoch = self.parse_cache.epoch();
            let h = hash_str_fnv64(sql);
            let k_arc = self.parse_cache.insert(sql, entry.clone());
            let mut l1 = self.local_parse_cache.borrow_mut();
            if l1.0 != epoch {
                l1.0 = epoch;
                l1.1.clear();
            }
            if l1.1.len() >= 16 {
                l1.1.remove(0);
            }
            l1.1.push((h, k_arc, entry.clone()));
        }
        Ok(entry)
    }

    pub(crate) fn clear_parse_cache(&self) {
        self.parse_cache.clear();
        let mut l1 = self.local_parse_cache.borrow_mut();
        l1.0 = self.parse_cache.epoch();
        l1.1.clear();
    }

    pub(crate) fn invalidate_db_schema(&mut self) {
        self.fast_stmts.clear();
        self.conn.flush_prepared_statement_cache();
        self.pdef_cache.clear();
        self.local_parse_cache.borrow_mut().1.clear();
        self.local_plan_l1.clear();
        if self.trancount == 0 {
            let cur_db = self.current_db_cached.clone();
            self.instance.bump_db_schema_version(&cur_db);
            let new_ver = self.db_schema_ver.load(Ordering::Acquire);
            self.catalog_cache.clear(new_ver);
        } else {
            self.tx_had_ddl = true;
        }
    }

    fn begin_constraint_guard(
        &mut self,
        target_oid: Option<i64>,
        is_delete: bool,
    ) -> Result<Option<(bool, bool, bool)>, SqlError> {
        let Some(oid) = target_oid else {
            return Ok(None);
        };
        let dis_ck: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM __sys_check_constraints WHERE parent_object_id = ?1 AND is_disabled = 1)",
                params![oid],
                |r| r.get(0),
            )
            .unwrap_or(false);
        let dis_fk: bool = if is_delete {
            self.conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM __sys_fks WHERE referenced_object_id = ?1 AND is_disabled = 1)",
                    params![oid],
                    |r| r.get(0),
                )
                .unwrap_or(false)
        } else {
            self.conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM __sys_fks WHERE parent_object_id = ?1 AND is_disabled = 1)",
                    params![oid],
                    |r| r.get(0),
                )
                .unwrap_or(false)
        };
        if !dis_ck && !dis_fk {
            return Ok(None);
        }
        let has_enabled: bool = !is_delete
            && (self
                .conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM __sys_check_constraints WHERE parent_object_id = ?1 AND is_disabled = 0)",
                    params![oid],
                    |r| r.get(0),
                )
                .unwrap_or(false)
                || self
                    .conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM __sys_fks WHERE parent_object_id = ?1 AND is_disabled = 0)",
                        params![oid],
                        |r| r.get(0),
                    )
                    .unwrap_or(false));
        let toggled_fk = dis_fk && !self.tx_sqlite_active;
        if toggled_fk {
            let _ = self.conn.execute_batch("PRAGMA foreign_keys = OFF;");
        }
        if dis_ck {
            let _ = self.conn.execute_batch("PRAGMA ignore_check_constraints = ON;");
        }
        if self.trancount > 0
            && !self.tx_sqlite_active
            && let Err(e) = self.materialize_tx_to_sqlite()
        {
            if dis_ck {
                let _ = self.conn.execute_batch("PRAGMA ignore_check_constraints = OFF;");
            }
            if toggled_fk && !self.tx_sqlite_active {
                let _ = self.conn.execute_batch("PRAGMA foreign_keys = ON;");
            }
            return Err(e);
        }
        let _ = self.conn.execute_batch("SAVEPOINT __pockettsql_ck;");
        Ok(Some((dis_ck, toggled_fk, has_enabled)))
    }

    fn finish_constraint_guard(
        &self,
        target_meta: Option<&TableMeta>,
        guard: Option<(bool, bool, bool)>,
        res: Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        let Some((dis_ck, toggled_fk, validate_enabled)) = guard else {
            return res;
        };
        if dis_ck {
            let _ = self.conn.execute_batch("PRAGMA ignore_check_constraints = OFF;");
        }
        let final_res = match res {
            Ok(()) => {
                if validate_enabled && let Some(tm) = target_meta {
                    pockettsql_binder::validate_table_constraints_in_conn(
                        &self.conn,
                        tm,
                        None,
                        true,
                    )
                } else {
                    Ok(())
                }
            }
            Err(e) => Err(e),
        };
        if final_res.is_err() {
            let _ = self.conn.execute_batch(
                "ROLLBACK TO SAVEPOINT __pockettsql_ck; RELEASE SAVEPOINT __pockettsql_ck;",
            );
        } else {
            let _ = self.conn.execute_batch("RELEASE SAVEPOINT __pockettsql_ck;");
        }
        if !self.tx_sqlite_active && toggled_fk {
            let _ = self.conn.execute_batch("PRAGMA foreign_keys = ON;");
        }
        final_res
    }

    fn refresh_db_schema_handle(&mut self, db_name: &str) {
        let handle = self.instance.db_schema_version_handle(db_name);
        let ver = handle.load(Ordering::Acquire);
        self.db_schema_ver = handle;
        self.tx_had_ddl = false;
        self.current_db_cached = db_name.to_string();
        self.current_db_lower = db_name.to_ascii_lowercase();
        self.catalog_cache = self.instance.db_catalog_cache(db_name);
        self.catalog_cache.sync_ver(ver);
        self.query_store = self.instance.query_store_handle(db_name);
        self.local_plan_l1.clear();
        self.synced_db_catalog_ver = self.instance.db_catalog_version();
    }

    pub fn shrink_idle_memory(&mut self) {
        self.fast_stmts.clear();
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
        if self.param_scratch.capacity() > 64 {
            self.param_scratch = Vec::with_capacity(16);
        }
    }

    fn maybe_sync_db_cache(&mut self) {
        let cur = self.instance.db_catalog_version();
        if self.synced_db_catalog_ver != cur && self.trancount == 0 && !self.tx_sqlite_active {
            let db = self.current_db_cached.clone();
            if let Ok(ver) = self.instance.sync_db_cache_if_stale(&db, &self.conn) {
                self.synced_db_catalog_ver = ver;
            }
        }
    }

    #[inline]
    pub fn has_replication_hook(&self) -> bool {
        self.instance.has_replication_hook()
    }

    #[inline]
    pub fn can_reset_connection_inline(&self, skip_tran: bool) -> bool {
        self.temp_tables.is_empty()
            && (skip_tran || self.current_db_cached.eq_ignore_ascii_case(&self.initial_db))
    }

    #[inline]
    pub fn is_fast_inline_sql(&self, sql: &str) -> bool {
        if contains_ascii_ignore_case(sql, "query_store") {
            return false;
        }
        self.parse_cached(sql)
            .map(|entry| entry.is_fast_inline)
            .unwrap_or(false)
    }

    fn parse_pdef_shared(&self, pdef_trimmed: &str) -> Result<Arc<[CachedVarDecl]>, SqlError> {
        if let Some(cached) = self.pdef_cache.get(pdef_trimmed) {
            return Ok(cached);
        }
        let decl_sql = format!("DECLARE {pdef_trimmed}");
        let decl_batch = parse_batch(&decl_sql)?;
        let vec_decls: Vec<CachedVarDecl> = if let Some(Stmt::Declare(d)) = decl_batch.statements.first() {
            d.iter()
                .map(|vd| CachedVarDecl {
                    orig_name: Box::from(vd.name.as_str()),
                    name_lower: Box::from(vd.name.to_ascii_lowercase().as_str()),
                    sql_type: vd.sql_type.clone(),
                })
                .collect()
        } else {
            Vec::new()
        };
        let arc: Arc<[CachedVarDecl]> = Arc::from(vec_decls);
        if pdef_trimmed.len() <= 2048 {
            self.pdef_cache.insert(pdef_trimmed, Arc::clone(&arc));
        }
        Ok(arc)
    }

    /// Zero-allocation fast-path execution for steady-state cached `SELECT` batches and
    /// parameterized `sp_executesql` RPCs. Returns `Ok(None)` when the statement requires the
    /// general execution pipeline (multi-statement, DML, non-default SET flags, CBO planner,
    /// triggers/RLS/DDM/AE, or sink abort on large streaming payloads).
    pub fn execute_compiled_select_streaming<S: CompiledRowSink>(
        &mut self,
        sql: &str,
        pdef: &str,
        rpc_args: &[(&str, FastRpcVal<'_>)],
        client_ce: bool,
        sink: &mut S,
    ) -> Result<Option<u64>, SqlError> {
        let _ = client_ce;
        let pdef_trimmed = pdef.trim();
        if self.fmtonly
            || self.noexec
            || self.showplan_text
            || self.showplan_xml
            || self.showplan_all
            || self.stats_io
            || self.stats_time
            || self.parseonly
            || self.numeric_roundabort
            || self.textsize < 2_147_483_647
            || self.implicit_transactions
            || self.trancount != 0
            || self.tx_had_ddl
            || !self.tx_staged_ops.is_empty()
            || self.has_nondefault_planner_set_options()
            || self.isolation_level != IsolationLevel::ReadCommitted
            || !self.user_stack.is_empty()
            || (pdef_trimmed.is_empty() && !self.vars.is_empty())
            || contains_ascii_ignore_case(pdef_trimmed, "out")
            || sql.len() > 8192
            || pdef.len() > 2048
            || contains_ascii_ignore_case(sql, "query_store")
            || contains_ascii_ignore_case(sql, "__sys_")
            || contains_ascii_ignore_case(sql, "sys.")
            || contains_ascii_ignore_case(sql, "formatmessage")
        {
            return Ok(None);
        }

        let started = std::time::Instant::now();
        self.cancel_flag.store(false, Ordering::Release);
        self.maybe_sync_db_cache();

        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        let key_hash = hash_plan_key(&self.current_db_lower, cur_ver, sql, pdef_trimmed);

        let plan = if let Some((_, _, _, _, _, hit)) = self.local_plan_l1.iter().find(|e| {
            e.0 == key_hash
                && e.1 == cur_ver
                && *e.2 == *self.current_db_lower
                && &*e.3 == sql
                && &*e.4 == pdef_trimmed
        }) {
            Arc::clone(hit)
        } else if let Some((db_k, sql_k, pdef_k, hit)) =
            self.plan_cache
                .get(key_hash, &self.current_db_lower, cur_ver, sql, pdef_trimmed)
        {
            if self.local_plan_l1.len() >= 8 {
                self.local_plan_l1.remove(0);
            }
            self.local_plan_l1.push((
                key_hash,
                cur_ver,
                db_k,
                sql_k,
                pdef_k,
                Arc::clone(&hit),
            ));
            hit
        } else {
            let entry = self.parse_cached(sql)?;
            if entry.has_write || entry.has_ddl {
                return Ok(None);
            }
            let batches = entry.batches;
            if batches.len() != 1 || batches[0].statements.len() != 1 {
                return Ok(None);
            }
            let Stmt::Select(sel) = &batches[0].statements[0] else {
                return Ok(None);
            };
            if !select_is_compiled_cacheable(sel) {
                return Ok(None);
            }
            if self.select_has_rls_ddm_crypto_or_temporal(sel)? {
                return Ok(None);
            }

            let pdef_decls = if pdef_trimmed.is_empty() {
                None
            } else {
                Some(self.parse_pdef_shared(pdef_trimmed)?)
            };

            let mut dummy_vars = HashMap::new();
            if let Some(decls) = &pdef_decls {
                dummy_vars.reserve(decls.len());
                for (i, d) in decls.iter().enumerate() {
                    let fv = find_fast_rpc_arg(rpc_args, &d.name_lower, Some(i));
                    let sv = fast_rpc_val_to_sql_value(fv, &d.sql_type)?;
                    dummy_vars.insert(d.name_lower.to_string(), (d.sql_type.clone(), sv));
                }
            }
            let saved_vars = std::mem::replace(&mut self.vars, dummy_vars);

            let bind_attempt = (|| -> Result<Option<Arc<CompiledSelectPlan>>, SqlError> {
                let (sel_rw, mstvf_temps) = self.materialize_mstvfs_in_select(sel)?;
                if sel_rw.is_some() {
                    self.drop_mstvf_temps(&mstvf_temps);
                    return Ok(None);
                }
                let planner_cfg = pockettsql_planner::PlannerConfig {
                    parallel_db_path: self.instance.parallel_read_db_path(&self.current_db_cached),
                    maxdop: sel.query_hints.maxdop.unwrap_or(0) as usize,
                    trancount: 0,
                    force_for_showplan: false,
                    work_mem_bytes: self.metrics.work_mem_bytes.load(Ordering::Relaxed),
                };
                if pockettsql_planner::will_intercept_select(sel, &self.conn, self, planner_cfg) {
                    return Ok(None);
                }
                let rw_sel = pockettsql_planner::rewrite_select(sel);
                let exec_sel = rw_sel.as_ref().unwrap_or(sel);
                let bound = bind_select(exec_sel, &self.conn, self)?;
                if bound.has_volatile_sysvar
                    || bound.params.len() > 64
                    || bound.columns.iter().any(|c| c.crypto_meta.is_some())
                {
                    return Ok(None);
                }
                let mut slots = Vec::with_capacity(bound.params.len());
                for (val, origin) in bound.params.iter().zip(bound.param_origins.iter()) {
                    match origin {
                        BoundParamOrigin::Literal => {
                            slots.push(CompiledParamSlot::Literal(sql_value_to_sqlite_param(val)));
                        }
                        BoundParamOrigin::Var(var_lower) => {
                            let Some((param_pos, sql_type)) = pdef_decls.as_ref().and_then(|decls| {
                                decls
                                    .iter()
                                    .enumerate()
                                    .find(|(_, d)| &*d.name_lower == var_lower.as_str())
                                    .map(|(i, d)| (i, d.sql_type.clone()))
                            }) else {
                                return Ok(None);
                            };
                            slots.push(CompiledParamSlot::RpcVar {
                                var_lower: Box::from(var_lower.as_str()),
                                param_pos,
                                sql_type,
                            });
                        }
                    }
                }
                Ok(Some(Arc::new(CompiledSelectPlan {
                    sqlite_sql: Box::from(bound.sql.as_str()),
                    columns: bound.columns.into_boxed_slice(),
                    slots: slots.into_boxed_slice(),
                })))
            })();

            self.vars = saved_vars;
            let Some(built) = bind_attempt? else {
                return Ok(None);
            };
            let (db_k, sql_k, pdef_k, cached) = self.plan_cache.insert(
                key_hash,
                &self.current_db_lower,
                cur_ver,
                sql,
                pdef_trimmed,
                built,
            );
            if self.local_plan_l1.len() >= 8 {
                self.local_plan_l1.remove(0);
            }
            self.local_plan_l1
                .push((key_hash, cur_ver, db_k, sql_k, pdef_k, Arc::clone(&cached)));
            cached
        };

        let raw_stmt = self
            .fast_stmts
            .get_or_prepare(&self.conn, &plan, cur_ver)
            .map_err(|e| self.map_sqlite_err(e))?;
        let guard = FastStmtGuard(raw_stmt);

        for (slot_idx, slot) in plan.slots.iter().enumerate() {
            let bind_idx = (slot_idx + 1) as std::ffi::c_int;
            let rc = match slot {
                CompiledParamSlot::Literal(v) => bind_raw_sqlite_value(raw_stmt, bind_idx, v),
                CompiledParamSlot::RpcVar {
                    var_lower,
                    param_pos,
                    sql_type,
                } => {
                    let fv = find_fast_rpc_arg(rpc_args, var_lower, Some(*param_pos));
                    bind_fast_rpc_param_raw(raw_stmt, bind_idx, fv, sql_type)
                }
            };
            if rc != rusqlite::ffi::SQLITE_OK {
                drop(guard);
                return Err(self.map_sqlite_err(raw_sqlite_error(&self.conn, rc)));
            }
        }

        sink.on_columns(&plan.columns);
        let mut row_count = 0u64;
        loop {
            let rc = unsafe { rusqlite::ffi::sqlite3_step(raw_stmt) };
            if rc == rusqlite::ffi::SQLITE_ROW {
                if sink.should_abort() {
                    return Ok(None);
                }
                sink.on_row_start();
                for (cidx, col) in plan.columns.iter().enumerate() {
                    let raw = unsafe { raw_col_value_ref(raw_stmt, cidx as std::ffi::c_int) };
                    let cell = sqlite_value_ref_to_fast_cell(raw, &col.sql_type)?;
                    sink.on_cell(col, cell);
                }
                row_count += 1;
            } else if rc == rusqlite::ffi::SQLITE_DONE {
                break;
            } else {
                drop(guard);
                return Err(self.map_sqlite_err(raw_sqlite_error(&self.conn, rc)));
            }
        }
        drop(guard);

        self.rowcount = row_count as i32;
        self.metrics.inc_queries_for_session(self.session_id);
        let elapsed_us = started.elapsed().as_micros() as u64;
        let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
        self.query_store.record_fast(sql, elapsed_us, now_ms);
        self.metrics
            .record_query_duration_for_session(self.session_id, elapsed_us);
        Ok(Some(row_count))
    }

    fn select_has_rls_ddm_crypto_or_temporal(&self, sel: &SelectStmt) -> Result<bool, SqlError> {
        let mut tables: Vec<&ObjectName> = Vec::new();
        collect_table_names_from_set_expr(&sel.body, &mut tables);
        for cte in &sel.ctes {
            collect_table_names_from_set_expr(&cte.query.body, &mut tables);
        }
        for name in tables {
            let schema = name.schema_name().unwrap_or("dbo");
            let tname = name.table_name();
            if let Some(tm) = self.find_table_cached(schema, tname)? {
                if tm.columns.iter().any(|c| c.masking_function.is_some()) {
                    return Ok(true);
                }
                if !self.cached_rls_policies(tm.object_id).unwrap_or_default().is_empty() {
                    return Ok(true);
                }
                if !self
                    .cached_table_crypto_map(tm.object_id)
                    .unwrap_or_default()
                    .is_empty()
                {
                    return Ok(true);
                }
                if self.cached_temporal_meta(tm.object_id).flatten().is_some() {
                    return Ok(true);
                }
                if self.has_any_disabled_clustered_cached()
                    && self.has_disabled_clustered_index(tm.object_id)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn find_table_cached(&self, schema: &str, name: &str) -> Result<Option<TableMeta>, SqlError> {
        if self.tx_had_ddl {
            return find_table(&self.conn, schema, name);
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        let key = (schema.to_ascii_lowercase(), name.to_ascii_lowercase());
        {
            let guard = self.catalog_cache.inner.read();
            if let Some(hit) = guard.tables.get(&key) {
                return Ok(hit.as_deref().cloned());
            }
        }
        let val = find_table(&self.conn, schema, name)?;
        let mut guard = self.catalog_cache.inner.write();
        if guard.schema_ver == cur_ver {
            if guard.tables.len() >= 2048 {
                guard.tables.clear();
            }
            guard.tables.insert(key, val.clone().map(Arc::new));
        }
        Ok(val)
    }

    fn find_module_cached(
        &self,
        schema: &str,
        name: &str,
        obj_type: Option<&str>,
    ) -> Result<Option<ModuleMeta>, SqlError> {
        if self.tx_had_ddl {
            return find_module(&self.conn, schema, name, obj_type);
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        let key = (
            schema.to_ascii_lowercase(),
            name.to_ascii_lowercase(),
            obj_type.map(|t| t.to_ascii_uppercase()),
        );
        {
            let guard = self.catalog_cache.inner.read();
            if let Some(hit) = guard.modules.get(&key) {
                return Ok(hit.as_deref().cloned());
            }
        }
        let val = find_module(&self.conn, schema, name, obj_type)?;
        let mut guard = self.catalog_cache.inner.write();
        if guard.schema_ver == cur_ver {
            if guard.modules.len() >= 2048 {
                guard.modules.clear();
            }
            guard.modules.insert(key, val.clone().map(Arc::new));
        }
        Ok(val)
    }

    fn triggers_for_table_cached(&self, parent_object_id: i64) -> Result<Vec<TriggerMeta>, SqlError> {
        if self.tx_had_ddl {
            return find_triggers_for_table(&self.conn, parent_object_id);
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        {
            let guard = self.catalog_cache.inner.read();
            if let Some(hit) = guard.triggers.get(&parent_object_id) {
                return Ok(hit.to_vec());
            }
        }
        let val = find_triggers_for_table(&self.conn, parent_object_id)?;
        let mut guard = self.catalog_cache.inner.write();
        if guard.schema_ver == cur_ver {
            if guard.triggers.len() >= 1024 {
                guard.triggers.clear();
            }
            guard
                .triggers
                .insert(parent_object_id, Arc::from(val.clone()));
        }
        Ok(val)
    }

    pub fn reset_connection(&mut self, skip_tran: bool) -> Result<Option<(String, String)>, SqlError> {
        if !skip_tran {
            if self.trancount > 0 {
                let _ = self.rollback_tx(None);
            }
            if self.tx_sqlite_active || !self.conn.is_autocommit() {
                let _ = self.conn.execute_batch("ROLLBACK");
                self.tx_sqlite_active = false;
            }
            self.instance
                .app_locks
                .release_all_for_owner(LockOwner::Transaction(self.session_id));
            self.instance.lock_manager.release_all(self.session_id);
            self.outer_tx_name = None;
        }
        let temp_keys: Vec<String> = self.temp_tables.keys().cloned().collect();
        for k in temp_keys {
            if let Some(meta) = self.temp_tables.remove(&k) {
                let _ = self.conn.execute_batch(&format!(
                    "DROP TABLE IF EXISTS {}",
                    sqlite_ident(&meta.physical_name)
                ));
            }
        }
        self.vars.clear();
        self.prepared.clear();
        self.rowcount = 0;
        self.last_identity = None;
        self.last_error = 0;
        self.try_depth = 0;
        self.nocount = false;
        self.xact_abort = false;
        self.xact_uncommittable = false;
        self.last_catch_error = None;
        self.identity_insert_table = None;
        self.runtime.write().session_context.clear();
        self.attached_dbs.borrow_mut().clear();
        self.pending_bulk = None;
        self.nestlevel = 0;
        self.active_instead_of.clear();
        self.xml_docs.clear();
        self.fmtonly = false;
        self.noexec = false;
        self.stats_io = false;
        self.stats_time = false;
        self.showplan_text = false;
        self.showplan_xml = false;
        self.showplan_all = false;
        self.textsize = 2_147_483_647;
        self.cursors.clear();
        self.global_cursors.clear();
        self.cursor_vars.clear();
        self.cursor_output_handoff.clear();
        self.last_cursor_rows = 0;
        self.api_cursors.clear();
        self.api_prepared_cursors.clear();
        self.fetch_status = -1;
        self.proc_id_stack.clear();
        self.user_stack.clear();
        self.app_role_cookie = None;
        {
            let mut rt = self.runtime.write();
            rt.proc_id = 0;
            rt.cursor_rows = 0;
            rt.cursor_status.clear();
            rt.trigger_stack.clear();
            rt.open_symmetric_keys.clear();
            rt.current_user_name = "dbo".into();
        }
        self.language = "us_english".into();
        self.implicit_transactions = false;
        self.rowcount_limit = 0;
        self.datefirst = 7;
        self.dateformat = "mdy".into();
        self.ansi_nulls = true;
        self.concat_null_yields_null = true;
        self.quoted_identifier = true;
        self.arithabort = true;
        self.arithignore = false;
        self.ansi_warnings = true;
        self.ansi_padding = true;
        self.ansi_null_dflt_on = true;
        self.cursor_close_on_commit = false;
        self.numeric_roundabort = false;
        self.parseonly = false;
        self.context_info = None;
        self.proc_stack.clear();
        self.error_origin_proc = None;
        self.last_catch_procedure = None;
        self.active_trigger_stack.clear();
        self.ownership_chain_schema = None;
        self.deadlock_priority = 0;
        self.in_ddl_trigger = false;
        self.ddl_trigger_rolled_back = false;
        self.instance.lock_manager.clear_session(self.session_id);
        self.last_input_sql.clear();
        self.runtime.write().trigger_stack.clear();
        self.sync_runtime_set_options();

        let cur = self.current_db();
        if !skip_tran && !cur.eq_ignore_ascii_case(&self.initial_db) {
            let (canonical, conn) = self
                .instance
                .open_database_connection(&self.initial_db, Arc::clone(&self.runtime))?;
            self.fast_stmts.clear();
            self.conn = conn;
            self.attach_scalar_udf_hook();
            self.trancount = 0;
            self.tx_sqlite_active = false;
            self.tx_staged_ops.clear();
            self.refresh_db_schema_handle(&canonical);
            return Ok(Some((cur, canonical)));
        }
        if !skip_tran {
            self.tx_sqlite_active = false;
            self.tx_staged_ops.clear();
            if self.tx_had_ddl {
                self.tx_had_ddl = false;
                let cur_db = self.current_db();
                self.instance.bump_db_schema_version(&cur_db);
                self.fast_stmts.clear();
                self.conn.flush_prepared_statement_cache();
                let ver = self.db_schema_ver.load(Ordering::Acquire);
                self.catalog_cache.clear(ver);
                self.local_plan_l1.clear();
            }
        }
        if !skip_tran {
            self.shrink_idle_memory();
        }
        self.maybe_sync_db_cache();
        Ok(None)
    }

    pub fn interrupt_handle(&self) -> (rusqlite::InterruptHandle, Arc<AtomicBool>) {
        self.cancel_flag.store(false, Ordering::Release);
        (self.conn.get_interrupt_handle(), Arc::clone(&self.cancel_flag))
    }

    pub fn execute_bulk_rows(
        &mut self,
        wire_col_names: &[String],
        rows: Vec<Vec<SqlValue>>,
    ) -> Result<u64, SqlError> {
        if !self.in_execute_batch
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
        let pending = self.pending_bulk.take().ok_or_else(|| {
            SqlError::internal("Received TDS BulkLoad packet without prior INSERT BULK statement.")
        })?;
        let tm = if pending.is_temp {
            self.temp_tables
                .get(&pending.table_name.to_ascii_lowercase())
                .cloned()
                .ok_or_else(|| SqlError::invalid_object(&pending.table_name))?
        } else {
            find_table(&self.conn, &pending.table_schema, &pending.table_name)?
                .ok_or_else(|| SqlError::invalid_object(&pending.table_name))?
        };

        let target_cols: Vec<String> = if !pending.columns.is_empty() {
            pending.columns
        } else if !wire_col_names.is_empty() {
            wire_col_names.to_vec()
        } else {
            tm.columns.iter().map(|c| c.name.clone()).collect()
        };

        let col_sql: Vec<String> = target_cols.iter().map(|c| sqlite_ident(c)).collect();
        let placeholders: Vec<String> = (1..=target_cols.len()).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "INSERT INTO {} ({}) VALUES ({})",
            sqlite_table_ref(&tm.physical_name),
            col_sql.join(", "),
            placeholders.join(", ")
        );

        let need_replay_sql = !pending.is_temp
            && !self.in_execute_batch
            && (!self.archiving_suppressed
                || (!self.replication_suppressed && self.instance.replication_hook().is_some()));
        let mut replay_chunks: Vec<String> = Vec::new();
        if need_replay_sql && !rows.is_empty() {
            let bracket_cols: Vec<String> = target_cols
                .iter()
                .map(|c| format!("[{}]", c.replace(']', "]]")))
                .collect();
            let header = format!(
                "INSERT INTO [{}].[{}] ({}) VALUES ",
                tm.schema_name.replace(']', "]]"),
                tm.table_name.replace(']', "]]"),
                bracket_cols.join(", ")
            );
            for chunk in rows.chunks(200) {
                let row_tuples: Vec<String> = chunk
                    .iter()
                    .map(|row| {
                        let vals: Vec<String> = row
                            .iter()
                            .take(target_cols.len())
                            .map(render_tsql_literal)
                            .collect();
                        format!("({})", vals.join(", "))
                    })
                    .collect();
                replay_chunks.push(format!("{header}{};", row_tuples.join(", ")));
            }
        }

        let started_tx = self.trancount == 0;
        if started_tx {
            retry_busy(|| self.conn.execute_batch("BEGIN IMMEDIATE"))
                .map_err(|e| self.map_sqlite_err(e))?;
        }

        let res = (|| -> Result<u64, SqlError> {
            let mut stmt = self.conn.prepare(&sql).map_err(|e| self.map_sqlite_err(e))?;
            let mut count = 0u64;
            for row in rows {
                let params: Vec<rusqlite::types::Value> = row
                    .iter()
                    .take(target_cols.len())
                    .map(sql_value_to_sqlite_param)
                    .collect();
                retry_busy(|| stmt.execute(rusqlite::params_from_iter(params.iter())))
                    .map_err(|e| self.map_sqlite_err(e))?;
                count += 1;
            }
            Ok(count)
        })();

        match res {
            Ok(count) => {
                if started_tx {
                    self.conn
                        .execute_batch("COMMIT")
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
                if need_replay_sql {
                    let db_now = self.current_db();
                    for chunk_sql in replay_chunks {
                        if self.trancount > 0 {
                            self.pending_wal_batches.push((db_now.clone(), chunk_sql));
                        } else {
                            self.publish_write(&db_now, &chunk_sql)?;
                        }
                    }
                }
                self.metrics
                    .bulk_rows_inserted
                    .fetch_add(count, Ordering::Relaxed);
                self.rowcount = count as i32;
                Ok(count)
            }
            Err(e) => {
                if started_tx {
                    let _ = self.conn.execute_batch("ROLLBACK");
                }
                Err(e)
            }
        }
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn map_err(&self, err: rusqlite::Error) -> SqlError {
        self.map_sqlite_err(err)
    }

    pub(crate) fn set_rowcount(&mut self, n: i32) {
        self.rowcount = n;
    }

    pub(crate) fn set_last_identity(&mut self, id: i64) {
        self.last_identity = Some(id);
    }

    pub(crate) fn run_bound_query_pub(
        &mut self,
        bound: &pockettsql_binder::BoundQuery,
    ) -> Result<ResultSet, SqlError> {
        self.run_bound_query(bound)
    }

    pub(crate) fn insert_rows_into_object(
        &self,
        dest: &ObjectName,
        into_cols: &[String],
        rows: &[Vec<SqlValue>],
    ) -> Result<(), SqlError> {
        let meta = self.resolve_user_table(dest)?;
        let target_cols: Vec<String> = if into_cols.is_empty() {
            meta.columns.iter().map(|c| c.name.clone()).collect()
        } else {
            into_cols.to_vec()
        };
        self.insert_rows_into_physical(&meta.physical_name, &target_cols, rows)
    }

    pub(crate) fn insert_rows_into_physical(
        &self,
        phys: &str,
        into_cols: &[String],
        rows: &[Vec<SqlValue>],
    ) -> Result<(), SqlError> {
        if rows.is_empty() || into_cols.is_empty() {
            return Ok(());
        }
        let target_sql = if phys.starts_with('"') {
            phys.to_string()
        } else {
            sqlite_ident(phys)
        };
        let cols_sql: Vec<String> = into_cols.iter().map(|c| sqlite_ident(c)).collect();
        let placeholders: Vec<String> = (1..=into_cols.len()).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "INSERT INTO {} ({}) VALUES ({})",
            target_sql,
            cols_sql.join(", "),
            placeholders.join(", ")
        );
        let mut stmt = self.conn.prepare(&sql).map_err(|e| self.map_sqlite_err(e))?;
        for row in rows {
            let params: Vec<rusqlite::types::Value> =
                row.iter().take(into_cols.len()).map(sql_value_to_sqlite_param).collect();
            stmt.execute(rusqlite::params_from_iter(params.iter()))
                .map_err(|e| self.map_sqlite_err(e))?;
        }
        Ok(())
    }

    pub(crate) fn resolve_synonym_obj(&self, obj: &ObjectName) -> Result<Option<ObjectName>, SqlError> {
        let mut cur = obj.clone();
        let mut resolved = false;
        for _ in 0..4 {
            let tbl = cur.table_name();
            if cur.db_name().is_some() || tbl.starts_with('#') || tbl.starts_with('@') {
                break;
            }
            let schema = cur.schema_name().unwrap_or("dbo");
            let next_str = match find_synonym(&self.conn, schema, tbl)? {
                Some(s) => Some(s),
                None if cur.schema_name().is_none() && !schema.eq_ignore_ascii_case("dbo") => {
                    find_synonym(&self.conn, "dbo", tbl)?
                }
                None => None,
            };
            let Some(ts) = next_str else {
                break;
            };
            let parts: Vec<String> = ts
                .split('.')
                .map(|p| p.trim().trim_matches(|c| c == '[' || c == ']').to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                break;
            }
            cur = ObjectName { parts };
            resolved = true;
        }
        Ok(if resolved { Some(cur) } else { None })
    }

    pub(crate) fn resolve_user_table(&self, obj: &ObjectName) -> Result<TableMeta, SqlError> {
        let syn_storage;
        let obj = match self.resolve_synonym_obj(obj)? {
            Some(s) => {
                syn_storage = s;
                &syn_storage
            }
            None => obj,
        };
        let tbl = obj.table_name();
        if obj.parts.len() == 1
            && (tbl.starts_with('#') || tbl.starts_with('@'))
            && let Some(tm) = self.temp_tables.get(&tbl.to_ascii_lowercase())
        {
            return Ok(tm.clone());
        }
        let schema = obj.schema_name().unwrap_or("dbo");
        if let Some(tm) = find_table(&self.conn, schema, tbl)? {
            return Ok(tm);
        }
        if obj.schema_name().is_none()
            && let Some(tm) = find_table(&self.conn, "dbo", tbl)?
        {
            return Ok(tm);
        }
        Err(SqlError::invalid_object(&obj.display()))
    }

    pub fn current_db(&self) -> String {
        self.current_db_cached.clone()
    }

    pub fn trancount(&self) -> i32 {
        self.trancount
    }

    /// Return whether `SET NOCOUNT ON` is currently active on this session.
    pub fn is_nocount(&self) -> bool {
        self.nocount
    }

    pub fn begin_tx(&mut self) -> Result<(), SqlError> {
        if self.trancount == 0 {
            self.runtime.write().current_tx_id = self.instance.allocate_tx_id();
            let db_now = self.current_db();
            if self.isolation_level == IsolationLevel::Snapshot {
                let (allow_snap, _) = self.instance.snapshot_manager.db_flags(&db_now);
                if !allow_snap {
                    return Err(SqlError::new(
                        3952,
                        16,
                        1,
                        format!(
                            "Snapshot isolation transaction failed accessing database '{db_now}' because snapshot isolation is not allowed in this database. Use ALTER DATABASE to allow snapshot isolation."
                        ),
                    ));
                }
                self.tx_snapshot_ver = Some(self.instance.snapshot_manager.begin_snapshot(&db_now));
            } else {
                let (_, rcsi) = self.instance.snapshot_manager.db_flags(&db_now);
                if self.isolation_level == IsolationLevel::ReadCommitted && rcsi {
                    self.tx_snapshot_ver = Some(self.instance.snapshot_manager.begin_snapshot(&db_now));
                } else {
                    self.tx_snapshot_ver = None;
                }
            }
            self.tx_has_writes = false;
            self.tx_touched_rows.clear();
            self.tx_staged_ops.clear();
            if matches!(
                self.isolation_level,
                IsolationLevel::Snapshot | IsolationLevel::RepeatableRead | IsolationLevel::Serializable
            ) {
                retry_busy(|| self.conn.execute_batch("BEGIN DEFERRED"))
                    .map_err(|e| self.map_sqlite_err(e))?;
                self.tx_sqlite_active = true;
            } else {
                self.tx_sqlite_active = false;
            }
        } else if self.tx_sqlite_active {
            self.conn
                .execute_batch(&format!("SAVEPOINT sp_{}", self.trancount))
                .map_err(|e| self.map_sqlite_err(e))?;
        } else {
            self.tx_staged_ops
                .push(StagedTxOp::Savepoint(format!("sp_{}", self.trancount)));
        }
        self.trancount += 1;
        Ok(())
    }

    pub fn commit_tx(&mut self) -> Result<(), SqlError> {
        if self.trancount <= 0 {
            return Err(SqlError::new(
                3902,
                16,
                1,
                "The COMMIT TRANSACTION request has no corresponding BEGIN TRANSACTION.",
            ));
        }
        if self.xact_uncommittable {
            return Err(SqlError::new(
                3930,
                16,
                1,
                "The current transaction cannot be committed and cannot support operations that write to the log file. Roll back the transaction.",
            ));
        }
        self.trancount -= 1;
        if self.trancount == 0 {
            if !self.tx_sqlite_active
                && !self.tx_staged_ops.is_empty()
                && let Err(e) = self.materialize_tx_to_sqlite()
            {
                self.trancount += 1;
                return Err(e);
            }
            if self.tx_sqlite_active {
                retry_busy_cancellable(&self.cancel_flag, || self.conn.execute_batch("COMMIT"))
                    .map_err(|e| self.map_sqlite_err(e))?;
                self.tx_sqlite_active = false;
                let _ = self.conn.execute_batch("PRAGMA foreign_keys = ON;");
            }
            if self.tx_has_writes || !self.tx_touched_rows.is_empty() {
                let db_now = self.current_db();
                self.instance
                    .snapshot_manager
                    .record_commit(&db_now, &self.tx_touched_rows);
            }
            self.tx_has_writes = false;
            self.tx_touched_rows.clear();
            self.tx_staged_ops.clear();
            self.tx_snapshot_ver = None;
            self.outer_tx_name = None;
            self.instance
                .app_locks
                .release_all_for_owner(LockOwner::Transaction(self.session_id));
            self.instance.lock_manager.release_all(self.session_id);
            if self.tx_had_ddl {
                self.tx_had_ddl = false;
                let db_now = self.current_db();
                self.instance.bump_db_schema_version(&db_now);
                self.fast_stmts.clear();
                self.conn.flush_prepared_statement_cache();
                let ver = self.db_schema_ver.load(Ordering::Acquire);
                self.catalog_cache.clear(ver);
                self.local_plan_l1.clear();
            }
            if !self.pending_wal_batches.is_empty() {
                let mut pending = std::mem::take(&mut self.pending_wal_batches);
                pending.push((self.current_db(), "COMMIT TRANSACTION;".to_string()));
                for (db, q) in pending {
                    self.publish_write(&db, &q)?;
                }
            }
        } else if self.tx_sqlite_active {
            self.conn
                .execute_batch(&format!("RELEASE SAVEPOINT sp_{}", self.trancount))
                .map_err(|e| self.map_sqlite_err(e))?;
        } else {
            let sp_name = format!("sp_{}", self.trancount);
            if let Some(pos) = self
                .tx_staged_ops
                .iter()
                .rposition(|op| matches!(op, StagedTxOp::Savepoint(s) if s.eq_ignore_ascii_case(&sp_name)))
            {
                self.tx_staged_ops.remove(pos);
            }
        }
        Ok(())
    }

    pub fn save_tx(&mut self, name: &str) -> Result<(), SqlError> {
        if self.trancount <= 0 {
            return Err(SqlError::new(
                628,
                16,
                0,
                "Cannot issue SAVE TRANSACTION when there is no active transaction.",
            ));
        }
        if !self.tx_sqlite_active {
            self.tx_staged_ops.push(StagedTxOp::Savepoint(name.to_string()));
        } else {
            self.conn
                .execute_batch(&format!("SAVEPOINT \"{}\"", name.replace('"', "\"\"")))
                .map_err(|e| self.map_sqlite_err(e))?;
        }
        Ok(())
    }

    pub(crate) fn sync_runtime_user(&self) {
        let cur = self.current_user_name().to_string();
        self.runtime.write().current_user_name = cur;
    }

    pub fn rollback_tx(&mut self, savepoint: Option<&str>) -> Result<(), SqlError> {
        if self.trancount <= 0 {
            return Err(SqlError::new(
                3903,
                16,
                1,
                "The ROLLBACK TRANSACTION request has no corresponding BEGIN TRANSACTION.",
            ));
        }
        if let Some(sp) = savepoint {
            if self.tx_sqlite_active {
                let tv_snap = self.snapshot_table_vars();
                let escaped = sp.replace('"', "\"\"");
                match self
                    .conn
                    .execute_batch(&format!("ROLLBACK TO SAVEPOINT \"{escaped}\""))
                {
                    Ok(()) => {
                        self.restore_table_vars(tv_snap);
                        self.prune_rolled_back_temp_tables();
                        return Ok(());
                    }
                    Err(e) if e.to_string().to_ascii_lowercase().contains("no such savepoint") => {
                        if self
                            .outer_tx_name
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(sp))
                        {
                            return self.rollback_tx(None);
                        }
                        return Err(SqlError::new(
                            6401,
                            16,
                            1,
                            format!("Cannot roll back {sp}. No transaction or savepoint of that name was found."),
                        ));
                    }
                    Err(e) => return Err(self.map_sqlite_err(e)),
                }
            } else if let Some(idx) = self
                .tx_staged_ops
                .iter()
                .rposition(|op| matches!(op, StagedTxOp::Savepoint(s) if s.eq_ignore_ascii_case(sp)))
            {
                self.tx_staged_ops.truncate(idx + 1);
                return Ok(());
            } else if self
                .outer_tx_name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(sp))
            {
                return self.rollback_tx(None);
            } else {
                return Err(SqlError::new(
                    6401,
                    16,
                    1,
                    format!("Cannot roll back {sp}. No transaction or savepoint of that name was found."),
                ));
            }
        }
        if self.tx_sqlite_active {
            let tv_snap = self.snapshot_table_vars();
            let _ = self.conn.execute_batch("ROLLBACK");
            self.tx_sqlite_active = false;
            let _ = self.conn.execute_batch("PRAGMA foreign_keys = ON;");
            self.restore_table_vars(tv_snap);
            self.prune_rolled_back_temp_tables();
        }
        self.trancount = 0;
        self.outer_tx_name = None;
        self.xact_uncommittable = false;
        self.tx_has_writes = false;
        self.tx_touched_rows.clear();
        self.tx_staged_ops.clear();
        self.tx_snapshot_ver = None;
        self.pending_wal_batches.clear();
        if self.tx_had_ddl {
            self.tx_had_ddl = false;
            let db_now = self.current_db();
            self.instance.bump_db_schema_version(&db_now);
            self.fast_stmts.clear();
            self.conn.flush_prepared_statement_cache();
            let ver = self.db_schema_ver.load(Ordering::Acquire);
            self.catalog_cache.clear(ver);
            self.local_plan_l1.clear();
        }
        self.instance
            .app_locks
            .release_all_for_owner(LockOwner::Transaction(self.session_id));
        self.instance.lock_manager.release_all(self.session_id);
        Ok(())
    }

    fn publish_write(&self, db: &str, sql: &str) -> Result<(), SqlError> {
        if !self.archiving_suppressed {
            self.instance.wal_archiver().append(db, sql)?;
        }
        if !self.replication_suppressed
            && let Some(hook) = self.instance.replication_hook()
        {
            hook.replicate_write(db, sql)?;
        }
        Ok(())
    }

    pub fn execute_batch(&mut self, sql: &str) -> Result<Vec<ExecOutput>, SqlError> {
        let (outputs, fatal_err) = self.execute_batch_core(sql);
        if let Some(err) = fatal_err {
            return Err(err);
        }
        finalize_outputs_or_error(outputs)
    }

    pub fn execute_batch_stream(&mut self, sql: &str) -> Vec<ExecOutput> {
        self.execute_batch_core(sql).0
    }

    fn execute_batch_core(&mut self, sql: &str) -> (Vec<ExecOutput>, Option<SqlError>) {
        let started = std::time::Instant::now();
        self.cancel_flag.store(false, Ordering::Release);
        self.metrics.inc_queries_for_session(self.session_id);
        self.maybe_sync_db_cache();
        self.last_input_sql.clear();
        self.last_input_sql.push_str(sql);
        let parsed = match self.parse_cached(sql) {
            Ok(b) => b,
            Err(e) => {
                self.last_error = e.number;
                // Parse/compile errors do NOT honor SET XACT_ABORT ON in SQL Server
                self.metrics.record_error(e.number);
                self.metrics
                    .record_query_duration_for_session(self.session_id, started.elapsed().as_micros() as u64);
                return (vec![ExecOutput::Error(e.clone())], Some(e));
            }
        };
        let batches = &parsed.batches;
        let has_write = parsed.has_write;
        if has_write
            && !self.replication_suppressed
            && let Some(hook) = self.instance.replication_hook()
            && !hook.is_leader()
        {
            let err = SqlError::new(
                3906,
                16,
                1,
                format!(
                    "Failed to update database \"{}\" because the database is read-only.",
                    self.current_db()
                ),
            );
            self.metrics.record_error(err.number);
            return (vec![ExecOutput::Error(err.clone())], Some(err));
        }
        let mentions_query_store = contains_ascii_ignore_case(sql, "query_store");
        if mentions_query_store && !parsed.has_ddl {
            let _ = self.flush_query_store_for_current_db();
        }
        let db_at_start = self.current_db();
        let prev_in_batch = self.in_execute_batch;
        self.in_execute_batch = true;
        let mut outputs = Vec::new();
        for batch in batches.iter() {
            let mut batch_vars = HashMap::new();
            std::mem::swap(&mut self.vars, &mut batch_vars);
            self.hoist_declares(&batch.statements);
            let res = self.exec_stmt_list(&batch.statements, &mut outputs);
            self.cleanup_table_vars();
            self.vars = batch_vars;
            match res {
                Ok(FlowSignal::Goto(label)) => {
                    self.in_execute_batch = prev_in_batch;
                    let err = SqlError::new(
                        133,
                        15,
                        1,
                        format!(
                            "A GOTO statement references the label '{label}' but the label has not been declared."
                        ),
                    );
                    self.metrics.record_error(err.number);
                    self.metrics
                        .record_query_duration_for_session(self.session_id, started.elapsed().as_micros() as u64);
                    outputs.push(ExecOutput::Error(err.clone()));
                    return (outputs, Some(err));
                }
                Ok(FlowSignal::Return(_)) | Ok(_) => {}
                Err(e) => {
                    self.in_execute_batch = prev_in_batch;
                    self.last_error = e.number;
                    if self.xact_abort && self.trancount > 0 {
                        let _ = self.rollback_tx(None);
                    }
                    self.metrics.record_error(e.number);
                    self.metrics
                        .record_query_duration_for_session(self.session_id, started.elapsed().as_micros() as u64);
                    outputs.push(ExecOutput::Error(e.clone()));
                    return (outputs, Some(e));
                }
            }
        }
        self.in_execute_batch = prev_in_batch;
        if has_write {
            if self.trancount > 0 {
                if !self.archiving_suppressed || !self.replication_suppressed {
                    self.pending_wal_batches.push((db_at_start.clone(), sql.to_string()));
                }
            } else if let Err(e) = self.publish_write(&db_at_start, sql) {
                outputs.push(ExecOutput::Error(e.clone()));
                return (outputs, Some(e));
            }
        }
        let elapsed_us = started.elapsed().as_micros() as u64;
        if self.stats_time
            && !batches.iter().all(|b| {
                b.statements
                    .iter()
                    .all(|s| matches!(s, Stmt::SetOption(_) | Stmt::NoOp))
            })
        {
            let elapsed_ms = elapsed_us / 1000;
            outputs.push(ExecOutput::Message(format!(
                "SQL Server Execution Times:\n   CPU time = {elapsed_ms} ms,  elapsed time = {elapsed_ms} ms."
            )));
        }
        if !self.showplan_text
            && !self.showplan_xml
            && !self.showplan_all
            && !self.noexec
            && !self.parseonly
            && self.trancount == 0
            && !self.replication_suppressed
            && !mentions_query_store
            && !contains_ascii_ignore_case(sql, "__sys_")
            && batches.iter().any(|b| {
                b.statements.iter().any(|s| {
                    matches!(
                        s,
                        Stmt::Select(_) | Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_)
                    )
                })
            })
        {
            let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
            self.query_store.record_fast(sql, elapsed_us, now_ms);
        }
        if self
            .metrics
            .record_query_duration_for_session(self.session_id, elapsed_us)
        {
            tracing::warn!(
                spid = self.session_id,
                elapsed_ms = elapsed_us / 1000,
                sql_prefix = %sql.chars().take(160).collect::<String>(),
                "Slow SQL batch"
            );
        }
        (outputs, None)
    }

    pub fn execute_rpc(&mut self, call: RpcCall) -> Result<Vec<ExecOutput>, SqlError> {
        let mut outputs = Vec::new();
        self.execute_rpc_into(call, &mut outputs)?;
        finalize_outputs_or_error(outputs)
    }

    fn execute_rpc_into(
        &mut self,
        call: RpcCall,
        out_vec: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let started = std::time::Instant::now();
        self.cancel_flag.store(false, Ordering::Release);
        self.metrics.inc_queries_for_session(self.session_id);
        self.maybe_sync_db_cache();
        self.last_input_sql.clear();
        self.last_input_sql.push_str(&call.proc_name);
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
                        if (sch == "SYS" || sch == "DBO")
                            && (proc.starts_with("SP_") || proc.starts_with("XP_")) =>
                    {
                        proc.clone()
                    }
                    _ => call.proc_name.to_ascii_uppercase(),
                }
            }
        };

        let mut outputs = Vec::new();
        let rpc_res: Result<(), SqlError> = (|| {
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
                    self.run_sp_execute(&call.params, &mut outputs)?;
                }
                "SP_PREPEXEC" | "DBO.SP_PREPEXEC" => {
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
                "SP_GETAPPLOCK" | "DBO.SP_GETAPPLOCK" => {
                    let rc = self.run_sp_getapplock(&call.params)?;
                    outputs.push(ExecOutput::ReturnValue {
                        name: "RETURN_VALUE".into(),
                        sql_type: SqlType::Int,
                        value: SqlValue::Int(rc),
                    });
                }
                "SP_RELEASEAPPLOCK" | "DBO.SP_RELEASEAPPLOCK" => {
                    let rc = self.run_sp_releaseapplock(&call.params)?;
                    outputs.push(ExecOutput::ReturnValue {
                        name: "RETURN_VALUE".into(),
                        sql_type: SqlType::Int,
                        value: SqlValue::Int(rc),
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
                    self.run_sp_rename(&call.params)?;
                    self.invalidate_db_schema();
                }
                "SP_ADDTYPE" | "DBO.SP_ADDTYPE" | "SYS.SP_ADDTYPE" => {
                    let tname_raw = find_param(&call.params, "typename", 0)
                        .ok_or_else(|| SqlError::syntax("sp_addtype requires @typename.", 1))?
                        .value
                        .to_display_string();
                    let phystype = find_param(&call.params, "phystype", 1)
                        .ok_or_else(|| SqlError::syntax("sp_addtype requires @phystype.", 1))?
                        .value
                        .to_display_string();
                    let nulltype = find_param(&call.params, "nulltype", 2)
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_else(|| "NULL".into());
                    let nullable = !nulltype.trim().eq_ignore_ascii_case("NOT NULL")
                        && !nulltype.trim().eq_ignore_ascii_case("NONULL");
                    let parsed = parse_batch(&format!("DECLARE @_x {phystype};"))?;
                    let base_ty = match parsed.statements.first() {
                        Some(Stmt::Declare(decls)) => decls[0].sql_type.clone(),
                        _ => return Err(SqlError::syntax(format!("Invalid @phystype '{phystype}'."), 1)),
                    };
                    let (sc, tn) = split_two_part_name(&tname_raw);
                    create_alias_type(&self.conn, sc.unwrap_or("dbo"), tn, &base_ty, nullable)?;
                    self.invalidate_db_schema();
                }
                "SP_DROPTYPE" | "DBO.SP_DROPTYPE" | "SYS.SP_DROPTYPE" => {
                    let tname_raw = find_param(&call.params, "typename", 0)
                        .ok_or_else(|| SqlError::syntax("sp_droptype requires @typename.", 1))?
                        .value
                        .to_display_string();
                    let (sc, tn) = split_two_part_name(&tname_raw);
                    let schema = sc.unwrap_or("dbo");
                    if !drop_alias_type(&self.conn, schema, tn)? {
                        return Err(SqlError::invalid_object(&tname_raw));
                    }
                    self.invalidate_db_schema();
                }
                "SP_HELP" | "DBO.SP_HELP" | "SYS.SP_HELP" => {
                    self.run_sp_help(&call.params, &mut outputs)?;
                }
                "SP_HELPTEXT" | "DBO.SP_HELPTEXT" | "SYS.SP_HELPTEXT" => {
                    self.run_sp_helptext(&call.params, &mut outputs)?;
                }
                "SP_ADDROLEMEMBER" | "DBO.SP_ADDROLEMEMBER" | "SYS.SP_ADDROLEMEMBER" => {
                    crate::security::check_security_admin(
                        &self.conn,
                        self.current_user_name(),
                        self.is_current_principal_sysadmin(),
                    )?;
                    let role = find_param(&call.params, "rolename", 0)
                        .ok_or_else(|| SqlError::syntax("sp_addrolemember requires @rolename.", 1))?
                        .value
                        .to_display_string();
                    let member = find_param(&call.params, "membername", 1)
                        .ok_or_else(|| SqlError::syntax("sp_addrolemember requires @membername.", 1))?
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
                        .ok_or_else(|| SqlError::syntax("sp_droprolemember requires @rolename.", 1))?
                        .value
                        .to_display_string();
                    let member = find_param(&call.params, "membername", 1)
                        .ok_or_else(|| SqlError::syntax("sp_droprolemember requires @membername.", 1))?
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
                        .ok_or_else(|| SqlError::syntax("sp_addsrvrolemember requires @loginame.", 1))?
                        .value
                        .to_display_string();
                    let role = find_param(&call.params, "rolename", 1)
                        .ok_or_else(|| SqlError::syntax("sp_addsrvrolemember requires @rolename.", 1))?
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
                        .ok_or_else(|| SqlError::syntax("sp_dropsrvrolemember requires @loginame.", 1))?
                        .value
                        .to_display_string();
                    let role = find_param(&call.params, "rolename", 1)
                        .ok_or_else(|| SqlError::syntax("sp_dropsrvrolemember requires @rolename.", 1))?
                        .value
                        .to_display_string();
                    self.instance.alter_server_role_member(&role, false, &member)?;
                    self.sync_server_principals_runtime();
                }
                "SP_TABLES" | "DBO.SP_TABLES" | "SYS.SP_TABLES" => {
                    self.run_sp_tables(&call.params, &mut outputs)?;
                }
                "SP_COLUMNS" | "DBO.SP_COLUMNS" | "SYS.SP_COLUMNS" => {
                    self.run_sp_columns(&call.params, &mut outputs)?;
                }
                "SP_PKEYS" | "DBO.SP_PKEYS" | "SYS.SP_PKEYS" => {
                    self.run_sp_pkeys(&call.params, &mut outputs)?;
                }
                "SP_FKEYS" | "DBO.SP_FKEYS" | "SYS.SP_FKEYS" => {
                    self.run_sp_fkeys(&call.params, &mut outputs)?;
                }
                "SP_DATATYPE_INFO" | "DBO.SP_DATATYPE_INFO" | "SYS.SP_DATATYPE_INFO" => {
                    self.run_sp_datatype_info(&call.params, &mut outputs)?;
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
                "SP_HELPINDEX" | "DBO.SP_HELPINDEX" | "SYS.SP_HELPINDEX" => {
                    self.run_sp_helpindex(&call.params, &mut outputs)?;
                }
                "SP_HELPCONSTRAINT" | "DBO.SP_HELPCONSTRAINT" | "SYS.SP_HELPCONSTRAINT" => {
                    self.run_sp_helpconstraint(&call.params, &mut outputs)?;
                }
                "SP_HELPFILE" | "DBO.SP_HELPFILE" | "SYS.SP_HELPFILE" => {
                    self.run_sp_helpfile(&call.params, &mut outputs)?;
                }
                "SP_DATABASES" | "DBO.SP_DATABASES" | "SYS.SP_DATABASES" => {
                    self.run_sp_databases(&call.params, &mut outputs)?;
                }
                "SP_COLUMNS_100" | "DBO.SP_COLUMNS_100" | "SYS.SP_COLUMNS_100" => {
                    self.run_sp_columns(&call.params, &mut outputs)?;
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
                        .ok_or_else(|| SqlError::syntax("sp_adduser requires @loginame.", 1))?
                        .value
                        .to_display_string();
                    let name_in_db = find_param(&call.params, "name_in_db", 1)
                        .filter(|p| !p.value.is_null())
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_else(|| login.clone());
                    let grp = find_param(&call.params, "grpname", 2)
                        .filter(|p| !p.value.is_null())
                        .map(|p| p.value.to_display_string());
                    crate::security::exec_create_user(&self.conn, &name_in_db, Some(&login))?;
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
                        .ok_or_else(|| SqlError::syntax("sp_dropuser requires @name_in_db.", 1))?
                        .value
                        .to_display_string();
                    crate::security::exec_drop_user(&self.conn, &uname, false)?;
                }
                "SP_ADDROLE" | "DBO.SP_ADDROLE" | "SYS.SP_ADDROLE" => {
                    crate::security::check_security_admin(
                        &self.conn,
                        self.current_user_name(),
                        self.is_current_principal_sysadmin(),
                    )?;
                    let role = find_param(&call.params, "rolename", 0)
                        .ok_or_else(|| SqlError::syntax("sp_addrole requires @rolename.", 1))?
                        .value
                        .to_display_string();
                    crate::security::exec_create_role(&self.conn, &role)?;
                }
                "SP_DROPROLE" | "DBO.SP_DROPROLE" | "SYS.SP_DROPROLE" => {
                    crate::security::check_security_admin(
                        &self.conn,
                        self.current_user_name(),
                        self.is_current_principal_sysadmin(),
                    )?;
                    let role = find_param(&call.params, "rolename", 0)
                        .ok_or_else(|| SqlError::syntax("sp_droprole requires @rolename.", 1))?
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
                        .ok_or_else(|| SqlError::syntax("sp_defaultdb requires @loginame.", 1))?
                        .value
                        .to_display_string();
                    let db = find_param(&call.params, "defdb", 1)
                        .ok_or_else(|| SqlError::syntax("sp_defaultdb requires @defdb.", 1))?
                        .value
                        .to_display_string();
                    self.instance.set_login_default_db(&login, &db)?;
                }
                "SP_PASSWORD" | "DBO.SP_PASSWORD" | "SYS.SP_PASSWORD" => {
                    let old_pw = find_param(&call.params, "old", 0)
                        .filter(|p| !p.value.is_null())
                        .map(|p| p.value.to_display_string());
                    let new_pw = find_param(&call.params, "new", 1)
                        .ok_or_else(|| SqlError::syntax("sp_password requires @new.", 1))?
                        .value
                        .to_display_string();
                    let target = find_param(&call.params, "loginame", 2)
                        .filter(|p| !p.value.is_null())
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_else(|| self.runtime.read().login_name.clone());
                    let cur_login = self.runtime.read().login_name.clone();
                    if !self.is_current_principal_sysadmin() {
                        if !target.eq_ignore_ascii_case(&cur_login) {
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
                        .ok_or_else(|| SqlError::syntax("sp_addmessage requires @msgnum.", 1))?
                        as i32;
                    let severity = find_param(&call.params, "severity", 1)
                        .and_then(|p| p.value.as_i64().ok().flatten())
                        .unwrap_or(16) as i32;
                    let msgtext = find_param(&call.params, "msgtext", 2)
                        .ok_or_else(|| SqlError::syntax("sp_addmessage requires @msgtext.", 1))?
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
                        .ok_or_else(|| SqlError::syntax("sp_dropmessage requires @msgnum.", 1))?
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
                    self.run_sp_who(&call.params, false, &mut outputs)?;
                }
                "SP_WHO2" | "DBO.SP_WHO2" | "SYS.SP_WHO2" => {
                    self.run_sp_who(&call.params, true, &mut outputs)?;
                }
                "SP_ADDEXTENDEDPROPERTY" | "DBO.SP_ADDEXTENDEDPROPERTY" | "SYS.SP_ADDEXTENDEDPROPERTY" => {
                    self.run_sp_extendedproperty(&call.params, "ADD")?;
                }
                "SP_UPDATEEXTENDEDPROPERTY" | "DBO.SP_UPDATEEXTENDEDPROPERTY" | "SYS.SP_UPDATEEXTENDEDPROPERTY" => {
                    self.run_sp_extendedproperty(&call.params, "UPDATE")?;
                }
                "SP_DROPEXTENDEDPROPERTY" | "DBO.SP_DROPEXTENDEDPROPERTY" | "SYS.SP_DROPEXTENDEDPROPERTY" => {
                    self.run_sp_extendedproperty(&call.params, "DROP")?;
                }
                "SP_REFRESHVIEW" | "DBO.SP_REFRESHVIEW" | "SYS.SP_REFRESHVIEW" => {
                    self.run_sp_refreshview(&call.params)?;
                }
                "SP_ADDLINKEDSERVER"
                | "DBO.SP_ADDLINKEDSERVER"
                | "SYS.SP_ADDLINKEDSERVER" => {
                    let srv = find_param(&call.params, "server", 0)
                        .ok_or_else(|| SqlError::syntax("sp_addlinkedserver requires @server.", 1))?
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
                        .ok_or_else(|| SqlError::syntax("sp_addlinkedsrvlogin requires @rmtsrvname.", 1))?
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
                        .ok_or_else(|| SqlError::syntax("sp_dropserver requires @server.", 1))?
                        .value
                        .to_display_string();
                    self.instance.drop_linked_server(&srv)?;
                    let _ = self.instance.sync_connection_servers_cache(&self.conn);
                    self.invalidate_db_schema();
                }
                "SP_RECOMPILE" | "DBO.SP_RECOMPILE" | "SYS.SP_RECOMPILE" => {
                    self.run_sp_recompile(&call.params, &mut outputs)?;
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
                "SP_CDC_ENABLE_DB" | "SYS.SP_CDC_ENABLE_DB" | "DBO.SP_CDC_ENABLE_DB" => {
                    pockettsql_catalog::cdc_enable_db(&self.conn)?;
                    self.invalidate_db_schema();
                }
                "SP_CDC_DISABLE_DB" | "SYS.SP_CDC_DISABLE_DB" | "DBO.SP_CDC_DISABLE_DB" => {
                    pockettsql_catalog::cdc_disable_db(&self.conn)?;
                    self.invalidate_db_schema();
                }
                "SP_CDC_SCAN" | "SYS.SP_CDC_SCAN" | "DBO.SP_CDC_SCAN" => {}
                "SP_CDC_ENABLE_TABLE"
                | "SYS.SP_CDC_ENABLE_TABLE"
                | "DBO.SP_CDC_ENABLE_TABLE" => {
                    let schema = find_param(&call.params, "source_schema", 0)
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_else(|| "dbo".into());
                    let table = find_param(&call.params, "source_name", 1)
                        .ok_or_else(|| SqlError::syntax("sp_cdc_enable_table requires @source_name.", 1))?
                        .value
                        .to_display_string();
                    let role = find_param(&call.params, "role_name", 2)
                        .map(|p| {
                            if p.value.is_null() {
                                String::new()
                            } else {
                                p.value.to_display_string()
                            }
                        })
                        .unwrap_or_default();
                    let capture_instance = find_param(&call.params, "capture_instance", 3)
                        .and_then(|p| {
                            if p.value.is_null() {
                                None
                            } else {
                                Some(p.value.to_display_string())
                            }
                        });
                    let supports_net_changes = find_param(&call.params, "supports_net_changes", 4)
                        .and_then(|p| p.value.as_i64().ok().flatten())
                        .map(|v| v != 0)
                        .unwrap_or(false);
                    pockettsql_catalog::cdc_enable_table(
                        &self.conn,
                        &schema,
                        &table,
                        &role,
                        capture_instance.as_deref(),
                        supports_net_changes,
                    )?;
                    self.invalidate_db_schema();
                }
                "SP_CDC_DISABLE_TABLE"
                | "SYS.SP_CDC_DISABLE_TABLE"
                | "DBO.SP_CDC_DISABLE_TABLE" => {
                    let schema = find_param(&call.params, "source_schema", 0)
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_else(|| "dbo".into());
                    let table = find_param(&call.params, "source_name", 1)
                        .ok_or_else(|| SqlError::syntax("sp_cdc_disable_table requires @source_name.", 1))?
                        .value
                        .to_display_string();
                    let ci = find_param(&call.params, "capture_instance", 2)
                        .map(|p| p.value.to_display_string())
                        .unwrap_or_else(|| format!("{schema}_{table}"));
                    pockettsql_catalog::cdc_disable_table(&self.conn, &schema, &table, &ci)?;
                    self.invalidate_db_schema();
                }
                "SP_CDC_CHANGE_JOB"
                | "SYS.SP_CDC_CHANGE_JOB"
                | "DBO.SP_CDC_CHANGE_JOB" => {
                    if let Some(ret_mins) = find_param(&call.params, "retention", 1)
                        .and_then(|p| p.value.as_i64().ok().flatten())
                    {
                        pockettsql_catalog::cdc_set_retention_minutes(&self.conn, ret_mins)?;
                    }
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    let _ = pockettsql_catalog::prune_expired_retention(&self.conn, now_ms);
                }
                "SP_CDC_CLEANUP_CHANGE_TABLE"
                | "SYS.SP_CDC_CLEANUP_CHANGE_TABLE"
                | "DBO.SP_CDC_CLEANUP_CHANGE_TABLE" => {
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    let _ = pockettsql_catalog::prune_expired_retention(&self.conn, now_ms)?;
                }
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
                _other => {
                    let (schema_opt, proc_name) = split_two_part_name(&call.proc_name);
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
                        if !self.is_current_principal_sysadmin() {
                            crate::security::check_object_permission_with_chain(
                                &self.conn,
                                &db_now,
                                self.current_user_name(),
                                m.object_id,
                                "EXECUTE",
                                self.ownership_chain_schema.as_deref(),
                            )?;
                        }
                        self.run_user_procedure(&m.definition, &call.params, m.object_id, &mut outputs)?;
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
                                self.ownership_chain_schema.as_deref(),
                            )?;
                        }
                        self.exec_scalar_udf_as_proc(
                            &fn_mod.definition,
                            fn_mod.object_id,
                            &call.params,
                            &mut outputs,
                        )?;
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
            .metrics
            .record_query_duration_for_session(self.session_id, elapsed_us)
        {
            tracing::warn!(
                spid = self.session_id,
                elapsed_ms = elapsed_us / 1000,
                rpc = %name_upper,
                "Slow RPC execution"
            );
        }
        out_vec.extend(outputs);
        if let Err(e) = rpc_res {
            self.metrics.record_error(e.number);
            return Err(e);
        }
        Ok(())
    }

    /// T-SQL variables have batch/routine scope, not block scope: a `DECLARE @x`
    /// inside an unexecuted `IF`/`ELSE`/`WHILE`/`TRY` branch still defines `@x`
    /// with value `NULL` across the batch/module (without overwriting parameters).
    fn hoist_declares(&mut self, stmts: &[Stmt]) {
        for s in stmts {
            match s {
                Stmt::Declare(decls) => {
                    for d in decls {
                        if let Some(tt_obj) = &d.table_type {
                            if let Some(base_ty) = resolve_alias_obj_on_conn(&self.conn, tt_obj).ok().flatten() {
                                self.vars
                                    .entry(d.name.to_ascii_lowercase())
                                    .or_insert_with(|| (base_ty, SqlValue::Null));
                            }
                        } else {
                            let base_ty = resolve_sql_type_alias(&self.conn, &d.sql_type)
                                .map(|(t, _)| t)
                                .unwrap_or_else(|_| d.sql_type.clone());
                            self.vars
                                .entry(d.name.to_ascii_lowercase())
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
                    self.hoist_declares(std::slice::from_ref(then_branch.as_ref()));
                    if let Some(eb) = else_branch {
                        self.hoist_declares(std::slice::from_ref(eb.as_ref()));
                    }
                }
                Stmt::While { body, .. } => {
                    self.hoist_declares(std::slice::from_ref(body.as_ref()));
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

    fn exec_stmt_list(
        &mut self,
        stmts: &[Stmt],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        let mut pc = 0usize;
        while pc < stmts.len() {
            let cur_stmt = &stmts[pc];
            let sig = match self.exec_stmt(cur_stmt, outputs) {
                Ok(s) => s,
                Err(e) => {
                    self.last_error = e.number;
                    self.metrics.record_error(e.number);
                    if self.try_depth == 0
                        && !self.xact_abort
                        && is_statement_terminating_error(e.number)
                    {
                        outputs.push(ExecOutput::Error(e));
                        pc += 1;
                        continue;
                    }
                    return Err(e);
                }
            };
            if !matches!(
                cur_stmt,
                Stmt::Declare(_)
                    | Stmt::DeclareTable { .. }
                    | Stmt::NoOp
                    | Stmt::Label(_)
                    | Stmt::If { .. }
                    | Stmt::While { .. }
                    | Stmt::BeginEnd(_)
                    | Stmt::TryCatch { .. }
            ) {
                self.last_error = 0;
            }
            match sig {
                FlowSignal::None => {
                    pc += 1;
                }
                FlowSignal::Goto(target) => {
                    if let Some(pos) = stmts
                        .iter()
                        .position(|st| matches!(st, Stmt::Label(l) if l.eq_ignore_ascii_case(&target)))
                    {
                        pc = pos + 1;
                    } else {
                        return Ok(FlowSignal::Goto(target));
                    }
                }
                sig => return Ok(sig),
            }
        }
        Ok(FlowSignal::None)
    }

    fn exec_stmt(
        &mut self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        let is_local_temp = match stmt {
            Stmt::CreateTable(ct) => {
                ct.name.parts.len() == 1
                    && ct.name.table_name().starts_with('#')
                    && !ct.name.table_name().starts_with("##")
            }
            Stmt::DropTable { name, .. } => {
                name.parts.len() == 1
                    && name.table_name().starts_with('#')
                    && !name.table_name().starts_with("##")
            }
            Stmt::DropTables { names, .. } => names.iter().all(|name| {
                name.parts.len() == 1
                    && name.table_name().starts_with('#')
                    && !name.table_name().starts_with("##")
            }),
            _ => false,
        };
        if is_object_ddl_stmt(stmt) && !is_local_temp && !self.is_current_principal_sysadmin() {
            crate::security::check_ddl_permission(
                &self.conn,
                &self.current_db(),
                self.current_user_name(),
            )?;
        }
        if self.trancount == 0 {
            self.runtime.write().current_tx_id = self.instance.allocate_tx_id();
        }
        let res = self.exec_stmt_inner(stmt, outputs);
        if res.is_ok() && stmt_is_ddl_like(stmt) && !is_local_temp {
            self.invalidate_db_schema();
        }
        res
    }

    fn exec_stmt_inner(
        &mut self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        if self.cancel_flag.load(Ordering::Relaxed) {
            return Err(SqlError::new(
                0,
                11,
                0,
                "A severe error occurred on the current command. Operation cancelled by user.",
            ));
        }
        if self.parseonly {
            let is_parseonly_off = matches!(
                stmt,
                Stmt::SetOption(opt)
                    if opt.option.eq_ignore_ascii_case("PARSEONLY")
                        && opt.value.eq_ignore_ascii_case("OFF")
            );
            if !is_parseonly_off {
                return Ok(FlowSignal::None);
            }
        }
        if self.noexec {
            let is_noexec_off = matches!(
                stmt,
                Stmt::SetOption(opt)
                    if opt.option.eq_ignore_ascii_case("NOEXEC")
                        && opt.value.eq_ignore_ascii_case("OFF")
            );
            if !is_noexec_off {
                return Ok(FlowSignal::None);
            }
        }
        if self.showplan_all
            && !matches!(
                stmt,
                Stmt::Select(_)
                    | Stmt::Insert(_)
                    | Stmt::Update(_)
                    | Stmt::Delete(_)
                    | Stmt::SetOption(_)
            )
        {
            return Ok(FlowSignal::None);
        }
        if self.implicit_transactions && self.trancount == 0 && stmt_starts_implicit_tx(stmt) {
            self.begin_tx()?;
        }
        if self.trancount > 0
            && !self.tx_sqlite_active
            && !matches!(
                stmt,
                Stmt::Select(_)
                    | Stmt::Insert(_)
                    | Stmt::Update(_)
                    | Stmt::Delete(_)
                    | Stmt::BeginTran { .. }
                    | Stmt::CommitTran { .. }
                    | Stmt::RollbackTran { .. }
                    | Stmt::SaveTran { .. }
                    | Stmt::WaitForDelay(_)
                    | Stmt::WaitForTime(_)
                    | Stmt::SetOption(_)
                    | Stmt::SetVar { .. }
                    | Stmt::SelectAssign(_)
                    | Stmt::Declare(_)
                    | Stmt::DeclareTable { .. }
                    | Stmt::Print(_)
                    | Stmt::If { .. }
                    | Stmt::While { .. }
                    | Stmt::BeginEnd(_)
                    | Stmt::TryCatch { .. }
                    | Stmt::Return(_)
                    | Stmt::Break
                    | Stmt::Continue
                    | Stmt::Goto(_)
                    | Stmt::Label(_)
                    | Stmt::Throw(_)
                    | Stmt::RaisError { .. }
                    | Stmt::NoOp
            )
        {
            self.materialize_tx_to_sqlite()?;
        }
        match stmt {
            Stmt::UpdateStatistics { target } => {
                let meta = self.resolve_user_table(target)?;
                pockettsql_planner::update_table_statistics(&self.conn, &meta)?;
                self.rowcount = 0;
                if !self.nocount {
                    outputs.push(ExecOutput::RowCount {
                        count: 0,
                        is_select: false,
                    });
                }
                Ok(FlowSignal::None)
            }
            Stmt::CreateStatistics {
                name,
                table,
                columns,
                where_clause,
            } => {
                let meta = execute_create_statistics(
                    &self.conn,
                    name,
                    table,
                    columns,
                    where_clause.as_ref(),
                )?;
                let _ = pockettsql_planner::update_table_statistics(&self.conn, &meta);
                self.rowcount = 0;
                if !self.nocount {
                    outputs.push(ExecOutput::RowCount {
                        count: 0,
                        is_select: false,
                    });
                }
                Ok(FlowSignal::None)
            }
            Stmt::DropStatistics { targets } => {
                execute_drop_statistics(&self.conn, targets)?;
                self.rowcount = 0;
                if !self.nocount {
                    outputs.push(ExecOutput::RowCount {
                        count: 0,
                        is_select: false,
                    });
                }
                Ok(FlowSignal::None)
            }
            Stmt::NoOp => Ok(FlowSignal::None),
            Stmt::Select(sel) => {
                self.check_select_permissions(sel)?;
                self.check_select_disabled_clustered_indexes(sel)?;
                self.maybe_sync_dynamic_sys_views(sel)?;
                if let SetExpr::Query(q) = &sel.body
                    && let Some(dest) = &q.into
                {
                    self.exec_select_into(sel, dest, outputs)?;
                    return Ok(FlowSignal::None);
                }
                let (sel_rewritten, mstvf_temps) = self.materialize_mstvfs_in_select(sel)?;
                let eff_sel = sel_rewritten.as_ref().unwrap_or(sel);
                self.acquire_select_logical_locks(eff_sel)?;

                let planner_cfg = pockettsql_planner::PlannerConfig {
                    parallel_db_path: self.instance.parallel_read_db_path(&self.current_db()),
                    maxdop: eff_sel.query_hints.maxdop.unwrap_or(0) as usize,
                    trancount: self.trancount,
                    force_for_showplan: false,
                    work_mem_bytes: self.metrics.work_mem_bytes.load(Ordering::Relaxed),
                };

                if !self.fmtonly
                    && (self.showplan_text || self.showplan_xml || self.showplan_all)
                    && let Some(plan) = pockettsql_planner::explain_select_plan(
                        eff_sel,
                        &self.conn,
                        self,
                        planner_cfg.clone(),
                    )
                {
                    self.drop_mstvf_temps(&mstvf_temps);
                    return self.emit_planner_showplan(eff_sel, &plan, outputs);
                }

                let mut rs_opt = if !self.fmtonly
                    && self.tx_staged_ops.is_empty()
                    && !self.has_nondefault_planner_set_options()
                {
                    match pockettsql_planner::try_plan_and_execute(
                        eff_sel,
                        &self.conn,
                        self,
                        planner_cfg,
                    ) {
                        Ok(opt) => opt,
                        Err(e) => {
                            self.drop_mstvf_temps(&mstvf_temps);
                            return Err(e);
                        }
                    }
                } else {
                    None
                };

                let (mut rs, bound_json_flags) = if let Some(planned_rs) = rs_opt.take() {
                    self.drop_mstvf_temps(&mstvf_temps);
                    (planned_rs, None)
                } else {
                    let rw_sel = pockettsql_planner::rewrite_select(eff_sel);
                    let exec_sel = rw_sel.as_ref().unwrap_or(eff_sel);
                    let bound = bind_select(exec_sel, &self.conn, self);
                    let bound = match bound {
                        Ok(b) => b,
                        Err(e) => {
                            self.drop_mstvf_temps(&mstvf_temps);
                            return Err(e);
                        }
                    };
                    if self.fmtonly {
                        self.drop_mstvf_temps(&mstvf_temps);
                        outputs.push(ExecOutput::ResultSet(ResultSet {
                            columns: bound.columns,
                            rows: Vec::new(),
                        }));
                        self.rowcount = 0;
                        return Ok(FlowSignal::None);
                    }
                    if self.showplan_text || self.showplan_xml || self.showplan_all {
                        self.drop_mstvf_temps(&mstvf_temps);
                        return self.emit_showplan(&bound.sql, outputs);
                    }
                    let b_json_flags = bound.col_is_raw_json.clone();
                    let rs_res = self.run_bound_query(&bound);
                    self.drop_mstvf_temps(&mstvf_temps);
                    (rs_res?, Some(b_json_flags))
                };
                let count = rs.rows.len() as u64;
                if let Some(fj) = &sel.for_json {
                    let fallback_flags;
                    let json_flags = match bound_json_flags.as_deref() {
                        Some(flags) => flags,
                        None => {
                            fallback_flags = pockettsql_binder::binder::select_json_col_flags(sel);
                            &fallback_flags
                        }
                    };
                    let json_str = format_resultset_as_json(&rs, fj, json_flags)?;
                    rs = ResultSet {
                        columns: vec![ColumnMeta::new(
                            "JSON_F52E2B61-18A1-11d1-B105-00805F49916B",
                            SqlType::NVarChar(None),
                            true,
                            false,
                        )],
                        rows: vec![vec![SqlValue::String(json_str)]],
                    };
                    self.rowcount = 1;
                } else if let Some(fx) = &sel.for_xml {
                    let xml_str = format_resultset_as_xml_for_select(sel, &rs, fx);
                    rs = ResultSet {
                        columns: vec![ColumnMeta::new(
                            "XML_F52E2B61-18A1-11d1-B105-00805F49916B",
                            SqlType::Xml,
                            true,
                            false,
                        )],
                        rows: vec![vec![SqlValue::String(xml_str)]],
                    };
                    self.rowcount = 1;
                } else {
                    if self.textsize < 2_147_483_647 {
                        let limit = self.textsize.max(0) as usize;
                        for row in &mut rs.rows {
                            for cell in row.iter_mut() {
                                match cell {
                                    SqlValue::String(s) if s.len() > limit => {
                                        let mut end = limit;
                                        while end > 0 && !s.is_char_boundary(end) {
                                            end -= 1;
                                        }
                                        s.truncate(end);
                                    }
                                    SqlValue::Binary(b) if b.len() > limit => {
                                        b.truncate(limit);
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    self.rowcount = count as i32;
                }
                outputs.push(ExecOutput::ResultSet(rs));
                if self.stats_io {
                    self.emit_stats_io(first_select_table_name(eff_sel), count, outputs);
                }
                if !self.nocount {
                    outputs.push(ExecOutput::RowCount {
                        count: self.rowcount as u64,
                        is_select: true,
                    });
                }
                Ok(FlowSignal::None)
            }
            Stmt::Insert(ins) => {
                if self.showplan_text || self.showplan_xml || self.showplan_all {
                    let bound = bind_insert(ins, &self.conn, self)?;
                    return self.emit_showplan(&bound.sql, outputs);
                }
                let mut target_oid = None;
                let mut target_meta_opt = None;
                if !is_temp_or_var_obj(&ins.table) {
                    let s = ins.table.schema_name().unwrap_or("dbo");
                    if let Some(tm) = self.find_table_cached(s, ins.table.table_name())? {
                        self.check_table_clustered_index_enabled(tm.object_id, &ins.table.display())?;
                        target_oid = Some(tm.object_id);
                        let db_now = self.current_db();
                        if !self.is_current_principal_sysadmin() {
                            crate::security::check_object_permission_with_chain(
                                &self.conn,
                                &db_now,
                                self.current_user_name(),
                                tm.object_id,
                                "INSERT",
                                self.ownership_chain_schema.as_deref(),
                            )?;
                        }
                        target_meta_opt = Some(tm);
                    }
                }
                if let pockettsql_parser::InsertSource::Select(sel) = &ins.source {
                    self.check_select_permissions(sel)?;
                }
                let prev_verb = self.current_dml_verb;
                let prev_oid = self.current_dml_target_oid;
                self.current_dml_verb = "INSERT";
                self.current_dml_target_oid = target_oid;
                let ck_guard = self.begin_constraint_guard(target_oid, false)?;
                let mut res = self.exec_insert_with_triggers(ins, outputs);
                res = self.finish_constraint_guard(target_meta_opt.as_ref(), ck_guard, res);
                self.current_dml_verb = prev_verb;
                self.current_dml_target_oid = prev_oid;
                res?;
                if self.stats_io {
                    self.emit_stats_io(ins.table.table_name(), self.rowcount.max(0) as u64, outputs);
                }
                Ok(FlowSignal::None)
            }
            Stmt::InsertBulk {
                table,
                columns,
                keep_identity,
            } => {
                let schema = table.schema_name().unwrap_or("dbo").to_string();
                let tname = table.table_name().to_string();
                let is_temp = tname.starts_with('#') && !tname.starts_with("##");
                if is_temp {
                    if !self.temp_tables.contains_key(&tname.to_ascii_lowercase()) {
                        return Err(SqlError::invalid_object(&table.display()));
                    }
                } else if find_table(&self.conn, &schema, &tname)?.is_none() {
                    return Err(SqlError::invalid_object(&table.display()));
                }
                self.pending_bulk = Some(PendingBulkInsert {
                    table_schema: schema,
                    table_name: tname,
                    columns: columns.iter().map(|(c, _)| c.clone()).collect(),
                    keep_identity: *keep_identity,
                    is_temp,
                });
                Ok(FlowSignal::None)
            }
            Stmt::Update(upd) => {
                if self.showplan_text || self.showplan_xml || self.showplan_all {
                    let bound = bind_update(upd, &self.conn, self)?;
                    return self.emit_showplan(&bound.sql, outputs);
                }
                let mut target_oid = None;
                let mut target_meta_opt = None;
                if !is_temp_or_var_obj(&upd.target) {
                    let s = upd.target.schema_name().unwrap_or("dbo");
                    if let Some(tm) = self.find_table_cached(s, upd.target.table_name())? {
                        self.check_table_clustered_index_enabled(tm.object_id, &upd.target.display())?;
                        target_oid = Some(tm.object_id);
                        let db_now = self.current_db();
                        if !self.is_current_principal_sysadmin() {
                            crate::security::check_object_permission_with_chain(
                                &self.conn,
                                &db_now,
                                self.current_user_name(),
                                tm.object_id,
                                "UPDATE",
                                self.ownership_chain_schema.as_deref(),
                            )?;
                        }
                        target_meta_opt = Some(tm);
                    }
                }
                let mut pending_var_vals: Option<Vec<(String, SqlType, SqlValue)>> = None;
                if upd.assignments.is_empty()
                    && upd.xml_modifies.is_empty()
                    && !upd.var_assignments.is_empty()
                {
                    let (matched_rows, vals) = self.eval_update_var_assignments(upd)?;
                    self.rowcount = matched_rows as i32;
                    if matched_rows > 0 {
                        for (key, ty, val) in vals {
                            let coerced = coerce_value(val.clone(), &ty).unwrap_or(val);
                            self.vars.insert(key, (ty, coerced));
                        }
                    }
                    if !self.nocount {
                        outputs.push(ExecOutput::RowCount {
                            count: matched_rows as u64,
                            is_select: false,
                        });
                    }
                    if self.stats_io {
                        self.emit_stats_io(upd.target.table_name(), matched_rows as u64, outputs);
                    }
                    return Ok(FlowSignal::None);
                }
                if !upd.var_assignments.is_empty() {
                    pending_var_vals = Some(self.eval_update_var_assignments(upd)?.1);
                }
                let prev_verb = self.current_dml_verb;
                let prev_oid = self.current_dml_target_oid;
                self.current_dml_verb = "UPDATE";
                self.current_dml_target_oid = target_oid;
                let ck_guard = self.begin_constraint_guard(target_oid, false)?;
                let mut res = self.exec_update_with_triggers(upd, outputs);
                res = self.finish_constraint_guard(target_meta_opt.as_ref(), ck_guard, res);
                self.current_dml_verb = prev_verb;
                self.current_dml_target_oid = prev_oid;
                res?;
                if self.rowcount > 0
                    && let Some(vals) = pending_var_vals
                {
                    for (key, ty, val) in vals {
                        let coerced = coerce_value(val.clone(), &ty).unwrap_or(val);
                        self.vars.insert(key, (ty, coerced));
                    }
                }
                if self.stats_io {
                    self.emit_stats_io(upd.target.table_name(), self.rowcount.max(0) as u64, outputs);
                }
                Ok(FlowSignal::None)
            }
            Stmt::Delete(del) => {
                if self.showplan_text || self.showplan_xml || self.showplan_all {
                    let bound = bind_delete(del, &self.conn, self)?;
                    return self.emit_showplan(&bound.sql, outputs);
                }
                let mut target_oid = None;
                if !is_temp_or_var_obj(&del.target) {
                    let s = del.target.schema_name().unwrap_or("dbo");
                    if let Some(tm) = self.find_table_cached(s, del.target.table_name())? {
                        self.check_table_clustered_index_enabled(tm.object_id, &del.target.display())?;
                        target_oid = Some(tm.object_id);
                        let db_now = self.current_db();
                        if !self.is_current_principal_sysadmin() {
                            crate::security::check_object_permission_with_chain(
                                &self.conn,
                                &db_now,
                                self.current_user_name(),
                                tm.object_id,
                                "DELETE",
                                self.ownership_chain_schema.as_deref(),
                            )?;
                        }
                    }
                }
                let prev_verb = self.current_dml_verb;
                let prev_oid = self.current_dml_target_oid;
                self.current_dml_verb = "DELETE";
                self.current_dml_target_oid = target_oid;
                let ck_guard = self.begin_constraint_guard(target_oid, true)?;
                let mut res = self.exec_delete_with_triggers(del, outputs);
                res = self.finish_constraint_guard(None, ck_guard, res);
                self.current_dml_verb = prev_verb;
                self.current_dml_target_oid = prev_oid;
                res?;
                if self.stats_io {
                    self.emit_stats_io(del.target.table_name(), self.rowcount.max(0) as u64, outputs);
                }
                Ok(FlowSignal::None)
            }
            Stmt::CreateDatabase { name } => {
                self.instance.create_database(name)?;
                let _ = self.instance.sync_connection_db_cache(&self.conn);
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropDatabase { name, if_exists } => {
                self.instance.drop_database(name, *if_exists)?;
                let _ = self.instance.sync_connection_db_cache(&self.conn);
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::AlterDatabase {
                name,
                compatibility_level,
                allow_snapshot_isolation,
                read_committed_snapshot,
                change_tracking,
                change_tracking_retention_minutes,
                change_tracking_auto_cleanup,
                encryption,
            } => {
                let target_db = if name.eq_ignore_ascii_case("CURRENT") {
                    self.current_db()
                } else {
                    name.clone()
                };
                if let Some(lvl) = compatibility_level {
                    self.instance.set_database_compat_level(&target_db, *lvl)?;
                    if target_db.eq_ignore_ascii_case(&self.current_db()) {
                        self.runtime.write().compat_level = *lvl;
                    }
                    let _ = self.instance.sync_connection_db_cache(&self.conn);
                }
                if allow_snapshot_isolation.is_some() || read_committed_snapshot.is_some() {
                    self.instance.set_database_snapshot_options(
                        &target_db,
                        *allow_snapshot_isolation,
                        *read_committed_snapshot,
                    )?;
                }
                if let Some(ct_enabled) = change_tracking {
                    if target_db.eq_ignore_ascii_case(&self.current_db()) {
                        pockettsql_catalog::set_database_change_tracking_options(
                            &self.conn,
                            *ct_enabled,
                            *change_tracking_retention_minutes,
                            *change_tracking_auto_cleanup,
                        )?;
                    } else {
                        let helper_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                            target_db.as_str(),
                            &self.runtime.read().login_name,
                        )));
                        let (_, target_conn) = self
                            .instance
                            .open_database_connection(&target_db, helper_rt)?;
                        pockettsql_catalog::set_database_change_tracking_options(
                            &target_conn,
                            *ct_enabled,
                            *change_tracking_retention_minutes,
                            *change_tracking_auto_cleanup,
                        )?;
                    }
                }
                if let Some(enc_on) = encryption {
                    let is_curr = target_db.eq_ignore_ascii_case(&self.current_db());
                    let master_conn = if target_db.eq_ignore_ascii_case("master") {
                        None
                    } else {
                        let helper_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                            "master",
                            &self.runtime.read().login_name,
                        )));
                        self.instance
                            .open_database_connection("master", helper_rt)
                            .ok()
                            .map(|(_, c)| c)
                    };
                    if is_curr {
                        pockettsql_catalog::tde::set_database_encryption(
                            &self.conn,
                            master_conn.as_ref(),
                            &target_db,
                            *enc_on,
                        )?;
                        drop(master_conn);
                        // Detach current handle from target_db before live page-level encryption transform.
                        let helper_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                            "master",
                            &self.runtime.read().login_name,
                        )));
                        let (_, tmp_master) = self
                            .instance
                            .open_database_connection("master", helper_rt)?;
                        self.fast_stmts.clear();
                        self.conn = tmp_master;
                        self.instance
                            .set_live_database_encryption(&target_db, *enc_on)?;
                        let (_, reopened) = self
                            .instance
                            .open_database_connection(&target_db, Arc::clone(&self.runtime))?;
                        self.fast_stmts.clear();
                        self.conn = reopened;
                        self.attach_scalar_udf_hook();
                    } else {
                        {
                            let helper_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                                target_db.as_str(),
                                &self.runtime.read().login_name,
                            )));
                            let (_, target_conn) = self
                                .instance
                                .open_database_connection(&target_db, helper_rt)?;
                            pockettsql_catalog::tde::set_database_encryption(
                                &target_conn,
                                master_conn.as_ref(),
                                &target_db,
                                *enc_on,
                            )?;
                        }
                        drop(master_conn);
                        self.instance
                            .set_live_database_encryption(&target_db, *enc_on)?;
                    }
                }
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateMasterKey { password } => {
                pockettsql_catalog::tde::create_master_key(&self.conn, password)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateCertificate { name, subject } => {
                pockettsql_catalog::tde::create_certificate(&self.conn, name, subject)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateSymmetricKey { .. }
            | Stmt::OpenSymmetricKey { .. }
            | Stmt::CloseSymmetricKey { .. }
            | Stmt::DropSymmetricKey { .. }
            | Stmt::CreateAsymmetricKey { .. }
            | Stmt::DropAsymmetricKey { .. } => self.exec_crypto_or_approle_stmt(stmt, outputs),
            Stmt::CreateDatabaseEncryptionKey {
                algorithm,
                encryptor_cert,
            } => {
                let db_now = self.current_db();
                let db_id = self
                    .instance
                    .list_databases()
                    .unwrap_or_default()
                    .into_iter()
                    .find(|(_, n, _, _)| n.eq_ignore_ascii_case(&db_now))
                    .map(|(id, _, _, _)| id)
                    .unwrap_or(1);
                let master_conn = if db_now.eq_ignore_ascii_case("master") {
                    None
                } else {
                    let helper_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                        "master",
                        &self.runtime.read().login_name,
                    )));
                    self.instance
                        .open_database_connection("master", helper_rt)
                        .ok()
                        .map(|(_, c)| c)
                };
                pockettsql_catalog::tde::create_database_encryption_key(
                    &self.conn,
                    master_conn.as_ref(),
                    &db_now,
                    db_id,
                    algorithm,
                    encryptor_cert,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::DropDatabaseEncryptionKey => {
                let db_now = self.current_db();
                let master_conn = if db_now.eq_ignore_ascii_case("master") {
                    None
                } else {
                    let helper_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                        "master",
                        &self.runtime.read().login_name,
                    )));
                    self.instance
                        .open_database_connection("master", helper_rt)
                        .ok()
                        .map(|(_, c)| c)
                };
                pockettsql_catalog::tde::drop_database_encryption_key(
                    &self.conn,
                    master_conn.as_ref(),
                    &db_now,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateColumnMasterKey {
                name,
                provider,
                key_path,
            } => {
                pockettsql_catalog::tde::create_column_master_key(
                    &self.conn, name, provider, key_path,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::DropColumnMasterKey { name } => {
                pockettsql_catalog::tde::drop_column_master_key(&self.conn, name)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateColumnEncryptionKey {
                name,
                cmk_name,
                algorithm,
                encrypted_value,
            } => {
                pockettsql_catalog::tde::create_column_encryption_key(
                    &self.conn,
                    name,
                    cmk_name,
                    algorithm,
                    encrypted_value,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::DropColumnEncryptionKey { name } => {
                pockettsql_catalog::tde::drop_column_encryption_key(&self.conn, name)?;
                Ok(FlowSignal::None)
            }
            Stmt::UseDatabase { name } => {
                let old_db = self.current_db();
                let (canonical, conn) = self
                    .instance
                    .open_database_connection(name, Arc::clone(&self.runtime))?;
                let db_compat = self
                    .instance
                    .get_database_compat_level(&canonical)
                    .unwrap_or_else(|_| self.instance.sql_version().default_compat_level());
                self.runtime.write().compat_level = db_compat;
                self.fast_stmts.clear();
                self.conn = conn;
                self.attach_scalar_udf_hook();
                self.trancount = 0;
                self.temp_tables.clear();
                self.prepared.clear();
                self.attached_dbs.borrow_mut().clear();
                self.user_stack.clear();
                self.app_role_cookie = None;
                {
                    let mut rt = self.runtime.write();
                    rt.open_symmetric_keys.clear();
                    rt.current_user_name = "dbo".into();
                }
                self.refresh_db_schema_handle(&canonical);
                outputs.push(ExecOutput::EnvDbChange {
                    old_db,
                    new_db: canonical,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateSchema { name } => {
                execute_create_schema(&self.conn, name)?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropSchema { name, if_exists } => {
                execute_drop_schema(&self.conn, name, *if_exists)?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateLogin { name, password } => {
                self.instance.create_login(name, password)?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::AlterLogin {
                name,
                password,
                enable,
                default_database,
            } => {
                self.instance.alter_login(
                    name,
                    password.as_deref(),
                    *enable,
                    default_database.as_deref(),
                )?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::AlterAuthorization { .. } => {
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropLogin { name, if_exists } => {
                self.instance.drop_login(name, *if_exists)?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateTable(ct) => {
                let tbl = ct.name.table_name();
                if ct.name.parts.len() == 1 && tbl.starts_with("##") {
                    let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                        "tempdb",
                        &self.runtime.read().login_name,
                    )));
                    let (_, tconn) = self.instance.open_database_connection("tempdb", rt)?;
                    execute_create_table(&tconn, ct)?;
                } else if ct.name.parts.len() == 1 && tbl.starts_with('#') {
                    self.create_temp_table(tbl, &ct.columns, &ct.constraints, false)?;
                } else {
                    let sch = ct.name.schema_name().unwrap_or("dbo").to_string();
                    let obj = tbl.to_string();
                    let cmd_txt = format!("CREATE TABLE {}", ct.name.display());
                    self.run_with_ddl_trigger(
                        "CREATE_TABLE",
                        &sch,
                        &obj,
                        "TABLE",
                        &cmd_txt,
                        outputs,
                        |s| {
                            if let Some(fg) = &ct.filegroup {
                                let cur_db = s.current_db();
                                s.instance.ensure_filegroup_attached(&cur_db, &s.conn, fg)?;
                            }
                            execute_create_table(&s.conn, ct)?;
                            Ok(())
                        },
                    )?;
                }
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropTable { name, if_exists } => {
                self.drop_single_table(name, *if_exists, outputs)?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropTables { names, if_exists } => {
                let mut pending: Vec<&ObjectName> = names.iter().collect();
                while !pending.is_empty() {
                    let mut next_pending = Vec::new();
                    let mut dropped_any = false;
                    let mut first_fk_err: Option<SqlError> = None;
                    for name in &pending {
                        match self.drop_single_table(name, *if_exists, outputs) {
                            Ok(()) => dropped_any = true,
                            Err(e) if is_fk_drop_error(&e) && pending.len() > 1 => {
                                if first_fk_err.is_none() {
                                    first_fk_err = Some(e);
                                }
                                next_pending.push(*name);
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    if !dropped_any {
                        if let Some(e) = first_fk_err {
                            return Err(e);
                        }
                        break;
                    }
                    pending = next_pending;
                }
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateView(cv) => {
                let _ = bind_select(&cv.query, &self.conn, self)?;
                let schema = cv.name.schema_name().unwrap_or("dbo");
                self.run_with_ddl_trigger(
                    "CREATE_VIEW",
                    schema,
                    cv.name.table_name(),
                    "VIEW",
                    &cv.raw_sql,
                    outputs,
                    |s| {
                        upsert_module(
                            &s.conn,
                            schema,
                            cv.name.table_name(),
                            "V",
                            &cv.raw_sql,
                            cv.or_alter,
                        )?;
                        Ok(())
                    },
                )?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropView { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let cmd_txt = format!("DROP VIEW {}", name.display());
                self.run_with_ddl_trigger(
                    "DROP_VIEW",
                    schema,
                    name.table_name(),
                    "VIEW",
                    &cmd_txt,
                    outputs,
                    |s| drop_module(&s.conn, schema, name.table_name(), "V", *if_exists),
                )?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateProcedure(cp) => {
                let schema = cp.name.schema_name().unwrap_or("dbo");
                self.run_with_ddl_trigger(
                    "CREATE_PROCEDURE",
                    schema,
                    cp.name.table_name(),
                    "PROCEDURE",
                    &cp.raw_sql,
                    outputs,
                    |s| {
                        let oid = upsert_module(
                            &s.conn,
                            schema,
                            cp.name.table_name(),
                            "P",
                            &cp.raw_sql,
                            cp.or_alter,
                        )?;
                        let pmeta = params_to_catalog_meta(&s.conn, &cp.params, None);
                        upsert_module_parameters(&s.conn, oid, &pmeta)?;
                        Ok(())
                    },
                )?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropProcedure { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let cmd_txt = format!("DROP PROCEDURE {}", name.display());
                self.run_with_ddl_trigger(
                    "DROP_PROCEDURE",
                    schema,
                    name.table_name(),
                    "PROCEDURE",
                    &cmd_txt,
                    outputs,
                    |s| drop_module(&s.conn, schema, name.table_name(), "P", *if_exists),
                )?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateFunction(cf) => {
                match &cf.kind {
                    FunctionKind::Scalar { body, .. }
                    | FunctionKind::MultiStatementTable { body, .. } => {
                        validate_function_body(body)?;
                    }
                    FunctionKind::InlineTable { .. } => {}
                }
                let schema = cf.name.schema_name().unwrap_or("dbo");
                let obj_ty = match &cf.kind {
                    FunctionKind::Scalar { .. } => "FN",
                    FunctionKind::InlineTable { .. } => "IF",
                    FunctionKind::MultiStatementTable { .. } => "TF",
                };
                self.run_with_ddl_trigger(
                    "CREATE_FUNCTION",
                    schema,
                    cf.name.table_name(),
                    "FUNCTION",
                    &cf.raw_sql,
                    outputs,
                    |s| {
                        let oid = upsert_module(
                            &s.conn,
                            schema,
                            cf.name.table_name(),
                            obj_ty,
                            &cf.raw_sql,
                            cf.or_alter,
                        )?;
                        let ret_ty = match &cf.kind {
                            FunctionKind::Scalar { return_type, .. } => Some(return_type),
                            _ => None,
                        };
                        let pmeta = params_to_catalog_meta(&s.conn, &cf.params, ret_ty);
                        upsert_module_parameters(&s.conn, oid, &pmeta)?;
                        Ok(())
                    },
                )?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropFunction { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let tbl = name.table_name();
                let cmd_txt = format!("DROP FUNCTION {}", name.display());
                self.run_with_ddl_trigger(
                    "DROP_FUNCTION",
                    schema,
                    tbl,
                    "FUNCTION",
                    &cmd_txt,
                    outputs,
                    |s| {
                        if find_module(&s.conn, schema, tbl, Some("FN"))?.is_some() {
                            drop_module(&s.conn, schema, tbl, "FN", *if_exists)
                        } else if find_module(&s.conn, schema, tbl, Some("IF"))?.is_some() {
                            drop_module(&s.conn, schema, tbl, "IF", *if_exists)
                        } else {
                            drop_module(&s.conn, schema, tbl, "TF", *if_exists)
                        }
                    },
                )?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateTrigger(ct) => {
                let schema = ct.name.schema_name().unwrap_or("dbo");
                match &ct.scope {
                    TriggerScope::Database => {
                        self.run_with_ddl_trigger(
                            "CREATE_TRIGGER",
                            schema,
                            ct.name.table_name(),
                            "TRIGGER",
                            &ct.raw_sql,
                            outputs,
                            |s| {
                                upsert_trigger_with_scope(
                                    &s.conn,
                                    schema,
                                    ct.name.table_name(),
                                    0,
                                    0,
                                    &ct.ddl_events,
                                    false,
                                    false,
                                    false,
                                    false,
                                    &ct.raw_sql,
                                    ct.or_alter,
                                )?;
                                Ok(())
                            },
                        )?;
                    }
                    TriggerScope::AllServer => {
                        let cur_db = self.current_db();
                        if cur_db.eq_ignore_ascii_case("master") {
                            upsert_trigger_with_scope(
                                &self.conn,
                                "dbo",
                                ct.name.table_name(),
                                0,
                                100,
                                &ct.ddl_events,
                                false,
                                false,
                                false,
                                false,
                                &ct.raw_sql,
                                ct.or_alter,
                            )?;
                        } else {
                            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                                "master",
                                &self.runtime.read().login_name,
                            )));
                            let (_, mconn) =
                                self.instance.open_database_connection("master", rt)?;
                            upsert_trigger_with_scope(
                                &mconn,
                                "dbo",
                                ct.name.table_name(),
                                0,
                                100,
                                &ct.ddl_events,
                                false,
                                false,
                                false,
                                false,
                                &ct.raw_sql,
                                ct.or_alter,
                            )?;
                        }
                    }
                    TriggerScope::Table(_) => {
                        let parent_oid = match self.resolve_user_table(&ct.table) {
                            Ok(tm) => tm.object_id,
                            Err(e) => {
                                if ct.is_instead_of {
                                    let vschema = ct.table.schema_name().unwrap_or("dbo");
                                    let vtbl = ct.table.table_name();
                                    let vm = find_module(&self.conn, vschema, vtbl, Some("V"))?
                                        .or_else(|| {
                                            if ct.table.schema_name().is_none() {
                                                find_module(&self.conn, "dbo", vtbl, Some("V"))
                                                    .ok()
                                                    .flatten()
                                            } else {
                                                None
                                            }
                                        })
                                        .ok_or(e)?;
                                    vm.object_id
                                } else {
                                    return Err(e);
                                }
                            }
                        };
                        let on_ins = ct.events.contains(&TriggerEvent::Insert);
                        let on_upd = ct.events.contains(&TriggerEvent::Update);
                        let on_del = ct.events.contains(&TriggerEvent::Delete);
                        self.run_with_ddl_trigger(
                            "CREATE_TRIGGER",
                            schema,
                            ct.name.table_name(),
                            "TRIGGER",
                            &ct.raw_sql,
                            outputs,
                            |s| {
                                upsert_trigger_with_scope(
                                    &s.conn,
                                    schema,
                                    ct.name.table_name(),
                                    parent_oid,
                                    1,
                                    &[],
                                    on_ins,
                                    on_upd,
                                    on_del,
                                    ct.is_instead_of,
                                    &ct.raw_sql,
                                    ct.or_alter,
                                )?;
                                Ok(())
                            },
                        )?;
                    }
                }
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropTrigger {
                name,
                if_exists,
                scope,
            } => {
                let schema = name.schema_name().unwrap_or("dbo");
                match scope {
                    Some(TriggerScope::AllServer) => {
                        let cur_db = self.current_db();
                        if cur_db.eq_ignore_ascii_case("master") {
                            drop_trigger(&self.conn, "dbo", name.table_name(), *if_exists)?;
                        } else {
                            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                                "master",
                                &self.runtime.read().login_name,
                            )));
                            let (_, mconn) =
                                self.instance.open_database_connection("master", rt)?;
                            drop_trigger(&mconn, "dbo", name.table_name(), *if_exists)?;
                        }
                    }
                    _ => {
                        let cmd_txt = format!("DROP TRIGGER {}", name.display());
                        self.run_with_ddl_trigger(
                            "DROP_TRIGGER",
                            schema,
                            name.table_name(),
                            "TRIGGER",
                            &cmd_txt,
                            outputs,
                            |s| drop_trigger(&s.conn, schema, name.table_name(), *if_exists),
                        )?;
                    }
                }
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::ToggleTrigger {
                enable,
                triggers,
                scope,
            } => {
                let disabled = !*enable;
                match scope {
                    TriggerScope::Table(tbl) => {
                        let tm = self.resolve_user_table(tbl)?;
                        if let Some(list) = triggers {
                            for t in list {
                                let sch = t.schema_name().unwrap_or(&tm.schema_name);
                                let cnt = set_trigger_disabled(
                                    &self.conn,
                                    sch,
                                    Some(t.table_name()),
                                    Some(tm.object_id),
                                    1,
                                    disabled,
                                )?;
                                if cnt == 0 {
                                    return Err(SqlError::new(
                                        4920,
                                        16,
                                        1,
                                        format!(
                                            "Cannot alter trigger '{}' on table '{}' because it does not exist or you do not have permission.",
                                            t.display(),
                                            tbl.display()
                                        ),
                                    ));
                                }
                            }
                        } else {
                            let _ = set_trigger_disabled(
                                &self.conn,
                                &tm.schema_name,
                                None,
                                Some(tm.object_id),
                                1,
                                disabled,
                            )?;
                        }
                    }
                    TriggerScope::Database => {
                        if let Some(list) = triggers {
                            for t in list {
                                let sch = t.schema_name().unwrap_or("dbo");
                                let cnt = set_trigger_disabled(
                                    &self.conn,
                                    sch,
                                    Some(t.table_name()),
                                    None,
                                    0,
                                    disabled,
                                )?;
                                if cnt == 0 {
                                    return Err(SqlError::new(
                                        15151,
                                        16,
                                        1,
                                        format!(
                                            "Cannot find the object '{}' because it does not exist or you do not have permission.",
                                            t.display()
                                        ),
                                    ));
                                }
                            }
                        } else {
                            let _ =
                                set_trigger_disabled(&self.conn, "dbo", None, None, 0, disabled)?;
                        }
                    }
                    TriggerScope::AllServer => {
                        let cur_db = self.current_db();
                        if cur_db.eq_ignore_ascii_case("master") {
                            if let Some(list) = triggers {
                                for t in list {
                                    let cnt = set_trigger_disabled(
                                        &self.conn,
                                        "dbo",
                                        Some(t.table_name()),
                                        None,
                                        100,
                                        disabled,
                                    )?;
                                    if cnt == 0 {
                                        return Err(SqlError::new(
                                            15151,
                                            16,
                                            1,
                                            format!(
                                                "Cannot find the object '{}' because it does not exist or you do not have permission.",
                                                t.display()
                                            ),
                                        ));
                                    }
                                }
                            } else {
                                let _ = set_trigger_disabled(
                                    &self.conn, "dbo", None, None, 100, disabled,
                                )?;
                            }
                        } else {
                            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                                "master",
                                &self.runtime.read().login_name,
                            )));
                            let (_, mconn) =
                                self.instance.open_database_connection("master", rt)?;
                            if let Some(list) = triggers {
                                for t in list {
                                    let cnt = set_trigger_disabled(
                                        &mconn,
                                        "dbo",
                                        Some(t.table_name()),
                                        None,
                                        100,
                                        disabled,
                                    )?;
                                    if cnt == 0 {
                                        return Err(SqlError::new(
                                            15151,
                                            16,
                                            1,
                                            format!(
                                                "Cannot find the object '{}' because it does not exist or you do not have permission.",
                                                t.display()
                                            ),
                                        ));
                                    }
                                }
                            } else {
                                let _ = set_trigger_disabled(
                                    &mconn, "dbo", None, None, 100, disabled,
                                )?;
                            }
                        }
                    }
                }
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateSequence {
                name,
                start_with,
                increment_by,
                min_value,
                max_value,
                cycle,
                cache,
            } => {
                if *increment_by == 0 {
                    return Err(SqlError::new(
                        11700,
                        16,
                        1,
                        format!(
                            "The increment value for sequence object '{}' cannot be zero.",
                            name.table_name()
                        ),
                    ));
                }
                if cache.is_some_and(|c| c <= 0) {
                    return Err(SqlError::new(
                        11706,
                        16,
                        1,
                        format!(
                            "The cache size for sequence object '{}' must be greater than 0.",
                            name.table_name()
                        ),
                    ));
                }
                let schema = name.schema_name().unwrap_or("dbo");
                let min_v = min_value.unwrap_or(i64::MIN);
                let max_v = max_value.unwrap_or(i64::MAX);
                if min_v >= max_v {
                    return Err(SqlError::new(
                        11701,
                        16,
                        1,
                        format!(
                            "The minimum value for sequence object '{}' must be less than its maximum value.",
                            name.table_name()
                        ),
                    ));
                }
                let range = (max_v as i128 - min_v as i128) as u128;
                if (*increment_by as i128).unsigned_abs() > range {
                    return Err(SqlError::new(
                        11701,
                        16,
                        1,
                        "The absolute value of the increment must be less than or equal to the difference between the minimum and maximum value of the sequence object.",
                    ));
                }
                let start = match start_with {
                    Some(s) => *s,
                    None => {
                        if *increment_by > 0 {
                            min_value.unwrap_or_else(|| if 1 <= max_v { 1 } else { min_v })
                        } else {
                            max_value.unwrap_or_else(|| if -1 >= min_v { -1 } else { max_v })
                        }
                    }
                };
                if start < min_v || start > max_v {
                    return Err(SqlError::new(
                        11703,
                        16,
                        1,
                        format!(
                            "The start value for sequence object '{}' must be between the minimum and maximum value of the sequence object.",
                            name.table_name()
                        ),
                    ));
                }
                let state = SequenceState {
                    current: start,
                    increment: *increment_by,
                    min_val: min_v,
                    max_val: max_v,
                    cycle: *cycle,
                    started: false,
                };
                let db = self.current_db();
                self.instance
                    .create_sequence(&db, &self.conn, schema, name.table_name(), state)?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropSequence { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let db = self.current_db();
                self.instance.drop_sequence(
                    &db,
                    &self.conn,
                    schema,
                    name.table_name(),
                    *if_exists,
                )?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::AlterSequence {
                name,
                restart_with,
                increment_by,
                min_value,
                max_value,
                cycle,
            } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let seq_name = name.table_name();
                let row: Option<(i64, i64, i64, i64, i64, i64, i64)> = self
                    .conn
                    .query_row(
                        r#"
                        SELECT sq.object_id, sq.current_value, sq.increment_by, sq.min_value, sq.max_value, sq.is_cycling, sq.has_started
                        FROM __sys_sequences sq
                        JOIN __sys_schemas s ON s.schema_id = sq.schema_id
                        WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                          AND sq.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                        LIMIT 1
                        "#,
                        params![schema, seq_name],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                let Some((oid, mut cur_v, mut inc_v, mut min_v, mut max_v, is_cyc, has_started)) = row else {
                    return Err(SqlError::invalid_object(&name.display()));
                };
                let mut started_b = has_started != 0;
                let mut cycle_b = is_cyc != 0;
                if let Some(inc) = increment_by {
                    if *inc == 0 {
                        return Err(SqlError::new(
                            11700,
                            16,
                            1,
                            format!(
                                "The increment value for sequence object '{}' cannot be zero.",
                                name.table_name()
                            ),
                        ));
                    }
                    inc_v = *inc;
                }
                if let Some(min_opt) = min_value {
                    min_v = min_opt.unwrap_or(i64::MIN);
                }
                if let Some(max_opt) = max_value {
                    max_v = max_opt.unwrap_or(i64::MAX);
                }
                if min_v >= max_v {
                    return Err(SqlError::new(
                        11701,
                        16,
                        1,
                        format!(
                            "The minimum value for sequence object '{}' must be less than its maximum value.",
                            name.table_name()
                        ),
                    ));
                }
                let range = (max_v as i128 - min_v as i128) as u128;
                if (inc_v as i128).unsigned_abs() > range {
                    return Err(SqlError::new(
                        11701,
                        16,
                        1,
                        "The absolute value of the increment must be less than or equal to the difference between the minimum and maximum value of the sequence object.",
                    ));
                }
                if let Some(c) = cycle {
                    cycle_b = *c;
                }
                if let Some(rw_opt) = restart_with {
                    cur_v = rw_opt.unwrap_or(min_v);
                    started_b = false;
                }
                self.conn
                    .execute(
                        "UPDATE __sys_sequences SET current_value = ?1, increment_by = ?2, min_value = ?3, max_value = ?4, is_cycling = ?5, has_started = ?6 WHERE object_id = ?7",
                        params![cur_v, inc_v, min_v, max_v, i32::from(cycle_b), i32::from(started_b), oid],
                    )
                    .map_err(|e| self.map_sqlite_err(e))?;
                let db = self.current_db();
                self.instance.update_sequence_cache(
                    &db,
                    schema,
                    seq_name,
                    Some(SequenceState {
                        current: cur_v,
                        increment: inc_v,
                        min_val: min_v,
                        max_val: max_v,
                        cycle: cycle_b,
                        started: started_b,
                    }),
                );
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::AlterSchemaTransfer {
                target_schema,
                object,
            } => {
                let target_sid: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT schema_id FROM __sys_schemas WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                        params![target_schema],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                let Some(target_sid) = target_sid else {
                    return Err(SqlError::new(
                        15151,
                        16,
                        1,
                        format!(
                            "Cannot find the object '{target_schema}', because it does not exist or you do not have permission."
                        ),
                    ));
                };
                let src_schema = object.schema_name().unwrap_or("dbo");
                let obj_name = object.table_name();
                if let Some(tm) = find_table(&self.conn, src_schema, obj_name)? {
                    if !src_schema.eq_ignore_ascii_case(target_schema)
                        && find_table(&self.conn, target_schema, obj_name)?.is_some()
                    {
                        return Err(SqlError::object_already_exists(&format!(
                            "{target_schema}.{obj_name}"
                        )));
                    }
                    self.conn
                        .execute(
                            "UPDATE __sys_tables SET schema_id = ?1 WHERE object_id = ?2",
                            params![target_sid, tm.object_id],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                } else if let Some(mm) = find_module(&self.conn, src_schema, obj_name, None)? {
                    if !src_schema.eq_ignore_ascii_case(target_schema)
                        && find_module(&self.conn, target_schema, obj_name, None)?.is_some()
                    {
                        return Err(SqlError::object_already_exists(&format!(
                            "{target_schema}.{obj_name}"
                        )));
                    }
                    self.conn
                        .execute(
                            "UPDATE __sys_modules SET schema_id = ?1 WHERE object_id = ?2",
                            params![target_sid, mm.object_id],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                } else {
                    let seq_row: Option<(i64, i64, i64, i64, i64, i64, i64)> = self
                        .conn
                        .query_row(
                            r#"
                            SELECT sq.object_id, sq.current_value, sq.increment_by, sq.min_value, sq.max_value, sq.is_cycling, sq.has_started
                            FROM __sys_sequences sq
                            JOIN __sys_schemas s ON s.schema_id = sq.schema_id
                            WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                              AND sq.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                            LIMIT 1
                            "#,
                            params![src_schema, obj_name],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
                        )
                        .optional()
                        .map_err(|e| self.map_sqlite_err(e))?;
                    let Some((oid, cur_v, inc_v, min_v, max_v, is_cyc, has_st)) = seq_row else {
                        return Err(SqlError::invalid_object(&object.display()));
                    };
                    self.conn
                        .execute(
                            "UPDATE __sys_sequences SET schema_id = ?1 WHERE object_id = ?2",
                            params![target_sid, oid],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                    let db = self.current_db();
                    self.instance
                        .update_sequence_cache(&db, src_schema, obj_name, None);
                    self.instance.update_sequence_cache(
                        &db,
                        target_schema,
                        obj_name,
                        Some(SequenceState {
                            current: cur_v,
                            increment: inc_v,
                            min_val: min_v,
                            max_val: max_v,
                            cycle: is_cyc != 0,
                            started: has_st != 0,
                        }),
                    );
                }
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DeclareCursor {
                name,
                is_global,
                scrollable,
                query,
            } => {
                let state = CursorState {
                    query: query.clone(),
                    columns: Vec::new(),
                    rows: Vec::new(),
                    pos: -1,
                    is_open: false,
                    scrollable: *scrollable,
                };
                if *is_global {
                    self.global_cursors.insert(name.to_ascii_lowercase(), state);
                } else {
                    self.cursors.insert(name.to_ascii_lowercase(), state);
                }
                self.sync_cursor_status();
                Ok(FlowSignal::None)
            }
            Stmt::DeclareCursorVar(var) => {
                self.cursor_vars.insert(var.to_ascii_lowercase(), None);
                self.sync_cursor_status();
                Ok(FlowSignal::None)
            }
            Stmt::SetCursorVar {
                var,
                scrollable,
                query,
                ..
            } => {
                let key = var.to_ascii_lowercase();
                if !self.cursor_vars.contains_key(&key) {
                    return Err(SqlError::undeclared_variable(&format!("@{var}")));
                }
                self.cursor_vars.insert(
                    key,
                    Some(CursorState {
                        query: query.clone(),
                        columns: Vec::new(),
                        rows: Vec::new(),
                        pos: -1,
                        is_open: false,
                        scrollable: *scrollable,
                    }),
                );
                self.sync_cursor_status();
                Ok(FlowSignal::None)
            }
            Stmt::OpenCursor {
                name,
                is_global,
                is_var,
            } => {
                let key = name.to_ascii_lowercase();
                let query = if *is_var {
                    self.cursor_vars
                        .get(&key)
                        .ok_or_else(|| SqlError::undeclared_variable(&format!("@{name}")))?
                        .as_ref()
                        .map(|c| c.query.clone())
                        .ok_or_else(|| {
                            SqlError::new(16950, 16, 2, format!("The variable '@{name}' does not currently have a cursor allocated to it."))
                        })?
                } else if *is_global {
                    self.global_cursors
                        .get(&key)
                        .map(|c| c.query.clone())
                        .ok_or_else(|| SqlError::internal(format!("Cursor '{name}' does not exist.")))?
                } else {
                    self.cursors
                        .get(&key)
                        .or_else(|| self.global_cursors.get(&key))
                        .map(|c| c.query.clone())
                        .ok_or_else(|| SqlError::internal(format!("Cursor '{name}' does not exist.")))?
                };
                let (sel_rewritten, mstvf_temps) = self.materialize_mstvfs_in_select(&query)?;
                let eff_query = sel_rewritten.as_ref().unwrap_or(&query);
                let bound = bind_select(eff_query, &self.conn, self);
                let rs_res = bound.and_then(|b| self.run_bound_query(&b));
                self.drop_mstvf_temps(&mstvf_temps);
                let rs = rs_res?;
                let row_cnt = rs.rows.len() as i32;
                let target_opt = if *is_var {
                    self.cursor_vars.get_mut(&key).and_then(|o| o.as_mut())
                } else if *is_global {
                    self.global_cursors.get_mut(&key)
                } else if self.cursors.contains_key(&key) {
                    self.cursors.get_mut(&key)
                } else {
                    self.global_cursors.get_mut(&key)
                };
                if let Some(c) = target_opt {
                    c.columns = rs.columns;
                    c.rows = rs.rows;
                    c.pos = -1;
                    c.is_open = true;
                }
                self.last_cursor_rows = row_cnt;
                self.runtime.write().cursor_rows = row_cnt as i64;
                self.sync_cursor_status();
                Ok(FlowSignal::None)
            }
            Stmt::FetchCursor {
                orientation,
                name,
                is_global,
                is_var,
                into_vars,
            } => {
                let offset_val: Option<isize> = match orientation {
                    FetchOrientation::Absolute(e) | FetchOrientation::Relative(e) => {
                        Some(self.eval_expr_typed(e, Some(&SqlType::BigInt))?.as_i64()?.unwrap_or(0) as isize)
                    }
                    _ => None,
                };
                let key = name.to_ascii_lowercase();
                let (row_opt, cols_meta) = {
                    let c_opt = if *is_var {
                        self.cursor_vars
                            .get_mut(&key)
                            .ok_or_else(|| SqlError::undeclared_variable(&format!("@{name}")))?
                            .as_mut()
                    } else if *is_global {
                        self.global_cursors.get_mut(&key)
                    } else if self.cursors.contains_key(&key) {
                        self.cursors.get_mut(&key)
                    } else {
                        self.global_cursors.get_mut(&key)
                    };
                    let Some(c) = c_opt else {
                        return Err(SqlError::internal(format!("Cursor '{name}' does not exist.")));
                    };
                    if !c.is_open {
                        return Err(SqlError::internal(format!("Cursor '{name}' is not open.")));
                    }
                    if !c.scrollable && !matches!(orientation, FetchOrientation::Next) {
                        return Err(SqlError::new(
                            16911,
                            16,
                            1,
                            "fetch: The fetch type cannot be used with forward only cursors.",
                        ));
                    }
                    let len = c.rows.len() as isize;
                    match orientation {
                        FetchOrientation::Next => c.pos += 1,
                        FetchOrientation::Prior => c.pos -= 1,
                        FetchOrientation::First => c.pos = 0,
                        FetchOrientation::Last => c.pos = len - 1,
                        FetchOrientation::Absolute(_) => {
                            let n = offset_val.unwrap_or(0);
                            c.pos = if n > 0 {
                                n - 1
                            } else if n < 0 {
                                len + n
                            } else {
                                -1
                            };
                        }
                        FetchOrientation::Relative(_) => {
                            c.pos += offset_val.unwrap_or(0);
                        }
                    }
                    if len == 0 || c.pos < 0 || c.pos >= len {
                        c.pos = if c.pos < 0 { -1 } else { len };
                        (None, c.columns.clone())
                    } else {
                        (Some(c.rows[c.pos as usize].clone()), c.columns.clone())
                    }
                };
                if let Some(row) = row_opt {
                    if into_vars.is_empty() {
                        outputs.push(ExecOutput::ResultSet(ResultSet {
                            columns: cols_meta,
                            rows: vec![row],
                        }));
                    } else {
                        for (var_name, val) in into_vars.iter().zip(row.into_iter()) {
                            let vkey = var_name.to_ascii_lowercase();
                            if let Some((ty, _)) = self.vars.get(&vkey).cloned() {
                                let coerced = coerce_value(val, &ty)?;
                                self.vars.insert(vkey, (ty, coerced));
                            }
                        }
                    }
                    self.fetch_status = 0;
                } else {
                    self.fetch_status = -1;
                }
                Ok(FlowSignal::None)
            }
            Stmt::CloseCursor {
                name,
                is_global,
                is_var,
            } => {
                let key = name.to_ascii_lowercase();
                let target_opt = if *is_var {
                    self.cursor_vars.get_mut(&key).and_then(|o| o.as_mut())
                } else if *is_global {
                    self.global_cursors.get_mut(&key)
                } else if self.cursors.contains_key(&key) {
                    self.cursors.get_mut(&key)
                } else {
                    self.global_cursors.get_mut(&key)
                };
                if let Some(c) = target_opt {
                    c.is_open = false;
                    c.rows.clear();
                    c.pos = -1;
                }
                self.last_cursor_rows = 0;
                self.runtime.write().cursor_rows = 0;
                self.sync_cursor_status();
                Ok(FlowSignal::None)
            }
            Stmt::DeallocateCursor {
                name,
                is_global,
                is_var,
            } => {
                let key = name.to_ascii_lowercase();
                if *is_var {
                    if let Some(slot) = self.cursor_vars.get_mut(&key) {
                        *slot = None;
                    }
                } else if *is_global || self.cursors.remove(&key).is_none() {
                    self.global_cursors.remove(&key);
                }
                self.last_cursor_rows = 0;
                self.runtime.write().cursor_rows = 0;
                self.sync_cursor_status();
                Ok(FlowSignal::None)
            }
            Stmt::BackupDatabase { name, disk_path } => {
                self.instance.backup_database(name, disk_path)?;
                outputs.push(ExecOutput::Message(format!(
                    "Processed database '{name}' backup to '{disk_path}'."
                )));
                Ok(FlowSignal::None)
            }
            Stmt::BackupLog { name, disk_path } => {
                let entries = self.instance.backup_log(name, disk_path)?;
                outputs.push(ExecOutput::Message(format!(
                    "BACKUP LOG successfully processed {entries} log record(s) for database '{name}' to '{disk_path}'."
                )));
                Ok(FlowSignal::None)
            }
            Stmt::RestoreDatabase {
                name,
                disk_path,
                replace,
                stop_at,
                recovery,
            } => {
                let canonical = self
                    .instance
                    .resolve_database_name(name)?
                    .unwrap_or_else(|| name.clone());
                if disk_path.is_empty() && *recovery {
                    self.instance.set_database_restoring(&canonical, false);
                    outputs.push(ExecOutput::Message(format!(
                        "RESTORE DATABASE successfully recovered database '{name}'."
                    )));
                    return Ok(FlowSignal::None);
                }
                let backup_ts_ms = self
                    .instance
                    .restore_database_with_ts(name, disk_path, *replace)?;
                let canonical = self
                    .instance
                    .resolve_database_name(name)?
                    .unwrap_or(canonical);
                if let Some(stop_str) = stop_at {
                    let stop_ms = pockettsql_catalog::parse_stop_at_utc_ms(stop_str)?;
                    let entries = self
                        .instance
                        .wal_archiver()
                        .entries_between(&canonical, backup_ts_ms, stop_ms)?;
                    if !entries.is_empty() {
                        let mut replay = Self::new_replay_session(
                            Arc::clone(&self.instance),
                            &canonical,
                            Arc::clone(&self.metrics),
                            Arc::clone(&self.parse_cache),
                        )?;
                        for entry in entries {
                            replay.execute_batch(&entry.sql)?;
                        }
                    }
                }
                self.instance.set_database_restoring(&canonical, !*recovery);
                if *recovery && self.current_db().eq_ignore_ascii_case(&canonical) {
                    let (_, new_conn) = self
                        .instance
                        .open_database_connection(&canonical, Arc::clone(&self.runtime))?;
                    self.fast_stmts.clear();
                    self.conn = new_conn;
                    self.attach_scalar_udf_hook();
                    self.refresh_db_schema_handle(&canonical);
                }
                outputs.push(ExecOutput::Message(format!(
                    "RESTORE DATABASE successfully processed database '{name}' from '{disk_path}'."
                )));
                Ok(FlowSignal::None)
            }
            Stmt::RestoreLog {
                name,
                disk_path,
                stop_at,
                recovery,
            } => {
                let canonical = self
                    .instance
                    .resolve_database_name(name)?
                    .unwrap_or_else(|| name.clone());
                let stop_ms = match stop_at {
                    Some(s) => Some(pockettsql_catalog::parse_stop_at_utc_ms(s)?),
                    None => None,
                };
                let entries = self
                    .instance
                    .read_log_backup(&canonical, disk_path, stop_ms)?;
                if !entries.is_empty() {
                    let mut replay = Self::new_replay_session(
                        Arc::clone(&self.instance),
                        &canonical,
                        Arc::clone(&self.metrics),
                        Arc::clone(&self.parse_cache),
                    )?;
                    for entry in entries {
                        replay.execute_batch(&entry.sql)?;
                    }
                }
                if *recovery {
                    self.instance.set_database_restoring(&canonical, false);
                    if self.current_db().eq_ignore_ascii_case(&canonical) {
                        let (_, new_conn) = self
                            .instance
                            .open_database_connection(&canonical, Arc::clone(&self.runtime))?;
                        self.fast_stmts.clear();
                        self.conn = new_conn;
                        self.attach_scalar_udf_hook();
                        self.refresh_db_schema_handle(&canonical);
                    }
                }
                outputs.push(ExecOutput::Message(format!(
                    "RESTORE LOG successfully processed database '{name}' from '{disk_path}'."
                )));
                Ok(FlowSignal::None)
            }
            Stmt::Merge(m) => {
                let target_oid = if !is_temp_or_var_obj(&m.target) {
                    let s = m.target.schema_name().unwrap_or("dbo");
                    find_table(&self.conn, s, m.target.table_name())?.map(|t| t.object_id)
                } else {
                    None
                };
                let prev_verb = self.current_dml_verb;
                let prev_oid = self.current_dml_target_oid;
                self.current_dml_verb = "MERGE";
                self.current_dml_target_oid = target_oid;
                let res = crate::merge::execute_merge(self, m, outputs);
                self.current_dml_verb = prev_verb;
                self.current_dml_target_oid = prev_oid;
                res?;
                Ok(FlowSignal::None)
            }
            Stmt::AlterTable(at) => {
                let sch = at.name.schema_name().unwrap_or("dbo");
                let cmd_txt = format!("ALTER TABLE {}", at.name.display());
                self.run_with_ddl_trigger(
                    "ALTER_TABLE",
                    sch,
                    at.name.table_name(),
                    "TABLE",
                    &cmd_txt,
                    outputs,
                    |s| execute_alter_table(&s.conn, at),
                )?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateIndex(ci) => {
                let tbl = ci.table.table_name();
                if tbl.starts_with("##") {
                    let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                        "tempdb",
                        &self.runtime.read().login_name,
                    )));
                    let (_, tconn) = self.instance.open_database_connection("tempdb", rt)?;
                    execute_create_index(&tconn, ci)?;
                } else if tbl.starts_with('#') {
                    let meta = self
                        .find_temp_table(tbl)
                        .ok_or_else(|| SqlError::invalid_object(&ci.table.display()))?;
                    execute_create_index_on_meta(&self.conn, &meta, ci, false)?;
                } else {
                    let sch = ci.table.schema_name().unwrap_or("dbo");
                    let cmd_txt = format!("CREATE INDEX {} ON {}", ci.name, ci.table.display());
                    self.run_with_ddl_trigger(
                        "CREATE_INDEX",
                        sch,
                        &ci.name,
                        "INDEX",
                        &cmd_txt,
                        outputs,
                        |s| execute_create_index(&s.conn, ci),
                    )?;
                }
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropIndex {
                name,
                table,
                if_exists,
            } => {
                if let Some(tbl_obj) = table {
                    let tbl = tbl_obj.table_name();
                    if tbl.starts_with("##") {
                        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                            "tempdb",
                            &self.runtime.read().login_name,
                        )));
                        let (_, tconn) = self.instance.open_database_connection("tempdb", rt)?;
                        execute_drop_index(&tconn, name, Some(tbl_obj), *if_exists)?;
                    } else if tbl.starts_with('#') {
                        if let Some(meta) = self.find_temp_table(tbl) {
                            execute_drop_index_on_meta(&self.conn, &meta, name, false)?;
                        } else if !*if_exists {
                            return Err(SqlError::new(
                                3701,
                                11,
                                7,
                                format!(
                                    "Cannot drop the index '{name}', because it does not exist or you do not have permission."
                                ),
                            ));
                        }
                    } else {
                        let sch = tbl_obj.schema_name().unwrap_or("dbo");
                        let cmd_txt = format!("DROP INDEX {name} ON {}", tbl_obj.display());
                        self.run_with_ddl_trigger(
                            "DROP_INDEX",
                            sch,
                            name,
                            "INDEX",
                            &cmd_txt,
                            outputs,
                            |s| execute_drop_index(&s.conn, name, Some(tbl_obj), *if_exists),
                        )?;
                    }
                } else {
                    execute_drop_index(&self.conn, name, None, *if_exists)?;
                }
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::AlterIndex {
                index_name,
                table,
                action,
            } => {
                let sch = table.schema_name().unwrap_or("dbo").to_string();
                let target_nm = index_name.clone().unwrap_or_else(|| "ALL".to_string());
                let cmd_txt = format!("ALTER INDEX {target_nm} ON {}", table.display());
                self.run_with_ddl_trigger(
                    "ALTER_INDEX",
                    &sch,
                    &target_nm,
                    "INDEX",
                    &cmd_txt,
                    outputs,
                    |s| s.exec_alter_index(index_name.as_deref(), table, *action),
                )?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateFullTextCatalog { name, is_default } => {
                create_fulltext_catalog(&self.conn, name, *is_default)?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropFullTextCatalog { name } => {
                drop_fulltext_catalog(&self.conn, name)?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateFullTextIndex {
                table,
                columns,
                key_index: _,
                catalog,
            } => {
                let tm = self.resolve_user_table(table)?;
                let idx_cols: Vec<String> = if columns.is_empty() {
                    tm.columns
                        .iter()
                        .filter(|c| c.sql_type.is_string())
                        .map(|c| c.name.clone())
                        .collect()
                } else {
                    columns.clone()
                };
                if idx_cols.is_empty() {
                    return Err(SqlError::syntax(
                        "Full-text index requires at least one character column.",
                        1,
                    ));
                }
                let fts_name = format!("__fts_{}", tm.object_id);
                let fts_ident = sqlite_ident(&fts_name);
                let phys_ident = sqlite_ident(&tm.physical_name);
                let cols_sql: Vec<String> = idx_cols.iter().map(|c| sqlite_ident(c)).collect();
                let new_cols_sql: Vec<String> = idx_cols
                    .iter()
                    .map(|c| format!("new.{}", sqlite_ident(c)))
                    .collect();
                let old_cols_sql: Vec<String> = idx_cols
                    .iter()
                    .map(|c| format!("old.{}", sqlite_ident(c)))
                    .collect();
                let cols_joined = cols_sql.join(", ");
                let sql = format!(
                    r#"
                    DROP TRIGGER IF EXISTS "{fts_name}_ai";
                    DROP TRIGGER IF EXISTS "{fts_name}_ad";
                    DROP TRIGGER IF EXISTS "{fts_name}_au";
                    DROP TABLE IF EXISTS {fts_ident};
                    CREATE VIRTUAL TABLE {fts_ident} USING fts5({cols_joined}, content='{phys}', content_rowid='rowid');
                    INSERT INTO {fts_ident}(rowid, {cols_joined}) SELECT rowid, {cols_joined} FROM {phys_ident};
                    CREATE TRIGGER "{fts_name}_ai" AFTER INSERT ON {phys_ident} BEGIN
                        INSERT INTO {fts_ident}(rowid, {cols_joined}) VALUES (new.rowid, {new_vals});
                    END;
                    CREATE TRIGGER "{fts_name}_ad" AFTER DELETE ON {phys_ident} BEGIN
                        INSERT INTO {fts_ident}({fts_ident}, rowid, {cols_joined}) VALUES ('delete', old.rowid, {old_vals});
                    END;
                    CREATE TRIGGER "{fts_name}_au" AFTER UPDATE ON {phys_ident} BEGIN
                        INSERT INTO {fts_ident}({fts_ident}, rowid, {cols_joined}) VALUES ('delete', old.rowid, {old_vals});
                        INSERT INTO {fts_ident}(rowid, {cols_joined}) VALUES (new.rowid, {new_vals});
                    END;
                    "#,
                    phys = tm.physical_name.replace('\'', "''"),
                    new_vals = new_cols_sql.join(", "),
                    old_vals = old_cols_sql.join(", "),
                );
                self.conn
                    .execute_batch(&sql)
                    .map_err(|e| self.map_sqlite_err(e))?;
                create_fulltext_index_meta(
                    &self.conn,
                    tm.object_id,
                    1,
                    catalog.as_deref(),
                    &idx_cols,
                    &fts_name,
                )?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropFullTextIndex { table } => {
                let tm = self.resolve_user_table(table)?;
                if let Some(ft) = find_fulltext_index(&self.conn, tm.object_id)? {
                    let fts = &ft.fts_table_name;
                    let _ = self.conn.execute_batch(&format!(
                        r#"
                        DROP TRIGGER IF EXISTS "{fts}_ai";
                        DROP TRIGGER IF EXISTS "{fts}_ad";
                        DROP TRIGGER IF EXISTS "{fts}_au";
                        DROP TABLE IF EXISTS "{}";
                        "#,
                        fts.replace('"', "\"\"")
                    ));
                    drop_fulltext_index_meta(&self.conn, tm.object_id)?;
                }
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateSpatialIndex {
                name,
                table,
                column,
            } => {
                self.exec_create_spatial_index(name, table, column)?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateMessageType { name, validation } => {
                self.exec_create_message_type(name, validation)?;
                Ok(FlowSignal::None)
            }
            Stmt::DropMessageType { name } => {
                self.exec_drop_message_type(name)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateContract { name, .. } => {
                self.exec_create_contract(name)?;
                Ok(FlowSignal::None)
            }
            Stmt::DropContract { name } => {
                self.exec_drop_contract(name)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateQueue {
                name,
                activation_status,
                activation_proc,
                max_readers,
            } => {
                self.exec_create_queue(
                    name,
                    *activation_status,
                    activation_proc.as_ref(),
                    *max_readers,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::AlterQueue {
                name,
                activation_status,
                activation_proc,
                max_readers,
            } => {
                self.exec_alter_queue(
                    name,
                    *activation_status,
                    activation_proc.as_ref(),
                    *max_readers,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::DropQueue { name } => {
                self.exec_drop_queue(name)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateUser { name, login } => {
                crate::security::check_access_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_create_user(&self.conn, name, login.as_deref())?;
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::DropUser { name, if_exists } => {
                crate::security::check_access_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_drop_user(&self.conn, name, *if_exists)?;
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::AlterUser {
                name,
                new_name,
                default_schema,
            } => {
                crate::security::check_access_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_alter_user(
                    &self.conn,
                    name,
                    new_name.as_deref(),
                    default_schema.as_ref().map(|o| o.as_deref()),
                )?;
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::CreateRole { name } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_create_role(&self.conn, name)?;
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::DropRole { name, if_exists } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_drop_role(&self.conn, name, *if_exists)?;
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::AlterRole { role, add, member } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_alter_role(&self.conn, role, *add, member)?;
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::CreateApplicationRole { .. }
            | Stmt::AlterApplicationRole { .. }
            | Stmt::DropApplicationRole { .. } => self.exec_crypto_or_approle_stmt(stmt, outputs),
            Stmt::CreateServerRole {
                name,
                authorization,
            } => {
                if !self.is_current_principal_sysadmin() {
                    return Err(SqlError::new(
                        15247,
                        16,
                        1,
                        "User does not have permission to perform this action.",
                    ));
                }
                self.instance
                    .create_server_role(name, authorization.as_deref())?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::DropServerRole { name, if_exists } => {
                if !self.is_current_principal_sysadmin() {
                    return Err(SqlError::new(
                        15247,
                        16,
                        1,
                        "User does not have permission to perform this action.",
                    ));
                }
                self.instance.drop_server_role(name, *if_exists)?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::AlterServerRole { role, add, member } => {
                if !self.is_current_principal_sysadmin() {
                    return Err(SqlError::new(
                        15247,
                        16,
                        1,
                        "User does not have permission to perform this action.",
                    ));
                }
                self.instance
                    .alter_server_role_member(role, *add, member)?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::PermissionStmt {
                kind,
                permissions,
                target,
                principal,
            } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                if let Err(err) = crate::security::exec_permission_stmt(
                    &self.conn,
                    kind,
                    permissions,
                    target.as_ref(),
                    principal,
                ) && !(err.number == 15151
                    && target.is_none()
                    && self.instance.login_exists(principal))
                {
                    return Err(err);
                }
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::ExecuteAsUser(user) => {
                if user.is_empty() {
                    outputs.push(ExecOutput::RowCount {
                        count: 0,
                        is_select: false,
                    });
                    return Ok(FlowSignal::None);
                }
                if !crate::security::user_exists(&self.conn, user)? {
                    return Err(SqlError::new(
                        15517,
                        16,
                        1,
                        format!(
                            "Cannot execute as the database principal because the principal \"{user}\" does not exist, this type of principal cannot be impersonated, or you do not have permission."
                        ),
                    ));
                }
                self.user_stack.push(user.clone());
                self.sync_runtime_user();
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::Revert => {
                self.user_stack.pop();
                self.sync_runtime_user();
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::Checkpoint => {
                let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                if !self.nocount {
                    outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                }
                Ok(FlowSignal::None)
            }
            Stmt::CreateSecurityPolicy {
                name,
                predicate_func,
                predicate_arg_col,
                target,
                enabled,
            } => {
                crate::security::exec_create_security_policy(
                    &self.conn,
                    name,
                    predicate_func,
                    predicate_arg_col,
                    target,
                    *enabled,
                )?;
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::DropSecurityPolicy { name, if_exists } => {
                crate::security::exec_drop_security_policy(&self.conn, name, *if_exists)?;
                outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                Ok(FlowSignal::None)
            }
            Stmt::XmlModifyVar { var, dml } => {
                let key = var.to_ascii_lowercase();
                let Some((ty, cur)) = self.vars.get(&key).cloned() else {
                    return Err(SqlError::undeclared_variable(&format!("@{var}")));
                };
                if !cur.is_null() {
                    let vars_map = self.collect_xml_vars();
                    let next_xml = pockettsql_catalog::xml::xml_modify(
                        &cur.to_display_string(),
                        dml,
                        &vars_map,
                    )
                    .map_err(|e| SqlError::internal(format!("XML modify error: {e}")))?;
                    self.vars.insert(key, (ty, SqlValue::String(next_xml)));
                }
                Ok(FlowSignal::None)
            }
            Stmt::CreateService {
                name,
                queue,
                contracts,
            } => {
                self.exec_create_service(name, queue, contracts)?;
                Ok(FlowSignal::None)
            }
            Stmt::DropService { name } => {
                self.exec_drop_service(name)?;
                Ok(FlowSignal::None)
            }
            Stmt::BeginDialog {
                handle_var,
                from_service,
                to_service,
                contract,
            } => {
                self.exec_begin_dialog(
                    handle_var,
                    from_service,
                    to_service,
                    contract.as_deref(),
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::SendOnConversation {
                handle,
                message_type,
                body,
            } => {
                self.exec_send_on_conversation(handle, message_type.as_deref(), body.as_ref())?;
                Ok(FlowSignal::None)
            }
            Stmt::ReceiveFromQueue {
                top,
                items,
                queue,
                into_table,
                timeout_ms,
            } => {
                self.exec_receive_from_queue(
                    top.as_ref(),
                    items,
                    queue,
                    into_table.as_deref(),
                    timeout_ms.as_ref(),
                    outputs,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::EndConversation { handle } => {
                self.exec_end_conversation(handle)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateTypeTable {
                name,
                columns,
                constraints,
            } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let ddl = table_type_to_synth_ddl(&self.conn, columns, constraints)?;
                let json = serde_json::json!({ "ddl": ddl }).to_string();
                create_table_type(&self.conn, schema, name.table_name(), &json)?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateTypeAlias {
                name,
                base_type,
                nullable,
            } => {
                let schema = name.schema_name().unwrap_or("dbo");
                create_alias_type(&self.conn, schema, name.table_name(), base_type, *nullable)?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropType { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let tname = name.table_name();
                if !drop_alias_type(&self.conn, schema, tname)? {
                    drop_table_type(&self.conn, schema, tname, *if_exists)?;
                }
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreateSynonym { name, target } => {
                let schema = name.schema_name().unwrap_or("dbo");
                create_synonym(&self.conn, schema, name.table_name(), &target.display())?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropSynonym { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                drop_synonym(&self.conn, schema, name.table_name(), *if_exists)?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::CreatePartitionFunction {
                name,
                input_type,
                range_right,
                values,
            } => {
                let mut evals: Vec<(Option<f64>, String)> = Vec::with_capacity(values.len());
                for ve in values {
                    let v = self.eval_expr_typed(ve, Some(input_type))?;
                    let num = match &v {
                        SqlValue::TinyInt(u) => Some(*u as f64),
                        SqlValue::SmallInt(s) => Some(*s as f64),
                        SqlValue::Int(i) => Some(*i as f64),
                        SqlValue::BigInt(b) => Some(*b as f64),
                        SqlValue::Real(f) => Some(*f as f64),
                        SqlValue::Float(f) => Some(*f),
                        SqlValue::Decimal(d) => d.to_string().parse::<f64>().ok(),
                        _ => None,
                    };
                    evals.push((num, v.to_display_string()));
                }
                evals.sort_by(|a, b| match (a.0, b.0) {
                    (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
                    _ => a.1.cmp(&b.1),
                });
                let fanout = (evals.len() + 1) as i32;
                let right_flag = i32::from(*range_right);
                self.conn
                    .execute(
                        "INSERT INTO __sys_partition_functions (name, type_name, boundary_value_on_right, fanout) VALUES (?1, ?2, ?3, ?4)",
                        params![name, input_type.sql_server_name(), right_flag, fanout],
                    )
                    .map_err(|e| self.map_sqlite_err(e))?;
                let fid = self.conn.last_insert_rowid();
                for (idx, (num, txt)) in evals.into_iter().enumerate() {
                    self.conn
                        .execute(
                            "INSERT INTO __sys_partition_range_values (function_id, boundary_id, value_num, value_text) VALUES (?1, ?2, ?3, ?4)",
                            params![fid, (idx + 1) as i32, num, txt],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
                Ok(FlowSignal::None)
            }
            Stmt::DropPartitionFunction { name } => {
                let fid_opt: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT function_id FROM __sys_partition_functions WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                        params![name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                if let Some(fid) = fid_opt {
                    self.conn
                        .execute(
                            "DELETE FROM __sys_partition_range_values WHERE function_id = ?1",
                            params![fid],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                    self.conn
                        .execute(
                            "DELETE FROM __sys_partition_functions WHERE function_id = ?1",
                            params![fid],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
                Ok(FlowSignal::None)
            }
            Stmt::CreatePartitionScheme {
                name,
                function_name,
                filegroups,
            } => {
                let fid: i64 = self
                    .conn
                    .query_row(
                        "SELECT function_id FROM __sys_partition_functions WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                        params![function_name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?
                    .ok_or_else(|| SqlError::invalid_object(function_name))?;
                let fg_json = serde_json::to_string(filegroups).unwrap_or_else(|_| "[]".into());
                self.conn
                    .execute(
                        "INSERT INTO __sys_partition_schemes (name, function_id, filegroups_json) VALUES (?1, ?2, ?3)",
                        params![name, fid, fg_json],
                    )
                    .map_err(|e| self.map_sqlite_err(e))?;
                Ok(FlowSignal::None)
            }
            Stmt::DropPartitionScheme { name } => {
                self.conn
                    .execute(
                        "DELETE FROM __sys_partition_schemes WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                        params![name],
                    )
                    .map_err(|e| self.map_sqlite_err(e))?;
                Ok(FlowSignal::None)
            }
            Stmt::AlterPartitionFunction {
                name,
                split_value,
                merge_value,
            } => {
                let pf: Option<(i64, String, i32)> = self
                    .conn
                    .query_row(
                        "SELECT function_id, type_name, boundary_value_on_right FROM __sys_partition_functions WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                        params![name],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                let Some((fid, _ty_name, _)) = pf else {
                    return Err(SqlError::invalid_object(name));
                };
                let mut cur_rows: Vec<(Option<f64>, String)> = {
                    let mut st = self
                        .conn
                        .prepare(
                            "SELECT value_num, value_text FROM __sys_partition_range_values WHERE function_id = ?1 ORDER BY boundary_id",
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    st.query_map(params![fid], |r| Ok((r.get(0)?, r.get(1)?)))
                        .map_err(|e| SqlError::internal(e.to_string()))?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| SqlError::internal(e.to_string()))?
                };
                let eval_num_txt = |v: &SqlValue| -> (Option<f64>, String) {
                    let num = match v {
                        SqlValue::TinyInt(u) => Some(*u as f64),
                        SqlValue::SmallInt(s) => Some(*s as f64),
                        SqlValue::Int(i) => Some(*i as f64),
                        SqlValue::BigInt(b) => Some(*b as f64),
                        SqlValue::Real(f) => Some(*f as f64),
                        SqlValue::Float(f) => Some(*f),
                        SqlValue::Decimal(d) => d.to_string().parse::<f64>().ok(),
                        _ => None,
                    };
                    (num, v.to_display_string())
                };
                if let Some(se) = split_value {
                    let v = self.eval_expr_typed(se, None)?;
                    let (num, txt) = eval_num_txt(&v);
                    if cur_rows.iter().any(|(_, t)| t.eq_ignore_ascii_case(&txt)) {
                        return Err(SqlError::new(
                            7727,
                            16,
                            1,
                            format!("Cannot alter partition function '{name}' because boundary value '{txt}' already exists."),
                        ));
                    }
                    cur_rows.push((num, txt));
                }
                if let Some(me) = merge_value {
                    let v = self.eval_expr_typed(me, None)?;
                    let (_num, txt) = eval_num_txt(&v);
                    let before = cur_rows.len();
                    cur_rows.retain(|(_, t)| !t.eq_ignore_ascii_case(&txt));
                    if cur_rows.len() == before {
                        return Err(SqlError::new(
                            7717,
                            16,
                            1,
                            format!("Boundary value '{txt}' does not exist in partition function '{name}'."),
                        ));
                    }
                }
                cur_rows.sort_by(|a, b| match (a.0, b.0) {
                    (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
                    _ => a.1.cmp(&b.1),
                });
                self.conn
                    .execute(
                        "DELETE FROM __sys_partition_range_values WHERE function_id = ?1",
                        params![fid],
                    )
                    .map_err(|e| self.map_sqlite_err(e))?;
                for (idx, (num, txt)) in cur_rows.iter().enumerate() {
                    self.conn
                        .execute(
                            "INSERT INTO __sys_partition_range_values (function_id, boundary_id, value_num, value_text) VALUES (?1, ?2, ?3, ?4)",
                            params![fid, (idx + 1) as i32, num, txt],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
                let fanout = (cur_rows.len() + 1) as i32;
                self.conn
                    .execute(
                        "UPDATE __sys_partition_functions SET fanout = ?1 WHERE function_id = ?2",
                        params![fanout, fid],
                    )
                    .map_err(|e| self.map_sqlite_err(e))?;
                Ok(FlowSignal::None)
            }
            Stmt::AlterPartitionScheme { name, next_used } => {
                let cur_json: Option<String> = self
                    .conn
                    .query_row(
                        "SELECT filegroups_json FROM __sys_partition_schemes WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                        params![name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                let Some(raw) = cur_json else {
                    return Err(SqlError::invalid_object(name));
                };
                if let Some(fg) = next_used {
                    let mut list: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
                    list.push(fg.clone());
                    let next = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
                    self.conn
                        .execute(
                            "UPDATE __sys_partition_schemes SET filegroups_json = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                            params![next, name],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
                Ok(FlowSignal::None)
            }
            Stmt::TruncateTable { name } => {
                let tm = self.resolve_user_table(name)?;
                let fk_ref: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT 1 FROM __sys_fks WHERE referenced_object_id = ?1 AND parent_object_id != ?1 LIMIT 1",
                        params![tm.object_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                if fk_ref.is_some() {
                    return Err(SqlError::new(
                        4712,
                        16,
                        1,
                        format!(
                            "Cannot truncate table '{}' because it is being referenced by a FOREIGN KEY constraint.",
                            name.display()
                        ),
                    ));
                }
                self.conn
                    .execute(&format!("DELETE FROM {}", sqlite_ident(&tm.physical_name)), [])
                    .map_err(|e| self.map_sqlite_err(e))?;
                let _ = self.conn.execute(
                    "DELETE FROM sqlite_sequence WHERE name = ?1",
                    params![tm.physical_name],
                );
                self.rowcount = 0;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DbccCheckIdent {
                table,
                reseed,
                noreseed,
            } => {
                let tm = self.resolve_user_table(table)?;
                let cur_seq: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT seq FROM sqlite_sequence WHERE name = ?1",
                        params![tm.physical_name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                let mut cur_val = cur_seq.unwrap_or(0);
                if let Some(new_val) = reseed {
                    let exists: Option<String> = self
                        .conn
                        .query_row(
                            "SELECT name FROM sqlite_sequence WHERE name = ?1",
                            params![tm.physical_name],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| self.map_sqlite_err(e))?;
                    if exists.is_some() {
                        self.conn
                            .execute(
                                "UPDATE sqlite_sequence SET seq = ?1 WHERE name = ?2",
                                params![new_val, tm.physical_name],
                            )
                            .map_err(|e| self.map_sqlite_err(e))?;
                    } else {
                        self.conn
                            .execute(
                                "INSERT INTO sqlite_sequence (name, seq) VALUES (?1, ?2)",
                                params![tm.physical_name, new_val],
                            )
                            .map_err(|e| self.map_sqlite_err(e))?;
                    }
                    cur_val = *new_val;
                } else if !noreseed
                    && let Some(id_col) = tm.columns.iter().find(|c| c.is_identity)
                {
                    let max_id: Option<i64> = self
                        .conn
                        .query_row(
                            &format!(
                                "SELECT MAX({}) FROM {}",
                                sqlite_ident(&id_col.name),
                                sqlite_ident(&tm.physical_name)
                            ),
                            [],
                            |r| r.get(0),
                        )
                        .ok()
                        .flatten();
                    if let Some(m) = max_id {
                        cur_val = m;
                    }
                }
                outputs.push(ExecOutput::Message(format!(
                    "Checking identity information: current identity value '{cur_val}'."
                )));
                Ok(FlowSignal::None)
            }
            Stmt::Dbcc(dbcc_stmt) => {
                self.exec_dbcc(dbcc_stmt, outputs)?;
                Ok(FlowSignal::None)
            }
            Stmt::BulkInsert {
                table,
                path,
                field_terminator,
                row_terminator,
                first_row,
                last_row,
                keep_nulls,
            } => {
                self.exec_bulk_insert_file(
                    table,
                    path,
                    field_terminator,
                    row_terminator,
                    *first_row,
                    *last_row,
                    *keep_nulls,
                    outputs,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::Label(_) => Ok(FlowSignal::None),
            Stmt::Goto(label) => Ok(FlowSignal::Goto(label.clone())),
            Stmt::WaitForDelay(expr) => {
                let s = self.eval_expr_typed(expr, None)?.to_display_string();
                let ms = parse_waitfor_delay_ms(&s);
                let mut elapsed = 0u64;
                while elapsed < ms {
                    if self.cancel_flag.load(Ordering::Relaxed) {
                        return Err(SqlError::new(
                            0,
                            11,
                            0,
                            "A severe error occurred on the current command. Operation cancelled by user.",
                        ));
                    }
                    let step = (ms - elapsed).min(20);
                    std::thread::sleep(std::time::Duration::from_millis(step));
                    elapsed += step;
                }
                Ok(FlowSignal::None)
            }
            Stmt::WaitForTime(expr) => {
                let s = self.eval_expr_typed(expr, None)?.to_display_string();
                let ms = compute_waitfor_time_ms(&s)?;
                let mut elapsed = 0u64;
                while elapsed < ms {
                    if self.cancel_flag.load(Ordering::Relaxed) {
                        return Err(SqlError::new(
                            0,
                            11,
                            0,
                            "A severe error occurred on the current command. Operation cancelled by user.",
                        ));
                    }
                    let step = (ms - elapsed).min(20);
                    std::thread::sleep(std::time::Duration::from_millis(step));
                    elapsed += step;
                }
                Ok(FlowSignal::None)
            }
            Stmt::DeclareTable {
                name,
                columns,
                constraints,
            } => {
                let full_name = if name.starts_with('@') {
                    name.clone()
                } else {
                    format!("@{name}")
                };
                self.create_temp_table(&full_name, columns, constraints, false)?;
                Ok(FlowSignal::None)
            }
            Stmt::Declare(decls) => {
                for d in decls {
                    if let Some(tt_obj) = &d.table_type {
                        if let Some(base_ty) = self.resolve_alias_obj(tt_obj)? {
                            let val = if let Some(expr) = &d.init {
                                self.eval_expr_typed(expr, Some(&base_ty))?
                            } else {
                                SqlValue::Null
                            };
                            self.vars.insert(d.name.to_ascii_lowercase(), (base_ty, val));
                        } else {
                            self.create_var_from_table_type(&d.name, tt_obj)?;
                        }
                    } else {
                        let (eff_ty, _) = resolve_sql_type_alias(&self.conn, &d.sql_type)?;
                        let val = if let Some(expr) = &d.init {
                            self.eval_expr_typed(expr, Some(&eff_ty))?
                        } else {
                            SqlValue::Null
                        };
                        self.vars.insert(d.name.to_ascii_lowercase(), (eff_ty, val));
                    }
                }
                Ok(FlowSignal::None)
            }
            Stmt::SetVar { name, op, value } => {
                let key = name.to_ascii_lowercase();
                let Some((ty, cur)) = self.vars.get(&key).cloned() else {
                    return Err(SqlError::undeclared_variable(&format!("@{name}")));
                };
                let rhs = self.eval_expr_typed(value, Some(&ty))?;
                let next = apply_assign_op(*op, cur, rhs, &ty)?;
                self.vars.insert(key, (ty, next));
                Ok(FlowSignal::None)
            }
            Stmt::SelectAssign(sa) => {
                let assigned_names: Vec<String> = sa
                    .assignments
                    .iter()
                    .map(|(n, _, _)| n.to_ascii_lowercase())
                    .collect();
                let is_self_ref = !sa.from.is_empty()
                    && sa
                        .assignments
                        .iter()
                        .any(|(_, _, e)| expr_references_any_var(e, &assigned_names));
                if is_self_ref {
                    for (var_name, _, _) in &sa.assignments {
                        if !self.vars.contains_key(&var_name.to_ascii_lowercase()) {
                            return Err(SqlError::undeclared_variable(&format!("@{var_name}")));
                        }
                    }
                    let mut col_proj: Vec<Expr> = Vec::new();
                    let rewritten_rhs: Vec<Expr> = sa
                        .assignments
                        .iter()
                        .map(|(_, _, e)| {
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
                            having: sa.having.clone(),
                            window_defs: Vec::new(),
                        }),
                        order_by: sa.order_by.clone(),
                        offset: sa.offset.clone(),
                        fetch: sa.fetch.clone(),
                        for_json: None,
                        for_xml: None,
                        max_recursion: None,
                        query_hints: Default::default(),
                    };
                    let (sel_rewritten, mstvf_temps) = self.materialize_mstvfs_in_select(&sel)?;
                    let eff_sel = sel_rewritten.as_ref().unwrap_or(&sel);
                    let bound = bind_select(eff_sel, &self.conn, self);
                    let rs_res = bound.and_then(|b| self.run_bound_query(&b));
                    self.drop_mstvf_temps(&mstvf_temps);
                    let rs = rs_res?;
                    self.rowcount = rs.rows.len() as i32;
                    let loop_res: Result<(), SqlError> = (|| {
                        for row in rs.rows {
                            for (idx, val) in row.into_iter().enumerate() {
                                let tk = format!("__sa_{idx}");
                                self.vars.insert(tk, (val.default_type(), val));
                            }
                            for ((var_name, op, _), rw_e) in
                                sa.assignments.iter().zip(rewritten_rhs.iter())
                            {
                                let key = var_name.to_ascii_lowercase();
                                let Some((ty, cur)) = self.vars.get(&key).cloned() else {
                                    return Err(SqlError::undeclared_variable(&format!(
                                        "@{var_name}"
                                    )));
                                };
                                let rhs = self.eval_expr_typed(rw_e, Some(&ty))?;
                                let next = apply_assign_op(*op, cur, rhs, &ty)?;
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
                    .map(|(_, _, e)| SelectItem::Expr {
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
                        having: sa.having.clone(),
                        window_defs: Vec::new(),
                    }),
                    order_by: sa.order_by.clone(),
                    offset: sa.offset.clone(),
                    fetch: sa.fetch.clone(),
                    for_json: None,
                    for_xml: None,
                    max_recursion: None,
                    query_hints: Default::default(),
                };
                let (sel_rewritten, mstvf_temps) = self.materialize_mstvfs_in_select(&sel)?;
                let eff_sel = sel_rewritten.as_ref().unwrap_or(&sel);
                let bound = bind_select(eff_sel, &self.conn, self);
                let rs_res = bound.and_then(|b| self.run_bound_query(&b));
                self.drop_mstvf_temps(&mstvf_temps);
                let rs = rs_res?;
                self.rowcount = rs.rows.len() as i32;
                for row in rs.rows {
                    for ((var_name, op, _), val) in sa.assignments.iter().zip(row.into_iter()) {
                        let key = var_name.to_ascii_lowercase();
                        let Some((ty, cur)) = self.vars.get(&key).cloned() else {
                            return Err(SqlError::undeclared_variable(&format!("@{var_name}")));
                        };
                        let coerced = coerce_value(val, &ty)?;
                        let next = apply_assign_op(*op, cur, coerced, &ty)?;
                        self.vars.insert(key, (ty, next));
                    }
                }
                Ok(FlowSignal::None)
            }
            Stmt::SetOption(opt) => {
                let on = opt.value.eq_ignore_ascii_case("ON");
                if opt.option.eq_ignore_ascii_case("NOCOUNT") {
                    self.nocount = on;
                } else if opt.option.eq_ignore_ascii_case("XACT_ABORT") {
                    self.xact_abort = on;
                } else if opt.option.eq_ignore_ascii_case("FMTONLY") {
                    self.fmtonly = on;
                } else if opt.option.eq_ignore_ascii_case("IMPLICIT_TRANSACTIONS") {
                    self.implicit_transactions = on;
                } else if opt.option.eq_ignore_ascii_case("ANSI_NULLS") {
                    self.ansi_nulls = on;
                    self.sync_runtime_set_options();
                } else if opt.option.eq_ignore_ascii_case("CONCAT_NULL_YIELDS_NULL") {
                    self.concat_null_yields_null = on;
                    self.sync_runtime_set_options();
                } else if opt.option.eq_ignore_ascii_case("QUOTED_IDENTIFIER") {
                    self.quoted_identifier = on;
                    self.sync_runtime_set_options();
                } else if opt.option.eq_ignore_ascii_case("ARITHABORT") {
                    self.arithabort = on;
                    self.sync_runtime_set_options();
                } else if opt.option.eq_ignore_ascii_case("ARITHIGNORE") {
                    self.arithignore = on;
                    self.sync_runtime_set_options();
                } else if opt.option.eq_ignore_ascii_case("ANSI_WARNINGS") {
                    self.ansi_warnings = on;
                    self.sync_runtime_set_options();
                } else if opt.option.eq_ignore_ascii_case("ANSI_PADDING") {
                    self.ansi_padding = on;
                    self.sync_runtime_set_options();
                } else if opt.option.eq_ignore_ascii_case("ANSI_NULL_DFLT_ON") {
                    self.ansi_null_dflt_on = on;
                } else if opt.option.eq_ignore_ascii_case("CURSOR_CLOSE_ON_COMMIT") {
                    self.cursor_close_on_commit = on;
                } else if opt.option.eq_ignore_ascii_case("NUMERIC_ROUNDABORT") {
                    self.numeric_roundabort = on;
                    self.sync_runtime_set_options();
                } else if opt.option.eq_ignore_ascii_case("PARSEONLY") {
                    self.parseonly = on;
                } else if opt.option.eq_ignore_ascii_case("NOEXEC") {
                    self.noexec = on;
                } else if opt.option.eq_ignore_ascii_case("ANSI_DEFAULTS") {
                    self.ansi_nulls = on;
                    self.ansi_null_dflt_on = on;
                    self.ansi_padding = on;
                    self.ansi_warnings = on;
                    self.cursor_close_on_commit = on;
                    self.implicit_transactions = on;
                    self.quoted_identifier = on;
                    self.sync_runtime_set_options();
                } else if opt.option.eq_ignore_ascii_case("ROWCOUNT") {
                    let n = if let Some(expr) = &opt.value_expr {
                        let v = self.eval_expr_typed(expr, Some(&SqlType::BigInt))?;
                        sql_value_as_i64(&v).ok_or_else(|| {
                            SqlError::syntax("Incorrect syntax near SET ROWCOUNT.", 1)
                        })?
                    } else {
                        opt.value.trim().parse::<i64>().unwrap_or(0)
                    };
                    if n < 0 {
                        return Err(SqlError::new(
                            195,
                            15,
                            10,
                            "SET ROWCOUNT value must be >= 0.",
                        ));
                    }
                    self.rowcount_limit = n;
                } else if opt.option.eq_ignore_ascii_case("DATEFIRST") {
                    let df = if let Some(expr) = &opt.value_expr {
                        let v = self.eval_expr_typed(expr, Some(&SqlType::Int))?;
                        sql_value_as_i64(&v).unwrap_or(0) as i32
                    } else {
                        opt.value.trim().parse::<i32>().unwrap_or(0)
                    };
                    if !(1..=7).contains(&df) {
                        return Err(SqlError::new(
                            1091,
                            16,
                            1,
                            format!("Cannot use the DATEFIRST value {df}; must be between 1 and 7."),
                        ));
                    }
                    self.datefirst = df;
                } else if opt.option.eq_ignore_ascii_case("DATEFORMAT") {
                    let resolved = if let Some(var_name) = opt.value.strip_prefix('@') {
                        self.vars
                            .get(&var_name.to_ascii_lowercase())
                            .filter(|(_, v)| !v.is_null())
                            .map(|(_, v)| v.to_display_string())
                            .unwrap_or_default()
                    } else {
                        opt.value.clone()
                    }
                    .trim()
                    .to_ascii_lowercase();
                    if !matches!(
                        resolved.as_str(),
                        "mdy" | "dmy" | "ymd" | "ydm" | "myd" | "dym"
                    ) {
                        return Err(SqlError::new(
                            2931,
                            16,
                            1,
                            format!("The dateformat value '{resolved}' is invalid."),
                        ));
                    }
                    self.dateformat = resolved;
                } else if opt.option.eq_ignore_ascii_case("CONTEXT_INFO") {
                    let bytes = if let Some(expr) = &opt.value_expr {
                        let v = self.eval_expr_typed(expr, Some(&SqlType::VarBinary(Some(128))))?;
                        match v {
                            SqlValue::Null => None,
                            SqlValue::Binary(b) => Some(b.into_iter().take(128).collect()),
                            other => {
                                let b = other.to_display_string().into_bytes();
                                Some(b.into_iter().take(128).collect())
                            }
                        }
                    } else {
                        None
                    };
                    self.context_info = bytes;
                } else if opt.option.eq_ignore_ascii_case("STATISTICS IO") {
                    self.stats_io = on;
                } else if opt.option.eq_ignore_ascii_case("STATISTICS TIME") {
                    self.stats_time = on;
                } else if opt.option.eq_ignore_ascii_case("SHOWPLAN_TEXT") {
                    self.showplan_text = on;
                } else if opt.option.eq_ignore_ascii_case("SHOWPLAN_XML") {
                    self.showplan_xml = on;
                } else if opt.option.eq_ignore_ascii_case("SHOWPLAN_ALL") {
                    self.showplan_all = on;
                } else if opt.option.eq_ignore_ascii_case("TEXTSIZE") {
                    let n = if let Some(expr) = &opt.value_expr {
                        let v = self.eval_expr_typed(expr, Some(&SqlType::BigInt))?;
                        sql_value_as_i64(&v).unwrap_or(-1)
                    } else {
                        opt.value.trim().parse::<i64>().unwrap_or(-1)
                    };
                    self.textsize = if n <= 0 { 2_147_483_647 } else { n.min(2_147_483_647) };
                    self.sync_runtime_set_options();
                } else if opt.option.eq_ignore_ascii_case("IDENTITY_INSERT") {
                    let Some(ref tbl_name) = opt.target_table else {
                        return Err(SqlError::syntax("SET IDENTITY_INSERT requires a table name.", 1));
                    };
                    let tm = self.resolve_user_table(tbl_name).map_err(|_| {
                        SqlError::new(
                            1088,
                            16,
                            7,
                            format!(
                                "Cannot find the object \"{}\" because it does not exist or you do not have permissions.",
                                tbl_name.display()
                            ),
                        )
                    })?;
                    if !tm.columns.iter().any(|c| c.is_identity) {
                        return Err(SqlError::new(
                            8106,
                            16,
                            1,
                            format!(
                                "Table '{}' does not have the identity property. Cannot perform SET operation.",
                                tm.table_name
                            ),
                        ));
                    }
                    let canon_key = format!(
                        "{}.{}.{}",
                        self.current_db_lower,
                        tm.schema_name.to_ascii_lowercase(),
                        tm.table_name.to_ascii_lowercase()
                    );
                    if on {
                        if let Some(ref existing) = self.identity_insert_table
                            && existing != &canon_key
                        {
                            return Err(SqlError::new(
                                8107,
                                16,
                                1,
                                format!(
                                    "IDENTITY_INSERT is already ON for table '{existing}'. Cannot perform SET operation for table '{canon_key}'."
                                ),
                            ));
                        }
                        self.identity_insert_table = Some(canon_key);
                    } else if self.identity_insert_table.as_deref() == Some(canon_key.as_str()) {
                        self.identity_insert_table = None;
                    }
                } else if opt.option.eq_ignore_ascii_case("MAX_CONNECTIONS") {
                    return Err(SqlError::new(
                        195,
                        15,
                        1,
                        "'MAX_CONNECTIONS' is not a recognized SET option.",
                    ));
                } else if opt.option.eq_ignore_ascii_case("DEADLOCK_PRIORITY") {
                    let prio: i8 = if let Some(expr) = &opt.value_expr {
                        match expr {
                            Expr::Ident(s) => match s.to_ascii_uppercase().as_str() {
                                "LOW" => -5,
                                "NORMAL" => 0,
                                "HIGH" => 5,
                                _ => {
                                    return Err(SqlError::new(
                                        1018,
                                        15,
                                        1,
                                        format!("Incorrect syntax near '{s}'."),
                                    ));
                                }
                            },
                            _ => {
                                let v = self.eval_expr_typed(expr, Some(&SqlType::SqlVariant))?;
                                match v {
                                    SqlValue::String(s) => match s.trim().to_ascii_uppercase().as_str() {
                                        "LOW" => -5,
                                        "NORMAL" => 0,
                                        "HIGH" => 5,
                                        other => {
                                            return Err(SqlError::new(
                                                1018,
                                                15,
                                                1,
                                                format!("The value '{other}' is not valid for SET DEADLOCK_PRIORITY."),
                                            ));
                                        }
                                    },
                                    other => {
                                        let n = sql_value_as_i64(&other).ok_or_else(|| {
                                            SqlError::new(1018, 15, 1, "Invalid DEADLOCK_PRIORITY value.")
                                        })?;
                                        if !(-10..=10).contains(&n) {
                                            return Err(SqlError::new(
                                                1018,
                                                15,
                                                1,
                                                "DEADLOCK_PRIORITY integer value must be between -10 and 10.",
                                            ));
                                        }
                                        n as i8
                                    }
                                }
                            }
                        }
                    } else {
                        match opt.value.trim().to_ascii_uppercase().as_str() {
                            "LOW" => -5,
                            "NORMAL" => 0,
                            "HIGH" => 5,
                            s => {
                                let n = s.parse::<i64>().map_err(|_| {
                                    SqlError::new(1018, 15, 1, "Invalid DEADLOCK_PRIORITY value.")
                                })?;
                                if !(-10..=10).contains(&n) {
                                    return Err(SqlError::new(
                                        1018,
                                        15,
                                        1,
                                        "DEADLOCK_PRIORITY integer value must be between -10 and 10.",
                                    ));
                                }
                                n as i8
                            }
                        }
                    };
                    self.deadlock_priority = prio;
                    self.instance
                        .lock_manager
                        .set_session_priority(self.session_id, prio);
                } else if opt.option.eq_ignore_ascii_case("TRANSACTION ISOLATION LEVEL") {
                    if let Some(lvl) = IsolationLevel::parse_tsql(&opt.value) {
                        self.isolation_level = lvl;
                    }
                } else if opt.option.eq_ignore_ascii_case("LOCK_TIMEOUT") {
                    let ms = if let Some(expr) = &opt.value_expr {
                        let v = self.eval_expr_typed(expr, Some(&SqlType::Int))?;
                        sql_value_as_i64(&v).unwrap_or(-1)
                    } else {
                        opt.value.trim().parse::<i64>().unwrap_or(-1)
                    };
                    self.lock_timeout_ms = ms;
                } else if opt.option.eq_ignore_ascii_case("LANGUAGE") {
                    let resolved = if let Some(var_name) = opt.value.strip_prefix('@') {
                        self.vars
                            .get(&var_name.to_ascii_lowercase())
                            .filter(|(_, v)| !v.is_null())
                            .map(|(_, v)| v.to_display_string())
                            .unwrap_or_default()
                    } else {
                        opt.value.clone()
                    };
                    if !resolved.trim().is_empty() {
                        self.language = resolved;
                    }
                }
                self.sync_runtime_set_options();
                Ok(FlowSignal::None)
            }
            Stmt::If {
                condition,
                then_branch,
                else_branch,
            } => {
                if self.eval_condition(condition)? {
                    self.exec_stmt(then_branch, outputs)
                } else if let Some(el) = else_branch {
                    self.exec_stmt(el, outputs)
                } else {
                    Ok(FlowSignal::None)
                }
            }
            Stmt::While { condition, body } => {
                let mut iter_count = 0usize;
                while self.eval_condition(condition)? {
                    iter_count += 1;
                    if iter_count > 1_000_000 {
                        return Err(SqlError::internal("WHILE loop iteration limit exceeded."));
                    }
                    match self.exec_stmt(body, outputs)? {
                        FlowSignal::None | FlowSignal::Continue => continue,
                        FlowSignal::Break => break,
                        sig @ (FlowSignal::Return(_) | FlowSignal::Goto(_)) => return Ok(sig),
                    }
                }
                Ok(FlowSignal::None)
            }
            Stmt::Break => Ok(FlowSignal::Break),
            Stmt::Continue => Ok(FlowSignal::Continue),
            Stmt::BeginEnd(stmts) => self.exec_stmt_list(stmts, outputs),
            Stmt::TryCatch {
                try_body,
                catch_body,
            } => {
                self.error_origin_proc = None;
                self.try_depth += 1;
                let try_res = self.exec_stmt_list(try_body, outputs);
                self.try_depth -= 1;
                match try_res {
                    Ok(sig) => {
                        self.error_origin_proc = None;
                        Ok(sig)
                    }
                    Err(err) => {
                        self.last_error = err.number;
                        if self.xact_abort && self.trancount > 0 {
                            self.xact_uncommittable = true;
                        }
                        let caught_proc = self
                            .error_origin_proc
                            .take()
                            .or_else(|| self.proc_stack.last().cloned());
                        let prev = self.last_catch_error.replace(err);
                        let prev_proc = std::mem::replace(&mut self.last_catch_procedure, caught_proc);
                        let res = self.exec_stmt_list(catch_body, outputs);
                        self.last_catch_error = prev;
                        self.last_catch_procedure = prev_proc;
                        res
                    }
                }
            }
            Stmt::BeginTran { name } => {
                if self.trancount == 0 {
                    self.outer_tx_name = name.clone();
                }
                self.begin_tx()?;
                Ok(FlowSignal::None)
            }
            Stmt::CommitTran { .. } => {
                self.commit_tx()?;
                Ok(FlowSignal::None)
            }
            Stmt::RollbackTran { name } => {
                if self.in_ddl_trigger && name.is_none() {
                    self.ddl_trigger_rolled_back = true;
                    return Err(SqlError::new(
                        3609,
                        16,
                        1,
                        "The transaction ended in the trigger. The batch has been aborted.",
                    ));
                }
                self.rollback_tx(name.as_deref())?;
                Ok(FlowSignal::None)
            }
            Stmt::SaveTran { name } => {
                self.save_tx(name)?;
                Ok(FlowSignal::None)
            }
            Stmt::Exec(exec_stmt) => {
                self.run_exec_stmt(exec_stmt, outputs)?;
                Ok(FlowSignal::None)
            }
            Stmt::Return(expr) => {
                let val = match expr {
                    Some(e) => Some(self.eval_expr_typed(e, Some(&SqlType::Int))?),
                    None => None,
                };
                Ok(FlowSignal::Return(val))
            }
            Stmt::Print(expr) => {
                let val = self.eval_expr_typed(expr, None)?;
                outputs.push(ExecOutput::Message(val.to_display_string()));
                Ok(FlowSignal::None)
            }
            Stmt::Throw(args) => {
                if let Some((num_e, msg_e, state_e)) = args {
                    let num = self
                        .eval_expr_typed(num_e, Some(&SqlType::Int))?
                        .as_i64()?
                        .unwrap_or(50000) as i32;
                    let msg = self
                        .eval_expr_typed(msg_e, None)?
                        .to_display_string();
                    let state = self
                        .eval_expr_typed(state_e, Some(&SqlType::Int))?
                        .as_i64()?
                        .unwrap_or(1) as u8;
                    Err(SqlError::user_error(num, 16, state, msg))
                } else if let Some(err) = self.last_catch_error.clone() {
                    Err(err)
                } else {
                    Err(SqlError::syntax("THROW outside CATCH block requires arguments.", 1))
                }
            }
            Stmt::RaisError {
                message,
                severity,
                state,
                args,
            } => {
                let raw_val = self.eval_expr_typed(message, None)?;
                let (err_num, is_msg_id, raw_msg) = match &raw_val {
                    SqlValue::TinyInt(n) => (*n as i32, true, String::new()),
                    SqlValue::SmallInt(n) => (*n as i32, true, String::new()),
                    SqlValue::Int(n) => (*n, true, String::new()),
                    SqlValue::BigInt(n) => (*n as i32, true, String::new()),
                    _ => (50000, false, raw_val.to_display_string()),
                };
                let mut eval_args = Vec::with_capacity(args.len());
                for a in args {
                    eval_args.push(self.eval_expr_typed(a, None)?);
                }
                let (def_sev_opt, msg) = if is_msg_id {
                    if let Some((def_sev, tmpl)) = self.instance.lookup_custom_message(err_num) {
                        (Some(def_sev), format_raiserror_message(&tmpl, &eval_args))
                    } else if err_num > 50000 {
                        return Err(SqlError::new(
                            18054,
                            16,
                            1,
                            format!(
                                "Error {err_num} was raised, but no message with that error number was found in sys.messages."
                            ),
                        ));
                    } else if eval_args.is_empty() {
                        (None, format!("Error {err_num}"))
                    } else {
                        let arg_strs: Vec<String> =
                            eval_args.iter().map(|v| v.to_display_string()).collect();
                        (None, format!("Error {err_num}: {}", arg_strs.join(", ")))
                    }
                } else {
                    (None, format_raiserror_message(&raw_msg, &eval_args))
                };
                let sev_i64 = self
                    .eval_expr_typed(severity, Some(&SqlType::Int))?
                    .as_i64()?
                    .unwrap_or(16);
                let sev = if sev_i64 < 0 {
                    def_sev_opt.unwrap_or(16).clamp(0, 25) as u8
                } else {
                    sev_i64.clamp(0, 25) as u8
                };
                let st_i64 = self
                    .eval_expr_typed(state, Some(&SqlType::Int))?
                    .as_i64()?
                    .unwrap_or(1);
                let st = if st_i64 < 0 {
                    1
                } else {
                    st_i64.clamp(0, 255) as u8
                };
                if sev >= 11 {
                    Err(SqlError::user_error(err_num, sev, st, msg))
                } else {
                    outputs.push(ExecOutput::Message(msg));
                    Ok(FlowSignal::None)
                }
            }
        }
    }

    fn run_bound_query(&mut self, bound: &pockettsql_binder::BoundQuery) -> Result<ResultSet, SqlError> {
        if !self.tx_staged_ops.is_empty() {
            self.materialize_tx_to_sqlite()?;
        }
        let mut stmt = self
            .conn
            .prepare_cached(&bound.sql)
            .map_err(|e| self.map_sqlite_err(e))?;
        self.param_scratch.clear();
        for p in &bound.params {
            self.param_scratch.push(sql_value_to_sqlite_param(p));
        }

        let mut rows_iter = stmt
            .query(rusqlite::params_from_iter(self.param_scratch.iter()))
            .map_err(|e| self.map_sqlite_err(e))?;

        let mut rows = Vec::new();
        while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
            let mut vals = Vec::with_capacity(bound.columns.len());
            for (idx, col) in bound.columns.iter().enumerate() {
                let raw = row.get_ref(idx).map_err(|e| self.map_sqlite_err(e))?;
                let extract_ty = if col.crypto_meta.is_some() {
                    &SqlType::VarBinary(Some(8000))
                } else {
                    &col.sql_type
                };
                vals.push(sqlite_value_to_sql_value(raw, extract_ty)?);
            }
            rows.push(vals);
        }

        Ok(ResultSet {
            columns: bound.columns.clone(),
            rows,
        })
    }

    fn run_bound_write(
        &mut self,
        bound: &pockettsql_binder::BoundWrite,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let sqlite_params: Vec<rusqlite::types::Value> = bound
            .params
            .iter()
            .map(sql_value_to_sqlite_param)
            .collect();

        if !bound.output_columns.is_empty() {
            if !self.tx_staged_ops.is_empty() {
                self.materialize_tx_to_sqlite()?;
            }
            let mut stmt = self
                .conn
                .prepare_cached(&bound.sql)
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut rows_iter = stmt
                .query(rusqlite::params_from_iter(sqlite_params.iter()))
                .map_err(|e| self.map_sqlite_err(e))?;

            let mut rows = Vec::new();
            while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let mut vals = Vec::with_capacity(bound.output_columns.len());
                for (idx, col) in bound.output_columns.iter().enumerate() {
                    let raw = row.get_ref(idx).map_err(|e| self.map_sqlite_err(e))?;
                    let extract_ty = if col.crypto_meta.is_some() {
                        &SqlType::VarBinary(Some(8000))
                    } else {
                        &col.sql_type
                    };
                    vals.push(sqlite_value_to_sql_value(raw, extract_ty)?);
                }
                rows.push(vals);
            }
            let count = rows.len() as u64;
            self.rowcount = count as i32;
            if bound.track_identity {
                self.last_identity = Some(self.conn.last_insert_rowid());
            }
            if let Some((into_phys, into_cols)) = &bound.output_into {
                self.insert_rows_into_physical(into_phys, into_cols, &rows)?;
            } else {
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: bound.output_columns.clone(),
                    rows,
                }));
            }
            if !self.nocount {
                outputs.push(ExecOutput::RowCount {
                    count,
                    is_select: false,
                });
            }
        } else {
            let (affected, lid_opt) = if let Some(coord_res) =
                self.try_execute_via_write_coordinator(bound, &sqlite_params)
            {
                let res = coord_res?;
                if let Some(oid) = self.current_dml_target_oid {
                    let db_now = self.current_db();
                    self.instance
                        .snapshot_manager
                        .record_commit(&db_now, &[(oid, "__table__".into())]);
                }
                res
            } else {
                self.acquire_write_logical_locks_and_check_snapshot(bound, &sqlite_params)?;
                if let Some((oid, phys)) = self.can_stage_tx_write(bound) {
                    let count_affected = self.try_count_staged_affected(&phys, bound, &sqlite_params)?;
                    self.tx_staged_ops.push(StagedTxOp::Write(StagedWrite {
                        target_oid: oid,
                        bound: bound.clone(),
                        params: sqlite_params,
                    }));
                    self.tx_has_writes = true;
                    self.rowcount = count_affected as i32;
                    if !self.nocount {
                        outputs.push(ExecOutput::RowCount {
                            count: count_affected as u64,
                            is_select: false,
                        });
                    }
                    return Ok(());
                }
                if self.trancount > 0 && !self.tx_sqlite_active {
                    self.materialize_tx_to_sqlite()?;
                }
                let mut exec_res = if self.trancount > 0
                    && !self.tx_has_writes
                    && self.isolation_level != IsolationLevel::Snapshot
                {
                    // Single non-blocking attempt to upgrade DEFERRED -> write; on busy/snapshot conflict,
                    // roll back the empty read snapshot immediately and acquire BEGIN IMMEDIATE.
                    self.conn
                        .prepare_cached(&bound.sql)
                        .and_then(|mut s| s.execute(rusqlite::params_from_iter(sqlite_params.iter())))
                } else {
                    retry_busy(|| {
                        self.conn
                            .prepare_cached(&bound.sql)
                            .and_then(|mut s| s.execute(rusqlite::params_from_iter(sqlite_params.iter())))
                    })
                };
                if let Err(rusqlite::Error::SqliteFailure(f, _)) = &exec_res
                    && self.trancount > 0
                    && !self.tx_has_writes
                    && self.isolation_level != IsolationLevel::Snapshot
                    && (f.code == rusqlite::ErrorCode::DatabaseBusy
                        || f.code == rusqlite::ErrorCode::DatabaseLocked)
                {
                    let _ = self.conn.execute_batch("ROLLBACK;");
                    retry_busy(|| self.conn.execute_batch("BEGIN IMMEDIATE;"))
                        .map_err(|e| self.map_sqlite_err(e))?;
                    self.tx_sqlite_active = true;
                    exec_res = retry_busy(|| {
                        self.conn
                            .prepare_cached(&bound.sql)
                            .and_then(|mut s| s.execute(rusqlite::params_from_iter(sqlite_params.iter())))
                    });
                }
                let n = exec_res.map_err(|e| self.map_sqlite_err_for_write(e, bound))?;
                if self.trancount > 0 {
                    self.tx_has_writes = true;
                } else if let Some(oid) = self.current_dml_target_oid {
                    let db_now = self.current_db();
                    self.instance
                        .snapshot_manager
                        .record_commit(&db_now, &[(oid, "__table__".into())]);
                }
                let lid = if bound.track_identity {
                    Some(self.conn.last_insert_rowid())
                } else {
                    None
                };
                (n, lid)
            };
            self.rowcount = affected as i32;
            if let Some(lid) = lid_opt {
                self.last_identity = Some(lid);
            }
            if !self.nocount {
                outputs.push(ExecOutput::RowCount {
                    count: affected as u64,
                    is_select: false,
                });
            }
        }

        Ok(())
    }

    fn try_execute_via_write_coordinator(
        &self,
        bound: &pockettsql_binder::BoundWrite,
        sqlite_params: &[rusqlite::types::Value],
    ) -> Option<Result<(usize, Option<i64>), SqlError>> {
        if self.trancount != 0
            || self.trigger_depth > 0
            || self.identity_insert_table.is_some()
            || !bound.output_columns.is_empty()
            || bound.sql.contains(" RETURNING ")
            || self.instance.storage_config().group_commit_window_us == 0
        {
            return None;
        }
        let oid = self.current_dml_target_oid?;
        // Skip writes that reference temp tables, attached cross-DB tables, stateful sequences, or session vars.
        if bound.sql.contains("\"__temp_")
            || bound.sql.contains("\"__tmp_")
            || bound.sql.contains("\"#")
            || bound.sql.contains("\"__db_")
            || bound.sql.contains("tsql_next_seq")
            || bound.sql.contains("tsql_get_var")
        {
            return None;
        }
        let (phys, filegroup): (String, String) = self
            .conn
            .query_row(
                "SELECT physical_name, COALESCE(filegroup, 'PRIMARY') FROM __sys_tables WHERE object_id = ?1 LIMIT 1",
                params![oid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()?;
        let bare_phys = phys.split_once('.').map(|(_, b)| b).unwrap_or(&phys);
        let has_sqlite_triggers: i64 = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND LOWER(tbl_name) = LOWER(?1))",
                params![bare_phys],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_sqlite_triggers != 0 {
            return None;
        }
        let has_fks: i64 = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM __sys_fks WHERE parent_object_id = ?1 OR referenced_object_id = ?1)",
                params![oid],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_fks != 0 {
            return None;
        }

        let cur_db = self.current_db();
        let (allow_snap, _) = self.instance.snapshot_manager.db_flags(&cur_db);
        if allow_snap && !bound.sql.starts_with("INSERT ") {
            return None;
        }
        let (alias, shard_path) = self.instance.shard_db_spec(&cur_db, &filegroup)?;
        let exec_sql = if alias != "main" {
            let prefix = format!("{}.", sqlite_ident(&alias));
            bound.sql.replace(&prefix, "")
        } else {
            bound.sql.clone()
        };
        let coord = Arc::clone(&self.instance.write_coordinator);
        let res = coord.execute_on_shard(
            &cur_db,
            &filegroup,
            shard_path,
            self.instance.storage_config(),
            exec_sql,
            sqlite_params.to_vec(),
        );
        self.metrics.group_commit_batches.store(
            self.instance.write_coordinator.batches_committed.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        self.metrics.group_commit_ops.store(
            self.instance.write_coordinator.ops_committed.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        Some(match res {
            Ok(Ok((affected, lid))) => Ok((affected, bound.track_identity.then_some(lid))),
            Ok(Err(sqlite_err)) => Err(self.map_sqlite_err_for_write(sqlite_err, bound)),
            Err(sql_err) => Err(sql_err),
        })
    }

    pub(crate) fn eval_expr_typed(
        &self,
        expr: &Expr,
        expected: Option<&SqlType>,
    ) -> Result<SqlValue, SqlError> {
        let sel = SelectStmt {
            ctes: Vec::new(),
            xml_namespaces: Vec::new(),
            body: SetExpr::Query(QuerySpec {
                distinct: false,
                top: None,
                projection: vec![SelectItem::Expr {
                    expr: expr.clone(),
                    alias: None,
                }],
                into: None,
                from: Vec::new(),
                where_clause: None,
                group_by: Vec::new(),
                group_by_sets: None,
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
        self.maybe_sync_dynamic_sys_views(&sel)?;
        let bound = bind_select(&sel, &self.conn, self)?;
        let mut stmt = self
            .conn
            .prepare_cached(&bound.sql)
            .map_err(|e| self.map_sqlite_err(e))?;
        let sqlite_params: Vec<rusqlite::types::Value> = bound
            .params
            .iter()
            .map(sql_value_to_sqlite_param)
            .collect();
        let mut rows = stmt
            .query(rusqlite::params_from_iter(sqlite_params.iter()))
            .map_err(|e| self.map_sqlite_err(e))?;
        let Some(row) = rows.next().map_err(|e| self.map_sqlite_err(e))? else {
            return Ok(SqlValue::Null);
        };
        let raw = row.get_ref(0).map_err(|e| self.map_sqlite_err(e))?;
        if matches!(expected, Some(SqlType::SqlVariant))
            && !matches!(bound.columns[0].sql_type, SqlType::SqlVariant | SqlType::Null)
        {
            let v = sqlite_value_to_sql_value(raw, &bound.columns[0].sql_type)?;
            return Ok(SqlValue::Variant {
                base_type: Box::new(bound.columns[0].sql_type.clone()),
                value: Box::new(v),
            });
        }
        let target_ty = expected.unwrap_or(&bound.columns[0].sql_type);
        if self.numeric_roundabort
            && let Some(SqlType::Decimal { precision, scale }) = expected
        {
            let orig_str = match raw {
                rusqlite::types::ValueRef::Text(t) => Some(std::str::from_utf8(t).unwrap_or("").trim().to_string()),
                rusqlite::types::ValueRef::Real(f) => Some(format!("{f}")),
                rusqlite::types::ValueRef::Integer(i) => Some(i.to_string()),
                _ => None,
            };
            if let Some(s) = orig_str
                && let Ok(orig) = SqlDecimal::parse(&s)
            {
                let res = orig.rescale(*scale)?;
                let int_digits = res
                    .unscaled
                    .abs()
                    .checked_div(10_i128.pow(*scale as u32))
                    .unwrap_or(0);
                let max_int = 10_i128
                    .checked_pow((precision.saturating_sub(*scale)) as u32)
                    .unwrap_or(i128::MAX);
                if int_digits >= max_int
                    || (*scale < orig.scale
                        && res.rescale(orig.scale).map(|r| r.unscaled != orig.unscaled).unwrap_or(true))
                {
                    return Err(SqlError::new(
                        8115,
                        16,
                        8,
                        "Arithmetic overflow error converting expression to data type numeric.",
                    ));
                }
            }
        }
        if let Some(exp @ (SqlType::TinyInt | SqlType::SmallInt | SqlType::Int)) = expected {
            let decoded = match raw {
                rusqlite::types::ValueRef::Null => SqlValue::Null,
                rusqlite::types::ValueRef::Integer(i) => SqlValue::BigInt(i),
                _ => sqlite_value_to_sql_value(raw, &bound.columns[0].sql_type)?,
            };
            return coerce_value(decoded, exp);
        }
        sqlite_value_to_sql_value(raw, target_ty)
    }

    fn eval_condition(&self, cond: &Expr) -> Result<bool, SqlError> {
        let val = self.eval_expr_typed(cond, Some(&SqlType::Bit))?;
        Ok(val.as_bool()?.unwrap_or(false))
    }

    fn run_exec_stmt(
        &mut self,
        exec_stmt: &ExecStmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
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
                    && !tdb.eq_ignore_ascii_case(&prev_db)
                {
                    self.execute_batch(&format!("USE [{}]", tdb.replace(']', "]]")))?;
                }
                let exec_res = self.execute_batch(&rendered);
                if target_db.is_some() && !self.current_db().eq_ignore_ascii_case(&prev_db) {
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
        let mut rpc_params = Vec::with_capacity(exec_stmt.args.len());
        let mut caller_var_refs: Vec<(usize, String)> = Vec::new();
        let mut cursor_out_targets: Vec<(Option<String>, usize, String)> = Vec::new();
        for (idx, arg) in exec_stmt.args.iter().enumerate() {
            if let Expr::Var(v) = &arg.value {
                let vkey = v.to_ascii_lowercase();
                if self.cursor_vars.contains_key(&vkey) {
                    if arg.is_output {
                        cursor_out_targets.push((
                            arg.name.as_ref().map(|n| n.trim_start_matches('@').to_ascii_lowercase()),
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
                if let Some(tm) = self.temp_tables.get(&tv_key).cloned() {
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
                        tvp_type: Some(tm.table_name.clone()),
                        tvp_cols: cols,
                        tvp_rows: Some(rows),
                    });
                    continue;
                }
            }
            let val = self.eval_expr_typed(&arg.value, None)?;
            if arg.is_output
                && let Expr::Var(v) = &arg.value {
                    caller_var_refs.push((idx, v.clone()));
                }
            let sql_type = val.default_type();
            rpc_params.push(RpcParam::simple(
                arg.name.clone().map(|n| format!("@{n}")),
                val,
                sql_type,
                arg.is_output,
            ));
        }

        let proc_name = exec_stmt.proc_name.display();
        self.cursor_output_handoff.clear();
        let mut rpc_outputs = Vec::new();
        let rpc_res = self.execute_rpc_into(
            RpcCall {
                proc_name,
                proc_id: None,
                params: rpc_params,
            },
            &mut rpc_outputs,
        );
        let handoff = std::mem::take(&mut self.cursor_output_handoff);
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
                    self.cursor_vars.insert(vk, Some(cur_state));
                }
            }
            self.sync_cursor_status();
        }

        let mut return_val: Option<SqlValue> = None;
        let mut positional_out_idx = 0usize;
        rpc_outputs.retain(|o| match o {
            ExecOutput::ReturnValue { name, value, .. } => {
                if name == "RETURN_VALUE" {
                    return_val = Some(value.clone());
                    false
                } else {
                    let ret_clean = name.trim_start_matches('@');
                    let named_caller = exec_stmt.args.iter().find_map(|arg| {
                        if arg.is_output
                            && arg
                                .name
                                .as_deref()
                                .map(|n| n.eq_ignore_ascii_case(ret_clean))
                                .unwrap_or(false)
                            && let Expr::Var(v) = &arg.value
                        {
                            Some(v.as_str())
                        } else {
                            None
                        }
                    });
                    let caller_var_name: Option<String> = if let Some(v) = named_caller {
                        Some(v.to_string())
                    } else {
                        let pos_vars: Vec<&str> = caller_var_refs
                            .iter()
                            .filter(|(idx, _)| exec_stmt.args[*idx].name.is_none())
                            .map(|(_, v)| v.as_str())
                            .collect();
                        if let Some(v) = pos_vars.get(positional_out_idx) {
                            positional_out_idx += 1;
                            Some((*v).to_string())
                        } else {
                            Some(ret_clean.to_string())
                        }
                    };
                    if let Some(cv) = caller_var_name {
                        let key = cv.to_ascii_lowercase();
                        if let Some((ty, _)) = self.vars.get(&key).cloned() {
                            let coerced = coerce_value(value.clone(), &ty).unwrap_or_else(|_| value.clone());
                            self.vars.insert(key, (ty, coerced));
                        }
                    }
                    false
                }
            }
            _ => true,
        });
        if let Err(e) = rpc_res {
            if e.number == 266 {
                outputs.extend(rpc_outputs);
                if let Some(rv) = &exec_stmt.return_var {
                    let key = rv.to_ascii_lowercase();
                    let ty = self
                        .vars
                        .get(&key)
                        .map(|(t, _)| t.clone())
                        .unwrap_or(SqlType::Int);
                    let final_val = match return_val {
                        Some(v) => coerce_value(v.clone(), &ty).unwrap_or(v),
                        None => SqlValue::Int(0),
                    };
                    self.vars.insert(key, (ty, final_val));
                }
            }
            return Err(e);
        }

        let mut rpc_outputs = finalize_outputs_or_error(rpc_outputs)?;
        if let Some(rs_spec) = &exec_stmt.result_sets {
            self.apply_result_sets_spec(&mut rpc_outputs, rs_spec)?;
        }
        outputs.extend(rpc_outputs);

        if let Some(rv) = &exec_stmt.return_var {
            let key = rv.to_ascii_lowercase();
            let ty = self
                .vars
                .get(&key)
                .map(|(t, _)| t.clone())
                .unwrap_or(SqlType::Int);
            let final_val = match return_val {
                Some(v) => coerce_value(v.clone(), &ty).unwrap_or(v),
                None => SqlValue::Int(0),
            };
            self.vars.insert(key, (ty, final_val));
        }

        Ok(())
    }

    fn run_sp_executesql_rpc(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let Some(stmt_param) = params.first() else {
            return Err(SqlError::syntax("sp_executesql requires @statement.", 1));
        };
        let stmt_sql = stmt_param.value.to_display_string();

        let parsed = self.parse_cached(&stmt_sql)?;
        let batches = &parsed.batches;
        let has_write = parsed.has_write;
        if has_write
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

        let needs_wal_sql = has_write
            && !self.in_execute_batch
            && ((!self.archiving_suppressed && self.instance.has_wal_archiver())
                || (!self.replication_suppressed && self.instance.has_replication_hook()));

        let mut child_vars = HashMap::new();
        let mut decl_inits: Vec<String> = Vec::new();
        let mut output_names: Vec<(String, Option<String>)> = Vec::new();

        if let Some(pdef_param) = params.get(1)
            && !pdef_param.value.is_null()
        {
            let pdef_str = pdef_param.value.to_display_string();
            let pdef_trimmed = pdef_str.trim();
            if !pdef_trimmed.is_empty() {
                let decls = self.parse_pdef_shared(pdef_trimmed)?;
                if !decls.is_empty() {
                    child_vars.reserve(decls.len());
                    for (i, d) in decls.iter().enumerate() {
                        let provided = params
                            .iter()
                            .skip(2)
                            .find(|p| {
                                p.name
                                    .as_deref()
                                    .map(|n| n.trim_start_matches('@').eq_ignore_ascii_case(&d.name_lower))
                                    .unwrap_or(false)
                            })
                            .or_else(|| params.get(2 + i));

                        let (var_type, val) = match provided {
                            Some(p)
                                if p.is_encrypted
                                    || (matches!(&p.value, SqlValue::Binary(_))
                                        && !matches!(
                                            &d.sql_type,
                                            SqlType::Binary(_)
                                                | SqlType::VarBinary(_)
                                                | SqlType::RowVersion
                                        )) =>
                            {
                                (SqlType::VarBinary(Some(8000)), p.value.clone())
                            }
                            Some(p) => (
                                d.sql_type.clone(),
                                coerce_value(p.value.clone(), &d.sql_type)?,
                            ),
                            None => (d.sql_type.clone(), SqlValue::Null),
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
                }
            }
        }

        if contains_ascii_ignore_case(&stmt_sql, "query_store") && !parsed.has_ddl {
            let _ = self.flush_query_store_for_current_db();
        }

        let db_at_start = self.current_db();
        let saved_vars = std::mem::replace(&mut self.vars, child_vars);
        let saved_chain = self.ownership_chain_schema.take();
        let mut last_res = Ok(FlowSignal::None);
        for b in batches.iter() {
            self.hoist_declares(&b.statements);
            last_res = self.exec_stmt_list(&b.statements, outputs);
            if last_res.is_err() {
                break;
            }
        }
        self.ownership_chain_schema = saved_chain;
        let final_child_vars = std::mem::replace(&mut self.vars, saved_vars);

        last_res?;

        if has_write
            && !self.in_execute_batch
            && (!self.archiving_suppressed || !self.replication_suppressed)
        {
            let replay_sql = if decl_inits.is_empty() {
                stmt_sql.clone()
            } else {
                format!("{}\n{stmt_sql}", decl_inits.join("\n"))
            };
            if self.trancount > 0 {
                self.pending_wal_batches.push((db_at_start, replay_sql));
            } else {
                self.publish_write(&db_at_start, &replay_sql)?;
            }
        }

        for (local_name, out_name) in output_names {
            if let Some((ty, val)) = final_child_vars.get(&local_name.to_ascii_lowercase()) {
                outputs.push(ExecOutput::ReturnValue {
                    name: out_name.unwrap_or_else(|| format!("@{local_name}")),
                    sql_type: ty.clone(),
                    value: val.clone(),
                });
            }
        }

        Ok(())
    }

    fn run_sp_prepare(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        // sp_prepare(@handle OUTPUT, @params, @stmt [, @options])
        let pdef = params
            .get(1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let stmt_sql = params
            .get(2)
            .ok_or_else(|| SqlError::syntax("sp_prepare requires @stmt.", 1))?
            .value
            .to_display_string();
        let _ = parse_batch(&stmt_sql)?;
        let handle = self.next_prep_handle;
        self.next_prep_handle += 1;
        self.prepared.insert(handle, (pdef, stmt_sql));
        let out_name = params
            .first()
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| "@handle".into());
        outputs.push(ExecOutput::ReturnValue {
            name: out_name,
            sql_type: SqlType::Int,
            value: SqlValue::Int(handle),
        });
        Ok(())
    }

    fn run_sp_execute(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let handle = params
            .first()
            .and_then(|p| p.value.as_i64().ok().flatten())
            .ok_or_else(|| SqlError::syntax("sp_execute requires handle.", 1))?
            as i32;
        let (pdef, stmt_sql) = self
            .prepared
            .get(&handle)
            .cloned()
            .ok_or_else(|| SqlError::internal(format!("Prepared handle {handle} not found.")))?;
        let mut synth = vec![
            RpcParam::simple(
                Some("@statement".into()),
                SqlValue::String(stmt_sql),
                SqlType::NVarChar(None),
                false,
            ),
            RpcParam::simple(
                Some("@params".into()),
                if pdef.is_empty() {
                    SqlValue::Null
                } else {
                    SqlValue::String(pdef)
                },
                SqlType::NVarChar(None),
                false,
            ),
        ];
        synth.extend(params.iter().skip(1).cloned());
        self.run_sp_executesql_rpc(&synth, outputs)
    }

    fn run_sp_prepexec(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let pdef = params
            .get(1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let stmt_sql = params
            .get(2)
            .ok_or_else(|| SqlError::syntax("sp_prepexec requires @stmt.", 1))?
            .value
            .to_display_string();
        let handle = self.next_prep_handle;
        self.next_prep_handle += 1;
        self.prepared.insert(handle, (pdef.clone(), stmt_sql.clone()));
        let mut synth = vec![
            RpcParam::simple(
                Some("@statement".into()),
                SqlValue::String(stmt_sql),
                SqlType::NVarChar(None),
                false,
            ),
            RpcParam::simple(
                Some("@params".into()),
                if pdef.is_empty() {
                    SqlValue::Null
                } else {
                    SqlValue::String(pdef)
                },
                SqlType::NVarChar(None),
                false,
            ),
        ];
        synth.extend(params.iter().skip(3).cloned());
        self.run_sp_executesql_rpc(&synth, outputs)?;
        let out_name = params
            .first()
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| "@handle".into());
        outputs.push(ExecOutput::ReturnValue {
            name: out_name,
            sql_type: SqlType::Int,
            value: SqlValue::Int(handle),
        });
        Ok(())
    }

    fn run_sp_unprepare(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        if let Some(handle) = params
            .first()
            .and_then(|p| p.value.as_i64().ok().flatten())
        {
            self.prepared.remove(&(handle as i32));
        }
        Ok(())
    }

    fn run_sp_cursoropen(
        &mut self,
        params: &[RpcParam],
        is_prepexec: bool,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        // sp_cursoropen(@cursor OUT, @stmt [, @scrollopt [, @ccopt [, @rowcount OUT [, @params, @p...]]]])
        // sp_cursorprepexec(@handle OUT, @cursor OUT, @params, @stmt [, @scrollopt [, @ccopt [, @rowcount OUT [, @p...]]]])
        let stmt_idx = if is_prepexec { 3 } else { 1 };
        let params_idx = if is_prepexec { 2 } else { 5 };
        let cursor_idx = if is_prepexec { 1 } else { 0 };
        let rowcount_idx = if is_prepexec { 6 } else { 4 };

        let stmt_sql = find_param(params, "stmt", stmt_idx)
            .ok_or_else(|| SqlError::syntax("sp_cursoropen requires @stmt.", 1))?
            .value
            .to_display_string();
        let pdef = find_param(params, "params", params_idx)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();

        let mut query_out = Vec::new();
        if !pdef.is_empty() {
            let mut synth = vec![
                RpcParam::simple(
                    Some("@statement".into()),
                    SqlValue::String(stmt_sql.clone()),
                    SqlType::NVarChar(None),
                    false,
                ),
                RpcParam::simple(
                    Some("@params".into()),
                    SqlValue::String(pdef.clone()),
                    SqlType::NVarChar(None),
                    false,
                ),
            ];
            let bound_start = params_idx + 1;
            if is_prepexec {
                if params.len() > 7 {
                    synth.extend(params.iter().skip(7).cloned());
                }
            } else if params.len() > bound_start {
                synth.extend(params.iter().skip(bound_start).cloned());
            }
            self.run_sp_executesql_rpc(&synth, &mut query_out)?;
        } else {
            query_out = self.execute_batch(&stmt_sql)?;
        }

        let rs = query_out
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .unwrap_or_else(|| ResultSet {
                columns: Vec::new(),
                rows: Vec::new(),
            });
        let total_rows = rs.rows.len() as i32;
        let cursor_handle = self.next_api_cursor_handle;
        self.next_api_cursor_handle += 1;
        self.api_cursors.insert(
            cursor_handle,
            ApiCursorState {
                stmt_sql: stmt_sql.clone(),
                columns: rs.columns,
                rows: rs.rows,
                pos: 0,
                last_start: 0,
            },
        );

        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        if is_prepexec {
            let prep_handle = self.next_prep_handle;
            self.next_prep_handle += 1;
            self.prepared.insert(prep_handle, (pdef, stmt_sql));
            let hname = params
                .first()
                .and_then(|p| p.name.clone())
                .unwrap_or_else(|| "@handle".into());
            outputs.push(ExecOutput::ReturnValue {
                name: hname,
                sql_type: SqlType::Int,
                value: SqlValue::Int(prep_handle),
            });
        }
        let cursor_name = params
            .get(cursor_idx)
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| "@cursor".into());
        outputs.push(ExecOutput::ReturnValue {
            name: cursor_name,
            sql_type: SqlType::Int,
            value: SqlValue::Int(cursor_handle),
        });
        if let Some(rc_param) = find_param(params, "rowcount", rowcount_idx)
            && rc_param.is_output
        {
            outputs.push(ExecOutput::ReturnValue {
                name: rc_param
                    .name
                    .clone()
                    .unwrap_or_else(|| "@rowcount".into()),
                sql_type: SqlType::Int,
                value: SqlValue::Int(total_rows),
            });
        }
        Ok(())
    }

    fn run_sp_cursorfetch(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let cursor_handle = find_param(params, "cursor", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .ok_or_else(|| SqlError::syntax("sp_cursorfetch requires @cursor.", 1))?
            as i32;
        let fetchtype = find_param(params, "fetchtype", 1)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(2);
        let rownum = find_param(params, "rownum", 2)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(1);
        let nrows = find_param(params, "nrows", 3)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(1)
            .max(0) as usize;

        let Some(st) = self.api_cursors.get_mut(&cursor_handle) else {
            return Err(SqlError::new(
                16943,
                16,
                1,
                format!("Could not complete cursor operation because handle {cursor_handle} does not exist."),
            ));
        };

        let total = st.rows.len();
        let (start, end, next_pos) = match fetchtype {
            1 => {
                // FIRST
                let e = nrows.min(total);
                (0, e, e)
            }
            4 => {
                // PREV: return up to nrows strictly before current fetch window
                let e = st.last_start.min(total);
                let s = e.saturating_sub(nrows);
                (s, e, e)
            }
            8 => {
                // LAST
                let s = total.saturating_sub(nrows);
                (s, total, total)
            }
            16 => {
                // ABSOLUTE (1-based)
                let s = if rownum >= 1 {
                    ((rownum - 1) as usize).min(total)
                } else if rownum < 0 {
                    total.saturating_sub((-rownum) as usize)
                } else {
                    total
                };
                let e = s.saturating_add(nrows).min(total);
                (s, e, e)
            }
            32 => {
                // RELATIVE (from start of current fetch window)
                let base = st.last_start as i64 + rownum;
                let s = if base <= 0 { 0 } else { (base as usize).min(total) };
                let e = s.saturating_add(nrows).min(total);
                (s, e, e)
            }
            _ => {
                // NEXT (2) or default
                let s = st.pos.min(total);
                let e = s.saturating_add(nrows).min(total);
                (s, e, e)
            }
        };
        st.last_start = start;
        st.pos = next_pos;
        let sliced = if start < end {
            st.rows[start..end].to_vec()
        } else {
            Vec::new()
        };
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: st.columns.clone(),
            rows: sliced,
        }));
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    fn run_sp_cursorclose(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if let Some(handle) = find_param(params, "cursor", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
        {
            self.api_cursors.remove(&(handle as i32));
        }
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    fn run_sp_cursorprepare(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        // sp_cursorprepare(@prepared_handle OUT, @params, @stmt [, @options [, @scrollopt [, @ccopt]]])
        let pdef = find_param(params, "params", 1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let stmt_sql = find_param(params, "stmt", 2)
            .ok_or_else(|| SqlError::syntax("sp_cursorprepare requires @stmt.", 1))?
            .value
            .to_display_string();
        let _ = parse_batch(&stmt_sql)?;
        let handle = self.next_prep_handle;
        self.next_prep_handle += 1;
        self.api_prepared_cursors.insert(handle, (pdef, stmt_sql));
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        let out_name = params
            .first()
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| "@prepared_handle".into());
        outputs.push(ExecOutput::ReturnValue {
            name: out_name,
            sql_type: SqlType::Int,
            value: SqlValue::Int(handle),
        });
        Ok(())
    }

    fn run_sp_cursorexecute(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        // sp_cursorexecute(@prepared_handle, @cursor OUT [, @scrollopt [, @ccopt [, @rowcount OUT [, @p...]]]])
        let prep_handle = find_param(params, "prepared_handle", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .ok_or_else(|| SqlError::syntax("sp_cursorexecute requires @prepared_handle.", 1))?
            as i32;
        let (pdef, stmt_sql) = self
            .api_prepared_cursors
            .get(&prep_handle)
            .cloned()
            .ok_or_else(|| {
                SqlError::new(
                    16943,
                    16,
                    1,
                    format!("Prepared cursor handle {prep_handle} does not exist."),
                )
            })?;
        let mut query_out = Vec::new();
        if !pdef.is_empty() {
            let mut synth = vec![
                RpcParam::simple(
                    Some("@statement".into()),
                    SqlValue::String(stmt_sql.clone()),
                    SqlType::NVarChar(None),
                    false,
                ),
                RpcParam::simple(
                    Some("@params".into()),
                    SqlValue::String(pdef),
                    SqlType::NVarChar(None),
                    false,
                ),
            ];
            if params.len() > 5 {
                synth.extend(params.iter().skip(5).cloned());
            }
            self.run_sp_executesql_rpc(&synth, &mut query_out)?;
        } else {
            query_out = self.execute_batch(&stmt_sql)?;
        }
        let rs = query_out
            .into_iter()
            .find_map(|o| match o {
                ExecOutput::ResultSet(rs) => Some(rs),
                _ => None,
            })
            .unwrap_or_else(|| ResultSet {
                columns: Vec::new(),
                rows: Vec::new(),
            });
        let total_rows = rs.rows.len() as i32;
        let cursor_handle = self.next_api_cursor_handle;
        self.next_api_cursor_handle += 1;
        self.api_cursors.insert(
            cursor_handle,
            ApiCursorState {
                stmt_sql,
                columns: rs.columns,
                rows: rs.rows,
                pos: 0,
                last_start: 0,
            },
        );
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        let cursor_name = params
            .get(1)
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| "@cursor".into());
        outputs.push(ExecOutput::ReturnValue {
            name: cursor_name,
            sql_type: SqlType::Int,
            value: SqlValue::Int(cursor_handle),
        });
        if let Some(rc_param) = find_param(params, "rowcount", 4)
            && rc_param.is_output
        {
            outputs.push(ExecOutput::ReturnValue {
                name: rc_param.name.clone().unwrap_or_else(|| "@rowcount".into()),
                sql_type: SqlType::Int,
                value: SqlValue::Int(total_rows),
            });
        }
        Ok(())
    }

    fn run_sp_cursorunprepare(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if let Some(handle) = find_param(params, "prepared_handle", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
        {
            self.api_prepared_cursors.remove(&(handle as i32));
        }
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    fn run_sp_cursor(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        // sp_cursor(@cursor, @optype, @rownum, @table [, col_values...])
        let cursor_handle = find_param(params, "cursor", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .ok_or_else(|| SqlError::syntax("sp_cursor requires @cursor.", 1))?
            as i32;
        let optype = find_param(params, "optype", 1)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .ok_or_else(|| SqlError::syntax("sp_cursor requires @optype.", 1))?;
        let rownum = find_param(params, "rownum", 2)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(1)
            .max(1) as usize;
        let table_arg = find_param(params, "table", 3)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string());

        let (stmt_sql, cur_cols, cur_rows) = {
            let Some(st) = self.api_cursors.get(&cursor_handle) else {
                return Err(SqlError::new(
                    16943,
                    16,
                    1,
                    format!(
                        "Could not complete cursor operation because handle {cursor_handle} does not exist."
                    ),
                ));
            };
            (st.stmt_sql.clone(), st.columns.clone(), st.rows.clone())
        };

        let resolve_target = || -> Result<TableMeta, SqlError> {
            if let Some(tname) = &table_arg {
                let clean = tname.replace(['[', ']'], "");
                let (s_opt, n) = split_two_part_name(&clean);
                if let Some(tm) = find_table(&self.conn, s_opt.unwrap_or("dbo"), n)? {
                    return Ok(tm);
                }
            }
            if let Ok(b) = parse_batch(&stmt_sql)
                && let Some(Stmt::Select(sel)) = b.statements.first()
                && let SetExpr::Query(q) = &sel.body
                && let Some(tref) = q.from.first()
                && let pockettsql_parser::TableFactor::Table { name, .. } = &tref.factor
                && let Some(tm) = find_table(
                    &self.conn,
                    name.schema_name().unwrap_or("dbo"),
                    name.table_name(),
                )?
            {
                return Ok(tm);
            }
            Err(SqlError::invalid_object(
                table_arg.as_deref().unwrap_or("cursor_target"),
            ))
        };

        match optype {
            // 1 = UPDATE, 2 = DELETE, 4 = INSERT, 33 = REFRESH
            1 | 2 => {
                let tm = resolve_target()?;
                let row_idx = rownum - 1;
                let Some(existing_row) = cur_rows.get(row_idx) else {
                    return Err(SqlError::new(
                        16934,
                        16,
                        1,
                        "Optimistic concurrency check failed or row is out of range.",
                    ));
                };
                let mut where_parts = Vec::new();
                let mut sql_params: Vec<rusqlite::types::Value> = Vec::new();
                let mut p_idx = 1usize;
                for (i, c) in cur_cols.iter().enumerate() {
                    if let Some(val) = existing_row.get(i) {
                        where_parts.push(format!("{} IS ?{p_idx}", sqlite_ident(&c.name)));
                        sql_params.push(sql_value_to_sqlite_param(val));
                        p_idx += 1;
                    }
                }
                if optype == 1 {
                    let mut set_parts = Vec::new();
                    let mut new_row = existing_row.clone();
                    for (vi, vp) in params.iter().skip(4).enumerate() {
                        let cname = vp
                            .name
                            .as_deref()
                            .map(|s| s.trim_start_matches('@').to_string())
                            .or_else(|| cur_cols.get(vi).map(|c| c.name.clone()))
                            .unwrap_or_else(|| format!("col_{}", vi + 1));
                        set_parts.push(format!("{} = ?{p_idx}", sqlite_ident(&cname)));
                        sql_params.push(sql_value_to_sqlite_param(&vp.value));
                        p_idx += 1;
                        if let Some(pos) = cur_cols
                            .iter()
                            .position(|c| c.name.eq_ignore_ascii_case(&cname))
                        {
                            new_row[pos] = vp.value.clone();
                        }
                    }
                    if !set_parts.is_empty() && !where_parts.is_empty() {
                        let sql = format!(
                            "UPDATE {} SET {} WHERE rowid IN (SELECT rowid FROM {} WHERE {} LIMIT 1)",
                            sqlite_ident(&tm.physical_name),
                            set_parts.join(", "),
                            sqlite_ident(&tm.physical_name),
                            where_parts.join(" AND ")
                        );
                        self.conn
                            .execute(&sql, rusqlite::params_from_iter(sql_params.iter()))
                            .map_err(|e| self.map_sqlite_err(e))?;
                        if let Some(st) = self.api_cursors.get_mut(&cursor_handle)
                            && let Some(slot) = st.rows.get_mut(row_idx)
                        {
                            *slot = new_row;
                        }
                    }
                } else if !where_parts.is_empty() {
                    let sql = format!(
                        "DELETE FROM {} WHERE rowid IN (SELECT rowid FROM {} WHERE {} LIMIT 1)",
                        sqlite_ident(&tm.physical_name),
                        sqlite_ident(&tm.physical_name),
                        where_parts.join(" AND ")
                    );
                    self.conn
                        .execute(&sql, rusqlite::params_from_iter(sql_params.iter()))
                        .map_err(|e| self.map_sqlite_err(e))?;
                    if let Some(st) = self.api_cursors.get_mut(&cursor_handle)
                        && row_idx < st.rows.len()
                    {
                        st.rows.remove(row_idx);
                    }
                }
            }
            4 => {
                // INSERT
                let tm = resolve_target()?;
                let mut col_names = Vec::new();
                let mut col_vals = Vec::new();
                for (vi, vp) in params.iter().skip(4).enumerate() {
                    let cname = vp
                        .name
                        .as_deref()
                        .map(|s| s.trim_start_matches('@').to_string())
                        .or_else(|| tm.columns.get(vi).map(|c| c.name.clone()))
                        .ok_or_else(|| SqlError::syntax("Column ordinal out of range in sp_cursor INSERT.", 1))?;
                    col_names.push(cname);
                    col_vals.push(vp.value.clone());
                }
                if !col_names.is_empty() {
                    let cols_sql: Vec<String> = col_names.iter().map(|c| sqlite_ident(c)).collect();
                    let phs: Vec<String> = (1..=col_vals.len()).map(|i| format!("?{i}")).collect();
                    let sql = format!(
                        "INSERT INTO {} ({}) VALUES ({})",
                        sqlite_ident(&tm.physical_name),
                        cols_sql.join(", "),
                        phs.join(", ")
                    );
                    let p_vec: Vec<rusqlite::types::Value> =
                        col_vals.iter().map(sql_value_to_sqlite_param).collect();
                    self.conn
                        .execute(&sql, rusqlite::params_from_iter(p_vec.iter()))
                        .map_err(|e| self.map_sqlite_err(e))?;
                    if let Some(st) = self.api_cursors.get_mut(&cursor_handle) {
                        let new_row: Vec<SqlValue> = st
                            .columns
                            .iter()
                            .map(|c| {
                                col_names
                                    .iter()
                                    .position(|cn| cn.eq_ignore_ascii_case(&c.name))
                                    .map(|idx| col_vals[idx].clone())
                                    .unwrap_or(SqlValue::Null)
                            })
                            .collect();
                        st.rows.push(new_row);
                    }
                }
            }
            33 => {
                // REFRESH
                if let Ok(outs) = self.execute_batch(&stmt_sql)
                    && let Some(rs) = outs.into_iter().find_map(|o| match o {
                        ExecOutput::ResultSet(r) => Some(r),
                        _ => None,
                    })
                    && let Some(st) = self.api_cursors.get_mut(&cursor_handle)
                {
                    st.columns = rs.columns;
                    st.rows = rs.rows;
                }
            }
            _ => {
                // 16 (SETPOSITION) / 34 (LOCK) / no-op
                if let Some(st) = self.api_cursors.get_mut(&cursor_handle)
                    && optype == 16
                {
                    st.pos = (rownum - 1).min(st.rows.len());
                }
            }
        }
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    fn run_sp_cursor_list(
        &mut self,
        _params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let mut rows = Vec::new();
        for (name, c) in &self.cursors {
            rows.push(vec![
                SqlValue::String(name.clone()),
                SqlValue::String(name.clone()),
                SqlValue::SmallInt(1),
                SqlValue::Int(if c.is_open { 1 } else { 0 }),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(if c.is_open { 1 } else { 0 }),
                SqlValue::Int(c.rows.len() as i32),
                SqlValue::SmallInt(self.fetch_status as i16),
                SqlValue::SmallInt(c.rows.first().map(|r| r.len()).unwrap_or(0) as i16),
                SqlValue::Int(c.rows.len() as i32),
                SqlValue::SmallInt(0),
                SqlValue::Int(0),
            ]);
        }
        for (handle, ac) in &self.api_cursors {
            rows.push(vec![
                SqlValue::String(format!("API_{handle}")),
                SqlValue::String(format!("API_{handle}")),
                SqlValue::SmallInt(2),
                SqlValue::Int(1),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(1),
                SqlValue::SmallInt(1),
                SqlValue::Int(ac.rows.len() as i32),
                SqlValue::SmallInt(0),
                SqlValue::SmallInt(ac.columns.len() as i16),
                SqlValue::Int(ac.rows.len() as i32),
                SqlValue::SmallInt(0),
                SqlValue::Int(*handle),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                ColumnMeta::new("reference_name", SqlType::NVarChar(Some(256)), false, false),
                ColumnMeta::new("cursor_name", SqlType::NVarChar(Some(256)), false, false),
                ColumnMeta::new("cursor_scope", SqlType::SmallInt, false, false),
                ColumnMeta::new("status", SqlType::Int, false, false),
                ColumnMeta::new("model", SqlType::SmallInt, false, false),
                ColumnMeta::new("concurrency", SqlType::SmallInt, false, false),
                ColumnMeta::new("scrollable", SqlType::SmallInt, false, false),
                ColumnMeta::new("open_status", SqlType::SmallInt, false, false),
                ColumnMeta::new("cursor_rows", SqlType::Int, false, false),
                ColumnMeta::new("fetch_status", SqlType::SmallInt, false, false),
                ColumnMeta::new("column_count", SqlType::SmallInt, false, false),
                ColumnMeta::new("row_count", SqlType::Int, false, false),
                ColumnMeta::new("last_operation", SqlType::SmallInt, false, false),
                ColumnMeta::new("cursor_handle", SqlType::Int, false, false),
            ],
            rows,
        }));
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    fn run_sp_describe_cursor(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let identity = find_param(params, "cursor_identity", 2)
            .filter(|p| !p.value.is_null())
            .or_else(|| find_param(params, "cursor_source", 1))
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let mut rows = Vec::new();
        if let Ok(handle) = identity.trim().parse::<i32>()
            && let Some(ac) = self.api_cursors.get(&handle)
        {
            rows.push(vec![
                SqlValue::String(format!("API_{handle}")),
                SqlValue::String(format!("API_{handle}")),
                SqlValue::Int(1),
                SqlValue::Int(ac.rows.len() as i32),
                SqlValue::SmallInt(ac.columns.len() as i16),
                SqlValue::Int(handle),
            ]);
        } else if let Some((name, c)) = self
            .cursors
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(identity.trim()))
        {
            rows.push(vec![
                SqlValue::String(name.clone()),
                SqlValue::String(name.clone()),
                SqlValue::Int(if c.is_open { 1 } else { 0 }),
                SqlValue::Int(c.rows.len() as i32),
                SqlValue::SmallInt(c.rows.first().map(|r| r.len()).unwrap_or(0) as i16),
                SqlValue::Int(0),
            ]);
        }
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: vec![
                ColumnMeta::new("reference_name", SqlType::NVarChar(Some(256)), false, false),
                ColumnMeta::new("cursor_name", SqlType::NVarChar(Some(256)), false, false),
                ColumnMeta::new("open_status", SqlType::Int, false, false),
                ColumnMeta::new("cursor_rows", SqlType::Int, false, false),
                ColumnMeta::new("column_count", SqlType::SmallInt, false, false),
                ColumnMeta::new("cursor_handle", SqlType::Int, false, false),
            ],
            rows,
        }));
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    fn run_sp_set_session_context(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let key = find_param(params, "key", 0)
            .ok_or_else(|| SqlError::syntax("sp_set_session_context requires @key.", 1))?
            .value
            .to_display_string();
        let val = find_param(params, "value", 1)
            .map(|p| p.value.clone())
            .unwrap_or(SqlValue::Null);
        let mut rt = self.runtime.write();
        if val.is_null() {
            rt.session_context.remove(&key);
        } else {
            rt.session_context.insert(key, val.to_display_string());
        }
        Ok(())
    }

    fn run_sp_getapplock(&self, params: &[RpcParam]) -> Result<i32, SqlError> {
        let resource = find_param(params, "Resource", 0)
            .ok_or_else(|| SqlError::syntax("sp_getapplock requires @Resource.", 1))?
            .value
            .to_display_string();
        let lock_mode = find_param(params, "LockMode", 1)
            .map(|p| p.value.to_display_string())
            .unwrap_or_else(|| "Exclusive".into());
        let lock_owner_str = find_param(params, "LockOwner", 2)
            .map(|p| p.value.to_display_string())
            .unwrap_or_else(|| "Transaction".into());
        let timeout = match find_param(params, "LockTimeout", 3)
            .and_then(|p| p.value.as_i64().ok().flatten())
        {
            None | Some(-99) => self.lock_timeout_ms,
            Some(t) if t < -1 => return Ok(-999),
            Some(t) => t,
        };
        if !matches!(
            lock_mode.trim().to_ascii_lowercase().as_str(),
            "shared"
                | "s"
                | "exclusive"
                | "x"
                | "update"
                | "u"
                | "intentshared"
                | "is"
                | "intentexclusive"
                | "ix"
                | "sharedintentexclusive"
                | "six"
        ) {
            return Ok(-999);
        }

        let owner = if lock_owner_str.eq_ignore_ascii_case("Session") {
            LockOwner::Session(self.session_id)
        } else {
            if self.trancount <= 0 {
                return Err(SqlError::new(
                    3989,
                    16,
                    1,
                    "Cannot acquire lock with Transaction owner outside an active transaction.",
                ));
            }
            LockOwner::Transaction(self.session_id)
        };

        let db = self.current_db();
        Ok(self
            .instance
            .app_locks
            .acquire(&db, &resource, &lock_mode, owner, timeout))
    }

    fn run_sp_releaseapplock(&self, params: &[RpcParam]) -> Result<i32, SqlError> {
        let resource = find_param(params, "Resource", 0)
            .ok_or_else(|| SqlError::syntax("sp_releaseapplock requires @Resource.", 1))?
            .value
            .to_display_string();
        let lock_owner_str = find_param(params, "LockOwner", 1)
            .map(|p| p.value.to_display_string())
            .unwrap_or_else(|| "Transaction".into());
        let owner = if lock_owner_str.eq_ignore_ascii_case("Session") {
            LockOwner::Session(self.session_id)
        } else {
            LockOwner::Transaction(self.session_id)
        };
        let db = self.current_db();
        Ok(self.instance.app_locks.release(&db, &resource, owner))
    }

    fn run_sp_describe_undeclared_parameters(
        &self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tsql = find_param(params, "tsql", 0)
            .ok_or_else(|| SqlError::syntax("sp_describe_undeclared_parameters requires @tsql.", 1))?
            .value
            .to_display_string();
        let params_decl = find_param(params, "params", 1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string());
        let found = describe_undeclared_parameters_with_conn(
            &self.conn,
            &tsql,
            params_decl.as_deref(),
        )?;

        let columns = vec![
            ColumnMeta::new("parameter_ordinal", SqlType::Int, false, false),
            ColumnMeta::new("name", SqlType::NVarChar(Some(128)), false, false),
            ColumnMeta::new("suggested_system_type_id", SqlType::Int, false, false),
            ColumnMeta::new("suggested_system_type_name", SqlType::NVarChar(Some(256)), false, false),
            ColumnMeta::new("suggested_max_length", SqlType::SmallInt, false, false),
            ColumnMeta::new("suggested_precision", SqlType::TinyInt, false, false),
            ColumnMeta::new("suggested_scale", SqlType::TinyInt, false, false),
            ColumnMeta::new("suggested_user_type_id", SqlType::Int, true, false),
            ColumnMeta::new("suggested_user_type_database", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_user_type_schema", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_user_type_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_assembly_qualified_type_name", SqlType::NVarChar(Some(4000)), true, false),
            ColumnMeta::new("suggested_xml_collection_id", SqlType::Int, true, false),
            ColumnMeta::new("suggested_xml_collection_database", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_xml_collection_schema", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_xml_collection_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_is_xml_document", SqlType::Bit, false, false),
            ColumnMeta::new("suggested_is_case_sensitive", SqlType::Bit, false, false),
            ColumnMeta::new("suggested_is_fixed_length_clr_type", SqlType::Bit, false, false),
            ColumnMeta::new("suggested_is_input", SqlType::Bit, false, false),
            ColumnMeta::new("suggested_is_output", SqlType::Bit, false, false),
            ColumnMeta::new("formal_parameter_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("suggested_tds_type_id", SqlType::Int, false, false),
            ColumnMeta::new("suggested_tds_length", SqlType::Int, false, false),
        ];

        let rows = found
            .into_iter()
            .enumerate()
            .map(|(i, (name, ty))| {
                let (prec, scale, tds_type, tds_len) = Self::describe_param_tds_metrics(&ty);
                vec![
                    SqlValue::Int((i + 1) as i32),
                    SqlValue::String(name),
                    SqlValue::Int(ty.system_type_id() as i32),
                    SqlValue::String(ty.sql_server_name().into()),
                    SqlValue::SmallInt(ty.max_length_bytes()),
                    SqlValue::TinyInt(prec),
                    SqlValue::TinyInt(scale),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Bit(false),
                    SqlValue::Bit(false),
                    SqlValue::Bit(false),
                    SqlValue::Bit(true),
                    SqlValue::Bit(false),
                    SqlValue::Null,
                    SqlValue::Int(tds_type),
                    SqlValue::Int(tds_len),
                ]
            })
            .collect();

        outputs.push(ExecOutput::ResultSet(ResultSet { columns, rows }));
        Ok(())
    }

    fn describe_param_tds_metrics(ty: &SqlType) -> (u8, u8, i32, i32) {
        let prec = match ty {
            SqlType::Bit => 1,
            SqlType::TinyInt => 3,
            SqlType::SmallInt => 5,
            SqlType::Int => 10,
            SqlType::BigInt => 19,
            SqlType::Real => 24,
            SqlType::Float => 53,
            SqlType::Money => 19,
            SqlType::SmallMoney => 10,
            SqlType::Decimal { precision, .. } => *precision,
            SqlType::Date => 10,
            SqlType::DateTime => 23,
            SqlType::SmallDateTime => 16,
            SqlType::DateTime2(s) => 19 + if *s > 0 { *s + 1 } else { 0 },
            SqlType::Time(s) => 8 + if *s > 0 { *s + 1 } else { 0 },
            SqlType::DateTimeOffset(s) => 26 + if *s > 0 { *s + 1 } else { 0 },
            _ => 0,
        };
        let scale = match ty {
            SqlType::Money | SqlType::SmallMoney => 4,
            SqlType::Decimal { scale, .. } => *scale,
            SqlType::DateTime => 3,
            SqlType::SmallDateTime => 0,
            SqlType::DateTime2(s) | SqlType::Time(s) | SqlType::DateTimeOffset(s) => *s,
            _ => 0,
        };
        let tds_type = match ty {
            SqlType::Bit => 104,
            SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt => 38,
            SqlType::Real | SqlType::Float => 109,
            SqlType::Money | SqlType::SmallMoney => 110,
            SqlType::Decimal { .. } => 108,
            SqlType::Date => 40,
            SqlType::Time(_) => 41,
            SqlType::DateTime | SqlType::SmallDateTime => 111,
            SqlType::DateTime2(_) => 42,
            SqlType::DateTimeOffset(_) => 43,
            SqlType::UniqueIdentifier => 36,
            SqlType::Xml => 241,
            SqlType::VarChar(_) => 167,
            SqlType::Char(_) => 175,
            SqlType::NVarChar(_) => 231,
            SqlType::NChar(_) => 239,
            SqlType::VarBinary(_) => 165,
            SqlType::Binary(_) => 173,
            _ => 231,
        };
        let tds_len = match ty {
            SqlType::Xml => 0,
            SqlType::VarChar(None) | SqlType::NVarChar(None) | SqlType::VarBinary(None) => 0,
            SqlType::Decimal { .. } => 17,
            SqlType::Date => 3,
            SqlType::Time(_) => 5,
            SqlType::DateTime2(_) => 8,
            SqlType::DateTimeOffset(_) => 10,
            _ => ty.max_length_bytes() as i32,
        };
        (prec, scale, tds_type, tds_len)
    }

    fn run_sp_describe_parameter_encryption(
        &self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tsql = find_param(params, "tsql", 0)
            .ok_or_else(|| SqlError::syntax("sp_describe_parameter_encryption requires @tsql.", 1))?
            .value
            .to_display_string();
        let params_decl = find_param(params, "params", 1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();

        let mut declared_names: Vec<String> = Vec::new();
        if !params_decl.trim().is_empty() {
            for part in split_top_level_param_decls(&params_decl) {
                let first_tok = part.split_whitespace().next().unwrap_or("");
                if first_tok.starts_with('@') {
                    declared_names.push(first_tok.to_string());
                }
            }
        }
        if declared_names.is_empty()
            && let Ok(undeclared) = describe_undeclared_parameters(&tsql)
        {
            for (pname, _) in undeclared {
                declared_names.push(pname);
            }
        }

        let db_id = pockettsql_catalog::tde::lookup_database_id(&self.conn, &self.current_db());
        let mut param_crypto: HashMap<String, ColumnCryptoMeta> = HashMap::new();
        if let Ok(batch) = parse_batch(&tsql) {
            for st in &batch.statements {
                self.collect_param_crypto_from_stmt(st, db_id, &mut param_crypto);
            }
        }

        let mut cek_list: Vec<ColumnCryptoMeta> = Vec::new();
        let mut cek_ordinals: HashMap<(u32, u32), i32> = HashMap::new();
        let mut param_rows = Vec::with_capacity(declared_names.len());
        for (idx, pname) in declared_names.iter().enumerate() {
            let key = pname.trim_start_matches('@').to_ascii_lowercase();
            if let Some(cm) = param_crypto.get(&key) {
                let ord = *cek_ordinals.entry((cm.database_id, cm.cek_id)).or_insert_with(|| {
                    let next = cek_list.len() as i32;
                    cek_list.push(cm.clone());
                    next
                });
                param_rows.push(vec![
                    SqlValue::Int((idx + 1) as i32),
                    SqlValue::String(pname.clone()),
                    SqlValue::TinyInt(2), // AEAD_AES_256_CBC_HMAC_SHA_256
                    SqlValue::TinyInt(cm.encryption_type),
                    SqlValue::Int(ord),
                    SqlValue::TinyInt(1),
                ]);
            } else {
                param_rows.push(vec![
                    SqlValue::Int((idx + 1) as i32),
                    SqlValue::String(pname.clone()),
                    SqlValue::TinyInt(0),
                    SqlValue::TinyInt(0), // Plaintext
                    SqlValue::Null,
                    SqlValue::TinyInt(0),
                ]);
            }
        }

        let cek_cols = vec![
            ColumnMeta::new("column_encryption_key_ordinal", SqlType::Int, false, false),
            ColumnMeta::new("database_id", SqlType::Int, false, false),
            ColumnMeta::new("column_encryption_key_id", SqlType::Int, false, false),
            ColumnMeta::new("column_encryption_key_version", SqlType::Int, false, false),
            ColumnMeta::new(
                "column_encryption_key_metadata_version",
                SqlType::Binary(8),
                false,
                false,
            ),
            ColumnMeta::new(
                "column_encryption_key_encrypted_value",
                SqlType::VarBinary(Some(8000)),
                false,
                false,
            ),
            ColumnMeta::new(
                "column_master_key_store_provider_name",
                SqlType::NVarChar(Some(128)),
                false,
                false,
            ),
            ColumnMeta::new(
                "column_master_key_path",
                SqlType::NVarChar(Some(4000)),
                false,
                false,
            ),
            ColumnMeta::new(
                "column_encryption_key_encryption_algorithm_name",
                SqlType::NVarChar(Some(128)),
                false,
                false,
            ),
        ];
        let cek_rows: Vec<Vec<SqlValue>> = cek_list
            .into_iter()
            .enumerate()
            .map(|(ord, cm)| {
                vec![
                    SqlValue::Int(ord as i32),
                    SqlValue::Int(cm.database_id as i32),
                    SqlValue::Int(cm.cek_id as i32),
                    SqlValue::Int(cm.cek_version as i32),
                    SqlValue::Binary(cm.cek_md_version.to_vec()),
                    SqlValue::Binary(cm.encrypted_cek_value),
                    SqlValue::String(cm.provider_name),
                    SqlValue::String(cm.key_path),
                    SqlValue::String(cm.cek_algorithm),
                ]
            })
            .collect();

        let param_cols = vec![
            ColumnMeta::new("parameter_ordinal", SqlType::Int, false, false),
            ColumnMeta::new("parameter_name", SqlType::NVarChar(Some(128)), false, false),
            ColumnMeta::new("column_encryption_algorithm", SqlType::TinyInt, false, false),
            ColumnMeta::new("column_encryption_type", SqlType::TinyInt, false, false),
            ColumnMeta::new("column_encryption_key_ordinal", SqlType::Int, true, false),
            ColumnMeta::new("column_normalization_rule_version", SqlType::TinyInt, false, false),
        ];

        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: cek_cols,
            rows: cek_rows,
        }));
        outputs.push(ExecOutput::ResultSet(ResultSet {
            columns: param_cols,
            rows: param_rows,
        }));
        Ok(())
    }

    fn collect_param_crypto_from_stmt(
        &self,
        stmt: &Stmt,
        db_id: u32,
        out: &mut HashMap<String, ColumnCryptoMeta>,
    ) {
        let mut table_maps: Vec<(Option<String>, TableMeta, HashMap<String, ColumnCryptoMeta>)> =
            Vec::new();
        let mut load_tbl = |obj: &ObjectName, alias: Option<&str>| {
            let schema = obj.schema_name().unwrap_or("dbo");
            let name = obj.table_name();
            if let Ok(Some(tm)) = find_table(&self.conn, schema, name)
                && let Ok(cmap) = pockettsql_catalog::tde::load_table_column_crypto_map(
                    &self.conn,
                    db_id,
                    tm.object_id,
                )
                && !cmap.is_empty()
            {
                table_maps.push((alias.map(|s| s.to_ascii_lowercase()), tm, cmap));
            }
        };

        match stmt {
            Stmt::Insert(ins) => {
                load_tbl(&ins.table, None);
                if let Some((_, tm, cmap)) = table_maps.first()
                    && let Ok(tcols) = pockettsql_catalog::load_columns(&self.conn, tm.object_id)
                {
                    let target_names: Vec<String> = if ins.columns.is_empty() {
                        tcols
                            .iter()
                            .filter(|c| !c.is_identity && !c.is_computed)
                            .map(|c| c.name.clone())
                            .collect()
                    } else {
                        ins.columns.clone()
                    };
                    match &ins.source {
                        pockettsql_parser::InsertSource::Values(rows) => {
                            for row in rows {
                                for (expr, cname) in row.iter().zip(target_names.iter()) {
                                    if let Expr::Var(vname) = expr
                                        && let Some(cm) = cmap.get(&cname.to_ascii_lowercase())
                                    {
                                        out.insert(vname.to_ascii_lowercase(), cm.clone());
                                    }
                                }
                            }
                        }
                        pockettsql_parser::InsertSource::Select(sel) => {
                            self.collect_param_crypto_from_query(&sel.body, db_id, out);
                        }
                        _ => {}
                    }
                }
            }
            Stmt::Update(upd) => {
                load_tbl(&upd.target, None);
                for tr in &upd.from {
                    collect_crypto_tables_from_tref(self, tr, db_id, &mut table_maps);
                }
                for (cname, expr) in &upd.assignments {
                    if let Expr::Var(vname) = expr
                        && let Some(cm) = find_crypto_in_maps(&table_maps, None, cname)
                    {
                        out.insert(vname.to_ascii_lowercase(), cm);
                    }
                }
                if let Some(w) = &upd.where_clause {
                    collect_param_crypto_from_expr(w, &table_maps, out);
                }
            }
            Stmt::Delete(del) => {
                load_tbl(&del.target, None);
                for tr in &del.from {
                    collect_crypto_tables_from_tref(self, tr, db_id, &mut table_maps);
                }
                if let Some(w) = &del.where_clause {
                    collect_param_crypto_from_expr(w, &table_maps, out);
                }
            }
            Stmt::Select(sel) => {
                self.collect_param_crypto_from_query(&sel.body, db_id, out);
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                self.collect_param_crypto_from_stmt(then_branch, db_id, out);
                if let Some(el) = else_branch {
                    self.collect_param_crypto_from_stmt(el, db_id, out);
                }
            }
            _ => {}
        }
    }

    fn collect_param_crypto_from_query(
        &self,
        body: &SetExpr,
        db_id: u32,
        out: &mut HashMap<String, ColumnCryptoMeta>,
    ) {
        match body {
            SetExpr::Query(q) => {
                let mut table_maps = Vec::new();
                for tr in &q.from {
                    collect_crypto_tables_from_tref(self, tr, db_id, &mut table_maps);
                }
                if let Some(w) = &q.where_clause {
                    collect_param_crypto_from_expr(w, &table_maps, out);
                }
                if let Some(h) = &q.having {
                    collect_param_crypto_from_expr(h, &table_maps, out);
                }
            }
            SetExpr::SetOp { left, right, .. } => {
                self.collect_param_crypto_from_query(left, db_id, out);
                self.collect_param_crypto_from_query(right, db_id, out);
            }
            SetExpr::Parenthesized(inner) => {
                self.collect_param_crypto_from_query(&inner.body, db_id, out);
            }
        }
    }

    fn run_sp_xml_preparedocument(
        &mut self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let h_name = params
            .first()
            .and_then(|p| p.name.clone())
            .unwrap_or_else(|| "@hdoc".into());
        let xml_text = find_param(params, "xmltext", 1)
            .filter(|p| !p.value.is_null())
            .map(|p| p.value.to_display_string())
            .unwrap_or_else(|| "<root/>".into());
        pockettsql_catalog::xml::parse_xml(&xml_text)
            .map_err(|e| SqlError::new(6603, 16, 1, format!("XML parsing error: {e}")))?;
        let handle = self.next_xml_doc;
        self.next_xml_doc += 1;
        self.xml_docs.insert(handle, xml_text);
        outputs.push(ExecOutput::ReturnValue {
            name: h_name,
            sql_type: SqlType::Int,
            value: SqlValue::Int(handle),
        });
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(0),
        });
        Ok(())
    }

    fn run_sp_xml_removedocument(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let handle = find_param(params, "hdoc", 0)
            .and_then(|p| p.value.as_i64().ok().flatten())
            .unwrap_or(0) as i32;
        self.xml_docs.remove(&handle);
        Ok(())
    }

    fn run_sp_describe_first_result_set(
        &self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tsql = find_param(params, "tsql", 0)
            .ok_or_else(|| SqlError::syntax("sp_describe_first_result_set requires @tsql.", 1))?
            .value
            .to_display_string();

        let batch = parse_batch(&tsql)?;
        let undeclared = describe_undeclared_parameters(&tsql).unwrap_or_default();

        struct DescribeVars {
            vars: HashMap<String, (SqlType, SqlValue)>,
            fallback: EmptySessionVars,
        }
        impl SessionVarsView for DescribeVars {
            fn get_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
                self.vars.get(&name.to_ascii_lowercase()).cloned()
            }
            fn get_sys_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
                self.fallback.get_sys_var(name)
            }
            fn last_identity(&self) -> Option<i64> {
                None
            }
            fn last_catch_error(&self) -> Option<&SqlError> {
                None
            }
        }

        let mut vars_map = HashMap::new();
        for (name, ty) in undeclared {
            vars_map.insert(
                name.trim_start_matches('@').to_ascii_lowercase(),
                (ty, SqlValue::Null),
            );
        }
        let dvars = DescribeVars {
            vars: vars_map,
            fallback: EmptySessionVars,
        };

        let mut result_cols = Vec::new();
        for s in &batch.statements {
            if let Stmt::Select(sel) = s {
                let bound = bind_select(sel, &self.conn, &dvars)?;
                result_cols = bound.columns;
                break;
            }
        }

        let columns = vec![
            ColumnMeta::new("is_hidden", SqlType::Bit, false, false),
            ColumnMeta::new("column_ordinal", SqlType::Int, false, false),
            ColumnMeta::new("name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("is_nullable", SqlType::Bit, false, false),
            ColumnMeta::new("system_type_id", SqlType::Int, false, false),
            ColumnMeta::new("system_type_name", SqlType::NVarChar(Some(256)), true, false),
            ColumnMeta::new("max_length", SqlType::SmallInt, false, false),
            ColumnMeta::new("precision", SqlType::TinyInt, false, false),
            ColumnMeta::new("scale", SqlType::TinyInt, false, false),
            ColumnMeta::new("collation_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("user_type_id", SqlType::Int, true, false),
            ColumnMeta::new("user_type_database", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("user_type_schema", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("user_type_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new(
                "assembly_qualified_type_name",
                SqlType::NVarChar(Some(4000)),
                true,
                false,
            ),
            ColumnMeta::new("xml_collection_id", SqlType::Int, true, false),
            ColumnMeta::new("xml_collection_database", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("xml_collection_schema", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("xml_collection_name", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("is_xml_document", SqlType::Bit, false, false),
            ColumnMeta::new("is_case_sensitive", SqlType::Bit, false, false),
            ColumnMeta::new("is_fixed_length_clr_type", SqlType::Bit, false, false),
            ColumnMeta::new("source_server", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("source_database", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("source_schema", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("source_table", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("source_column", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("is_identity_column", SqlType::Bit, true, false),
            ColumnMeta::new("is_part_of_unique_key", SqlType::Bit, true, false),
            ColumnMeta::new("is_updateable", SqlType::Bit, true, false),
            ColumnMeta::new("is_computed_column", SqlType::Bit, true, false),
            ColumnMeta::new("is_sparse_column_set", SqlType::Bit, true, false),
            ColumnMeta::new("ordinal_in_order_by_list", SqlType::SmallInt, true, false),
            ColumnMeta::new("order_by_is_descending", SqlType::Bit, true, false),
            ColumnMeta::new("order_by_list_length", SqlType::SmallInt, true, false),
            ColumnMeta::new("tds_type_id", SqlType::Int, true, false),
            ColumnMeta::new("tds_length", SqlType::Int, true, false),
            ColumnMeta::new("tds_collation_id", SqlType::Int, true, false),
            ColumnMeta::new("tds_collation_sort_id", SqlType::TinyInt, true, false),
        ];

        let rows = result_cols
            .into_iter()
            .enumerate()
            .map(|(i, c)| {
                let (prec, scale) = c.sql_type.catalog_precision_scale();
                let collation = if c.sql_type.is_string() {
                    SqlValue::String("SQL_Latin1_General_CP1_CI_AS".into())
                } else {
                    SqlValue::Null
                };
                vec![
                    SqlValue::Bit(false),
                    SqlValue::Int((i + 1) as i32),
                    if c.name.is_empty() {
                        SqlValue::Null
                    } else {
                        SqlValue::String(c.name)
                    },
                    SqlValue::Bit(c.nullable),
                    SqlValue::Int(c.sql_type.system_type_id() as i32),
                    SqlValue::String(c.sql_type.sql_server_name().into()),
                    SqlValue::SmallInt(c.sql_type.max_length_bytes()),
                    SqlValue::TinyInt(prec),
                    SqlValue::TinyInt(scale),
                    collation,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Bit(false),
                    SqlValue::Bit(false),
                    SqlValue::Bit(false),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Bit(c.is_identity),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Bit(false),
                    SqlValue::Bit(false),
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                    SqlValue::Null,
                ]
            })
            .collect();

        outputs.push(ExecOutput::ResultSet(ResultSet { columns, rows }));
        Ok(())
    }

    fn run_sp_tablecollations(
        &self,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let obj_str = params
            .first()
            .map(|p| p.value.to_display_string())
            .unwrap_or_default();
        let cleaned = obj_str.replace(['[', ']', '`', '"'], "");
        let parts: Vec<&str> = cleaned.split('.').filter(|s| !s.is_empty()).collect();
        let (schema, table) = match parts.len() {
            0 => ("dbo", ""),
            1 => ("dbo", parts[0]),
            _ => (parts[parts.len() - 2], parts[parts.len() - 1]),
        };
        let columns = vec![
            ColumnMeta::new("colid", SqlType::Int, false, false),
            ColumnMeta::new("name", SqlType::NVarChar(Some(128)), false, false),
            ColumnMeta::new("tds_collation", SqlType::Binary(5), true, false),
            ColumnMeta::new("name_col", SqlType::NVarChar(Some(128)), true, false),
        ];
        let mut rows = Vec::new();
        if let Some(tm) = find_table(&self.conn, schema, table)? {
            for col in tm.columns {
                let is_char = matches!(
                    col.sql_type,
                    SqlType::Char(_) | SqlType::VarChar(_) | SqlType::NChar(_) | SqlType::NVarChar(_)
                );
                rows.push(vec![
                    SqlValue::Int(col.column_id),
                    SqlValue::String(col.name),
                    if is_char {
                        SqlValue::Binary(vec![0x09, 0x04, 0xD0, 0x00, 0x34])
                    } else {
                        SqlValue::Null
                    },
                    if is_char {
                        SqlValue::String("SQL_Latin1_General_CP1_CI_AS".into())
                    } else {
                        SqlValue::Null
                    },
                ]);
            }
        }
        outputs.push(ExecOutput::ResultSet(ResultSet { columns, rows }));
        Ok(())
    }

    fn run_sp_rename(&mut self, params: &[RpcParam]) -> Result<(), SqlError> {
        let obj_raw = find_param(params, "objname", 0)
            .ok_or_else(|| SqlError::syntax("sp_rename requires @objname.", 1))?
            .value
            .to_display_string();
        let new_raw = find_param(params, "newname", 1)
            .ok_or_else(|| SqlError::syntax("sp_rename requires @newname.", 1))?
            .value
            .to_display_string();
        let obj_type = find_param(params, "objtype", 2)
            .map(|p| p.value.to_display_string().to_ascii_uppercase())
            .unwrap_or_else(|| "OBJECT".into());
        let clean_new = new_raw
            .trim()
            .trim_matches(|c| c == '[' || c == ']')
            .to_string();
        let clean_obj = obj_raw.replace(['[', ']'], "");
        let parts: Vec<&str> = clean_obj.split('.').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();

        if obj_type == "COLUMN" {
            if parts.len() < 2 {
                return Err(SqlError::syntax("sp_rename COLUMN requires table.column.", 1));
            }
            let (schema, tbl, old_col) = match parts.len() {
                2 => ("dbo", parts[0], parts[1]),
                _ => (parts[parts.len() - 3], parts[parts.len() - 2], parts[parts.len() - 1]),
            };
            let meta = find_table(&self.conn, schema, tbl)?
                .ok_or_else(|| SqlError::invalid_object(&obj_raw))?;
            self.conn
                .execute_batch(&format!(
                    "ALTER TABLE {} RENAME COLUMN {} TO {}",
                    sqlite_ident(&meta.physical_name),
                    sqlite_ident(old_col),
                    sqlite_ident(&clean_new)
                ))
                .map_err(|e| self.map_sqlite_err(e))?;
            self.conn
                .execute(
                    "UPDATE __sys_columns SET name = ?1 WHERE object_id = ?2 AND name = ?3 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![clean_new, meta.object_id, old_col],
                )
                .map_err(|e| self.map_sqlite_err(e))?;
        } else if obj_type == "INDEX" {
            if parts.len() < 2 {
                return Err(SqlError::syntax("sp_rename INDEX requires table.index.", 1));
            }
            let (schema, tbl, old_idx) = match parts.len() {
                2 => ("dbo", parts[0], parts[1]),
                _ => (
                    parts[parts.len() - 3],
                    parts[parts.len() - 2],
                    parts[parts.len() - 1],
                ),
            };
            let meta = find_table(&self.conn, schema, tbl)?
                .ok_or_else(|| SqlError::invalid_object(&obj_raw))?;
            let old_phys = format!("{}__{}", meta.physical_name, old_idx.to_ascii_lowercase());
            let new_phys = format!("{}__{}", meta.physical_name, clean_new.to_ascii_lowercase());
            let old_bare = old_phys.split_once('.').map(|(_, b)| b).unwrap_or(&old_phys);
            let new_bare = new_phys.split_once('.').map(|(_, b)| b).unwrap_or(&new_phys);
            let db_prefix = meta
                .physical_name
                .split_once('.')
                .map(|(s, _)| s)
                .unwrap_or("main");
            let idx_sql_opt: Option<String> = self
                .conn
                .query_row(
                    &format!(
                        "SELECT sql FROM {}.sqlite_master WHERE type = 'index' AND LOWER(name) = LOWER(?1)",
                        sqlite_ident(db_prefix)
                    ),
                    params![old_bare],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            if let Some(old_sql) = idx_sql_opt {
                self.conn
                    .execute_batch(&format!("DROP INDEX IF EXISTS {}", sqlite_ident(&old_phys)))
                    .map_err(|e| self.map_sqlite_err(e))?;
                let new_sql = old_sql.replacen(old_bare, new_bare, 1);
                self.conn
                    .execute_batch(&new_sql)
                    .map_err(|e| self.map_sqlite_err(e))?;
            }
            self.conn
                .execute(
                    "UPDATE __sys_indexes SET name = ?1 WHERE object_id = ?2 AND name = ?3 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![clean_new, meta.object_id, old_idx],
                )
                .map_err(|e| self.map_sqlite_err(e))?;
        } else {
            let (schema, old_tbl) = match parts.len() {
                0 => return Err(SqlError::invalid_object(&obj_raw)),
                1 => ("dbo", parts[0]),
                _ => (parts[parts.len() - 2], parts[parts.len() - 1]),
            };
            let meta = find_table(&self.conn, schema, old_tbl)?
                .ok_or_else(|| SqlError::invalid_object(&obj_raw))?;
            let new_phys = format!("{}__{}", schema.to_ascii_lowercase(), clean_new.to_ascii_lowercase());
            self.conn
                .execute_batch(&format!(
                    "ALTER TABLE {} RENAME TO {}",
                    sqlite_ident(&meta.physical_name),
                    sqlite_ident(&new_phys)
                ))
                .map_err(|e| self.map_sqlite_err(e))?;
            self.conn
                .execute(
                    "UPDATE __sys_tables SET name = ?1, physical_name = ?2 WHERE object_id = ?3",
                    params![clean_new, new_phys, meta.object_id],
                )
                .map_err(|e| self.map_sqlite_err(e))?;
        }
        Ok(())
    }

    pub(crate) fn map_sqlite_err(&self, err: rusqlite::Error) -> SqlError {
        self.map_sqlite_err_inner(err, None)
    }

    fn map_sqlite_err_for_write(
        &self,
        err: rusqlite::Error,
        bound: &pockettsql_binder::BoundWrite,
    ) -> SqlError {
        self.map_sqlite_err_inner(err, Some(bound))
    }

    fn map_sqlite_err_inner(
        &self,
        err: rusqlite::Error,
        bound: Option<&pockettsql_binder::BoundWrite>,
    ) -> SqlError {
        let msg = err.to_string();
        if let Some(pos) = msg.find("TSQL_ERR_") {
            let after = &msg[pos + "TSQL_ERR_".len()..];
            if let Some((head, rest)) = after.split_once(':') {
                let parts: Vec<&str> = head.split('_').collect();
                if let Some(code) = parts.first().and_then(|s| s.parse::<i32>().ok()) {
                    let sev = parts.get(1).and_then(|s| s.parse::<u8>().ok()).unwrap_or(16);
                    let state = parts.get(2).and_then(|s| s.parse::<u8>().ok()).unwrap_or(1);
                    return SqlError::new(code, sev, state, rest.trim());
                }
            }
        }
        if let Some(pos) = msg.find("no such function:") {
            let fname = msg[pos + "no such function:".len()..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim();
            return SqlError::new(
                195,
                15,
                10,
                format!("'{fname}' is not a recognized built-in function name."),
            );
        }
        if let rusqlite::Error::SqliteFailure(f, detail) = &err {
            if f.code == rusqlite::ErrorCode::OperationInterrupted {
                return SqlError::new(
                    0,
                    11,
                    0,
                    "A severe error occurred on the current command. Operation cancelled by user.",
                );
            }
            if f.code == rusqlite::ErrorCode::ConstraintViolation {
                let d = detail.as_deref().unwrap_or(&msg);
                let db_now = self.current_db();
                let verb = self.current_dml_verb;
                if let Some(after) = d.strip_prefix("NOT NULL constraint failed:") {
                    let col_ref = after.trim();
                    let (phys, raw_col) = col_ref.split_once('.').unwrap_or(("", col_ref));
                    let (schema_name, table_name, col_name) = self
                        .resolve_physical_col_meta(phys, raw_col)
                        .unwrap_or_else(|| ("dbo".into(), phys.into(), raw_col.into()));
                    return SqlError::new(
                        515,
                        16,
                        2,
                        format!(
                            "Cannot insert the value NULL into column '{col_name}', table '{db_now}.{schema_name}.{table_name}'; column does not allow nulls. {verb} fails."
                        ),
                    );
                }
                if let Some(after) = d.strip_prefix("UNIQUE constraint failed:") {
                    let items: Vec<&str> = after.split(',').map(|s| s.trim()).collect();
                    let phys = items
                        .first()
                        .and_then(|s| s.split_once('.').map(|(p, _)| p))
                        .unwrap_or("");
                    let col_names: Vec<String> = items
                        .iter()
                        .map(|s| s.split_once('.').map(|(_, c)| c).unwrap_or(s).to_string())
                        .collect();
                    if let Some((oid, schema_name, table_name)) = self.resolve_physical_table(phys) {
                        let cols_joined = col_names.join(",");
                        let idx_row: Option<(String, i64, i64)> = self
                            .conn
                            .query_row(
                                "SELECT name, is_primary_key, is_unique_constraint FROM __sys_indexes WHERE object_id = ?1 AND is_unique = 1 AND columns_json = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                                params![oid, cols_joined],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                            )
                            .optional()
                            .ok()
                            .flatten();
                        let dup_val = bound
                            .map(|bw| extract_dup_key_hint(bw, &col_names))
                            .unwrap_or_default();
                        if let Some((idx_name, is_pk, is_uq_con)) = idx_row {
                            if is_pk != 0 {
                                return SqlError::new(
                                    2627,
                                    14,
                                    1,
                                    format!(
                                        "Violation of PRIMARY KEY constraint '{idx_name}'. Cannot insert duplicate key in object '{schema_name}.{table_name}'. The duplicate key value is ({dup_val})."
                                    ),
                                );
                            }
                            if is_uq_con != 0 {
                                return SqlError::new(
                                    2627,
                                    14,
                                    1,
                                    format!(
                                        "Violation of UNIQUE KEY constraint '{idx_name}'. Cannot insert duplicate key in object '{schema_name}.{table_name}'. The duplicate key value is ({dup_val})."
                                    ),
                                );
                            }
                            return SqlError::new(
                                2601,
                                14,
                                1,
                                format!(
                                    "Cannot insert duplicate key row in object '{schema_name}.{table_name}' with unique index '{idx_name}'. The duplicate key value is ({dup_val})."
                                ),
                            );
                        }
                    }
                    return SqlError::unique_violation(format!(
                        "Violation of PRIMARY KEY or UNIQUE constraint. ({d})"
                    ));
                }
                if let Some(after) = d.strip_prefix("CHECK constraint failed:") {
                    let ck_raw = after.trim().trim_matches('"');
                    if let Some((ck_name, schema_name, table_name, col_opt)) =
                        self.resolve_check_constraint_meta(ck_raw)
                    {
                        let col_suffix = match col_opt {
                            Some(col) if !col.is_empty() => format!(", column '{col}'"),
                            _ => String::new(),
                        };
                        return SqlError::new(
                            547,
                            16,
                            0,
                            format!(
                                "The {verb} statement conflicted with the CHECK constraint \"{ck_name}\". The conflict occurred in database \"{db_now}\", table \"{schema_name}.{table_name}\"{col_suffix}."
                            ),
                        );
                    }
                    return SqlError::new(
                        547,
                        16,
                        0,
                        format!(
                            "The {verb} statement conflicted with the CHECK constraint \"{ck_raw}\"."
                        ),
                    );
                }
                let upper = d.to_ascii_uppercase();
                if upper.contains("FOREIGN KEY") {
                    if let Some((fk_name, schema_name, table_name, col_name, is_ref)) =
                        self.resolve_fk_constraint_meta(verb)
                    {
                        let kind = if is_ref { "REFERENCE" } else { "FOREIGN KEY" };
                        return SqlError::new(
                            547,
                            16,
                            0,
                            format!(
                                "The {verb} statement conflicted with the {kind} constraint \"{fk_name}\". The conflict occurred in database \"{db_now}\", table \"{schema_name}.{table_name}\", column '{col_name}'."
                            ),
                        );
                    }
                    return SqlError::fk_violation(format!(
                        "The statement conflicted with the FOREIGN KEY constraint. ({d})"
                    ));
                }
            }
        }
        SqlError::internal(msg)
    }

    fn resolve_physical_table(&self, phys: &str) -> Option<(i64, String, String)> {
        self.conn
            .query_row(
                "SELECT t.object_id, s.name, t.name FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE t.physical_name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![phys],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten()
    }

    fn resolve_physical_col_meta(
        &self,
        phys: &str,
        raw_col: &str,
    ) -> Option<(String, String, String)> {
        let (oid, schema_name, table_name) = self.resolve_physical_table(phys)?;
        let col_name: String = self
            .conn
            .query_row(
                "SELECT name FROM __sys_columns WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![oid, raw_col],
                |r| r.get(0),
            )
            .ok()
            .unwrap_or_else(|| raw_col.to_string());
        Some((schema_name, table_name, col_name))
    }

    fn resolve_check_constraint_meta(
        &self,
        ck_raw: &str,
    ) -> Option<(String, String, String, Option<String>)> {
        let (ck_name, oid, col_id, ck_def): (String, i64, i64, String) = self
            .conn
            .query_row(
                "SELECT name, parent_object_id, parent_column_id, definition FROM __sys_check_constraints WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![ck_raw],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .ok()
            .flatten()
            .or_else(|| {
                let oid = self.current_dml_target_oid?;
                self.conn
                    .query_row(
                        "SELECT name, parent_object_id, parent_column_id, definition FROM __sys_check_constraints WHERE parent_object_id = ?1 LIMIT 1",
                        params![oid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()
                    .ok()
                    .flatten()
            })?;
        let (schema_name, table_name): (String, String) = self
            .conn
            .query_row(
                "SELECT s.name, t.name FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE t.object_id = ?1 LIMIT 1",
                params![oid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()?;
        let col_opt = if col_id > 0 {
            self.conn
                .query_row(
                    "SELECT name FROM __sys_columns WHERE object_id = ?1 AND column_id = ?2 LIMIT 1",
                    params![oid, col_id],
                    |r| r.get::<_, String>(0),
                )
                .ok()
        } else {
            let mut stmt = self
                .conn
                .prepare("SELECT name FROM __sys_columns WHERE object_id = ?1 ORDER BY column_id")
                .ok()?;
            let cols: Vec<String> = stmt
                .query_map(params![oid], |r| r.get::<_, String>(0))
                .ok()?
                .filter_map(|r| r.ok())
                .collect();
            let def_low = ck_def.to_ascii_lowercase();
            let matched: Vec<String> = cols
                .into_iter()
                .filter(|c| def_low.contains(&c.to_ascii_lowercase()))
                .collect();
            if matched.len() == 1 {
                Some(matched[0].clone())
            } else {
                None
            }
        };
        Some((ck_name, schema_name, table_name, col_opt))
    }

    fn resolve_fk_constraint_meta(
        &self,
        verb: &str,
    ) -> Option<(String, String, String, String, bool)> {
        let oid = self.current_dml_target_oid?;
        let is_del = verb.eq_ignore_ascii_case("DELETE");
        let (fk_name, target_oid, cols_str): (String, i64, String) = if is_del {
            self.conn
                .query_row(
                    "SELECT name, parent_object_id, parent_columns FROM __sys_fks WHERE referenced_object_id = ?1 LIMIT 1",
                    params![oid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .ok()?
        } else {
            self.conn
                .query_row(
                    "SELECT name, referenced_object_id, referenced_columns FROM __sys_fks WHERE parent_object_id = ?1 LIMIT 1",
                    params![oid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .ok()?
        };
        let (schema_name, table_name): (String, String) = self
            .conn
            .query_row(
                "SELECT s.name, t.name FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE t.object_id = ?1 LIMIT 1",
                params![target_oid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()?;
        let first_col = cols_str.split(',').next().unwrap_or("").trim().to_string();
        Some((fk_name, schema_name, table_name, first_col, is_del))
    }

    fn create_temp_table(
        &mut self,
        name: &str,
        columns: &[ColumnDef],
        constraints: &[TableConstraint],
        if_not_exists: bool,
    ) -> Result<TableMeta, SqlError> {
        let key = name.to_ascii_lowercase();
        if let Some(existing) = self.temp_tables.get(&key) {
            if if_not_exists {
                return Ok(existing.clone());
            }
            return Err(SqlError::object_already_exists(name));
        }

        self.temp_counter += 1;
        let clean: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let phys = format!("__tmp_{}_{}", self.temp_counter, clean.to_ascii_lowercase());
        let ddl = build_temp_table_ddl(&phys, columns, constraints, &self.conn)?;
        self.conn
            .execute_batch(&ddl)
            .map_err(|e| self.map_sqlite_err(e))?;

        let mut pk_cols: Vec<String> = Vec::new();
        for c in constraints {
            if let TableConstraint::PrimaryKey { columns: pkc, .. } = c {
                for pc in pkc {
                    pk_cols.push(pc.to_ascii_lowercase());
                }
            }
        }
        for col in columns {
            if col.is_primary_key && !pk_cols.contains(&col.name.to_ascii_lowercase()) {
                pk_cols.push(col.name.to_ascii_lowercase());
            }
        }

        let cols_meta: Vec<ColumnCatalogMeta> = columns
            .iter()
            .enumerate()
            .map(|(i, col)| {
                let (eff_ty, alias_null) = resolve_sql_type_alias(&self.conn, &col.sql_type)
                    .unwrap_or_else(|_| (col.sql_type.clone(), None));
                let eff_nullable = col.nullable.or(alias_null);
                let is_pk = col.is_primary_key || pk_cols.contains(&col.name.to_ascii_lowercase());
                let col_collation = if eff_ty.is_string() {
                    Some(
                        col.collation
                            .as_deref()
                            .and_then(pockettsql_types::canonical_collation_name)
                            .unwrap_or("SQL_Latin1_General_CP1_CI_AS")
                            .to_string(),
                    )
                } else {
                    None
                };
                ColumnCatalogMeta {
                    column_id: (i + 1) as i32,
                    name: col.name.clone(),
                    sql_type: eff_ty,
                    nullable: eff_nullable.unwrap_or(!is_pk),
                    is_identity: col.identity.is_some(),
                    identity_seed: col.identity.map(|x| x.0).unwrap_or(1),
                    identity_increment: col.identity.map(|x| x.1).unwrap_or(1),
                    is_primary_key: is_pk,
                    is_computed: col.computed_expr.is_some(),
                    default_expr: None,
                    collation_name: col_collation,
                    masking_function: col.masking_function.clone(),
                }
            })
            .collect();

        let meta = TableMeta {
            object_id: -(self.temp_counter as i64),
            schema_id: 1,
            schema_name: "tempdb".into(),
            table_name: name.to_string(),
            physical_name: phys,
            filegroup: "PRIMARY".into(),
            columns: cols_meta,
        };
        self.temp_tables.insert(key, meta.clone());
        Ok(meta)
    }

    fn drop_single_table(
        &mut self,
        name: &ObjectName,
        if_exists: bool,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tbl = name.table_name();
        if name.parts.len() == 1 && tbl.starts_with("##") {
            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                "tempdb",
                &self.runtime.read().login_name,
            )));
            let (_, tconn) = self.instance.open_database_connection("tempdb", rt)?;
            execute_drop_table(&tconn, name, if_exists)
        } else if name.parts.len() == 1 && tbl.starts_with('#') {
            self.drop_temp_table(tbl, if_exists)
        } else {
            let sch = name.schema_name().unwrap_or("dbo").to_string();
            let obj = tbl.to_string();
            let cmd_txt = format!("DROP TABLE {}", name.display());
            self.run_with_ddl_trigger(
                "DROP_TABLE",
                &sch,
                &obj,
                "TABLE",
                &cmd_txt,
                outputs,
                |s| execute_drop_table(&s.conn, name, if_exists),
            )
        }
    }

    fn drop_temp_table(&mut self, name: &str, if_exists: bool) -> Result<(), SqlError> {
        let key = name.to_ascii_lowercase();
        if let Some(meta) = self.temp_tables.remove(&key) {
            self.conn
                .execute_batch(&format!(
                    "DROP TABLE IF EXISTS {}",
                    sqlite_ident(&meta.physical_name)
                ))
                .map_err(|e| self.map_sqlite_err(e))?;
            Ok(())
        } else if if_exists {
            Ok(())
        } else {
            Err(SqlError::invalid_object(name))
        }
    }

    fn cleanup_table_vars(&mut self) {
        let at_keys: Vec<String> = self
            .temp_tables
            .keys()
            .filter(|k| k.starts_with('@'))
            .cloned()
            .collect();
        for k in at_keys {
            if let Some(meta) = self.temp_tables.remove(&k) {
                let _ = self.conn.execute_batch(&format!(
                    "DROP TABLE IF EXISTS {}",
                    sqlite_ident(&meta.physical_name)
                ));
            }
        }
    }

    fn sync_runtime_set_options(&self) {
        let mut rt = self.runtime.write();
        rt.datefirst = self.datefirst;
        rt.dateformat = self.dateformat.clone();
        rt.arithabort = self.arithabort;
        rt.arithignore = self.arithignore;
        rt.ansi_warnings = self.ansi_warnings;
        rt.ansi_nulls = self.ansi_nulls;
        rt.ansi_padding = self.ansi_padding;
        rt.concat_null_yields_null = self.concat_null_yields_null;
        rt.quoted_identifier = self.quoted_identifier;
        rt.numeric_roundabort = self.numeric_roundabort;
        rt.textsize = self.textsize;
        rt.context_info = self.context_info.clone();
        rt.isolation_level = match self.isolation_level {
            IsolationLevel::ReadUncommitted => 1,
            IsolationLevel::ReadCommitted | IsolationLevel::ReadCommittedSnapshot => 2,
            IsolationLevel::RepeatableRead => 3,
            IsolationLevel::Serializable => 4,
            IsolationLevel::Snapshot => 5,
        };
        rt.lock_timeout_ms = self.lock_timeout_ms;
        rt.deadlock_priority = self.deadlock_priority;
        rt.row_count = self.rowcount as i64;
        rt.prev_error = self.last_error;
        rt.ansi_null_dflt_on = self.ansi_null_dflt_on;
        rt.ansi_defaults = self.ansi_warnings
            && self.ansi_nulls
            && self.ansi_padding
            && self.ansi_null_dflt_on
            && !self.quoted_identifier
            && self.implicit_transactions;
        rt.language = self.language.clone();
        rt.options_bitmask = self.options_bitmask();
    }

    fn sync_cursor_status(&self) {
        let mut map = HashMap::new();
        for (name, c) in &self.cursors {
            let code = if !c.is_open {
                -1
            } else if c.rows.is_empty() {
                0
            } else {
                1
            };
            map.insert(("local".to_string(), name.clone()), code);
        }
        for (name, c) in &self.global_cursors {
            let code = if !c.is_open {
                -1
            } else if c.rows.is_empty() {
                0
            } else {
                1
            };
            map.insert(("global".to_string(), name.clone()), code);
        }
        for (name, opt_c) in &self.cursor_vars {
            let code = match opt_c {
                None => -2,
                Some(c) if !c.is_open => -1,
                Some(c) if c.rows.is_empty() => 0,
                Some(_) => 1,
            };
            map.insert(("variable".to_string(), format!("@{name}")), code);
            map.insert(("variable".to_string(), name.clone()), code);
        }
        self.runtime.write().cursor_status = map;
    }

    fn has_nondefault_planner_set_options(&self) -> bool {
        !self.ansi_nulls
            || !self.concat_null_yields_null
            || !self.quoted_identifier
            || !self.arithabort
            || self.arithignore
            || !self.ansi_warnings
            || self.rowcount_limit > 0
    }

    fn options_bitmask(&self) -> i32 {
        let mut mask = 0i32;
        if self.implicit_transactions {
            mask |= 2;
        }
        if self.cursor_close_on_commit {
            mask |= 4;
        }
        if self.ansi_warnings {
            mask |= 8;
        }
        if self.ansi_padding {
            mask |= 16;
        }
        if self.ansi_nulls {
            mask |= 32;
        }
        if self.arithabort {
            mask |= 64;
        }
        if self.arithignore {
            mask |= 128;
        }
        if self.quoted_identifier {
            mask |= 256;
        }
        if self.nocount {
            mask |= 512;
        }
        if self.ansi_null_dflt_on {
            mask |= 1024;
        }
        if self.concat_null_yields_null {
            mask |= 4096;
        }
        if self.numeric_roundabort {
            mask |= 8192;
        }
        if self.xact_abort {
            mask |= 16384;
        }
        mask
    }

    fn snapshot_table_vars(&self) -> Vec<TableVarSnapshot> {
        let mut out = Vec::new();
        for (k, meta) in &self.temp_tables {
            if !k.starts_with('@') {
                continue;
            }
            let phys = &meta.physical_name;
            let Ok(ddl) = self.conn.query_row(
                "SELECT sql FROM sqlite_temp_master WHERE type='table' AND name = ?1",
                rusqlite::params![phys],
                |r| r.get::<_, String>(0),
            ) else {
                continue;
            };
            let mut idx_ddls = Vec::new();
            if let Ok(mut istmt) = self.conn.prepare(
                "SELECT sql FROM sqlite_temp_master WHERE type='index' AND tbl_name = ?1 AND sql IS NOT NULL",
            ) && let Ok(mut irows) = istmt.query(rusqlite::params![phys])
            {
                while let Ok(Some(r)) = irows.next() {
                    if let Ok(s) = r.get::<_, String>(0) {
                        idx_ddls.push(s);
                    }
                }
            }
            let mut saved_rows = Vec::new();
            let sel_sql = format!("SELECT * FROM {}", sqlite_ident(phys));
            if let Ok(mut qstmt) = self.conn.prepare(&sel_sql) {
                let ncols = qstmt.column_count();
                if let Ok(mut qrows) = qstmt.query([]) {
                    while let Ok(Some(r)) = qrows.next() {
                        let mut vals = Vec::with_capacity(ncols);
                        for i in 0..ncols {
                            vals.push(r.get::<_, rusqlite::types::Value>(i).unwrap_or(rusqlite::types::Value::Null));
                        }
                        saved_rows.push(vals);
                    }
                }
            }
            out.push((phys.clone(), ddl, idx_ddls, saved_rows));
        }
        out
    }

    fn restore_table_vars(&self, snap: Vec<TableVarSnapshot>) {
        for (phys, ddl, idx_ddls, rows) in snap {
            let _ = self
                .conn
                .execute_batch(&format!("DROP TABLE IF EXISTS {}", sqlite_ident(&phys)));
            if self.conn.execute_batch(&ddl).is_err() {
                continue;
            }
            for idx_sql in idx_ddls {
                let _ = self.conn.execute_batch(&idx_sql);
            }
            if let Some(first) = rows.first()
                && !first.is_empty()
            {
                let placeholders: Vec<String> = (1..=first.len()).map(|i| format!("?{i}")).collect();
                let ins_sql = format!(
                    "INSERT INTO {} VALUES ({})",
                    sqlite_ident(&phys),
                    placeholders.join(", ")
                );
                if let Ok(mut stmt) = self.conn.prepare(&ins_sql) {
                    for row in rows {
                        let _ = stmt.execute(rusqlite::params_from_iter(row.iter()));
                    }
                }
            }
        }
    }

    fn prune_rolled_back_temp_tables(&mut self) {
        let stale: Vec<String> = self
            .temp_tables
            .iter()
            .filter(|(k, meta)| {
                !k.starts_with('@')
                    && self
                        .conn
                        .query_row(
                            "SELECT COUNT(*) FROM sqlite_temp_master WHERE type='table' AND name = ?1",
                            rusqlite::params![&meta.physical_name],
                            |r| r.get::<_, i64>(0),
                        )
                        .unwrap_or(0)
                        == 0
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in stale {
            self.temp_tables.remove(&k);
        }
    }

    fn exec_select_into(
        &mut self,
        sel: &SelectStmt,
        dest: &ObjectName,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let bound = bind_select(sel, &self.conn, self)?;
        let rs = self.run_bound_query(&bound)?;

        let mut col_defs = Vec::with_capacity(bound.columns.len());
        for (i, c) in bound.columns.iter().enumerate() {
            let cname = if c.name.is_empty() {
                format!("col_{}", i + 1)
            } else {
                c.name.clone()
            };
            col_defs.push(ColumnDef {
                name: cname,
                sql_type: c.sql_type.clone(),
                nullable: Some(true),
                identity: None,
                default: None,
                is_primary_key: false,
                is_unique: false,
                references: None,
                fk_constraint_name: None,
                collation: None,
                computed_expr: None,
                persisted: false,
                check_expr: None,
                check_constraint_name: None,
                is_row_start: false,
                is_row_end: false,
                masking_function: None,
                encrypted_with: None,
            });
        }

        let dest_name = dest.table_name();
        let meta = if dest.parts.len() == 1 && (dest_name.starts_with('#') || dest_name.starts_with('@')) {
            self.create_temp_table(dest_name, &col_defs, &[], false)?
        } else {
            let ct = CreateTableStmt {
                name: dest.clone(),
                columns: col_defs,
                constraints: Vec::new(),
                period_system_time: None,
                system_versioning: false,
                history_table: None,
                filegroup: None,
            };
            execute_create_table(&self.conn, &ct)?;
            self.resolve_user_table(dest)?
        };

        if !rs.rows.is_empty() && !meta.columns.is_empty() {
            let cols_sql: Vec<String> = meta.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
            let placeholders: Vec<String> = (1..=meta.columns.len()).map(|i| format!("?{i}")).collect();
            let ins_sql = format!(
                "INSERT INTO {} ({}) VALUES ({})",
                sqlite_ident(&meta.physical_name),
                cols_sql.join(", "),
                placeholders.join(", ")
            );
            let mut stmt = self
                .conn
                .prepare(&ins_sql)
                .map_err(|e| self.map_sqlite_err(e))?;
            for row in &rs.rows {
                let params: Vec<rusqlite::types::Value> =
                    row.iter().map(sql_value_to_sqlite_param).collect();
                stmt.execute(rusqlite::params_from_iter(params.iter()))
                    .map_err(|e| self.map_sqlite_err(e))?;
            }
        }

        let count = rs.rows.len() as u64;
        self.rowcount = count as i32;
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count,
                is_select: false,
            });
        }
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    fn eval_update_var_assignments(
        &mut self,
        upd: &UpdateStmt,
    ) -> Result<(usize, Vec<(String, SqlType, SqlValue)>), SqlError> {
        let mut declared = Vec::with_capacity(upd.var_assignments.len());
        for (vname, _) in &upd.var_assignments {
            let key = vname.to_ascii_lowercase();
            let Some((ty, cur)) = self.vars.get(&key).cloned() else {
                return Err(SqlError::undeclared_variable(&format!("@{vname}")));
            };
            declared.push((key, ty, cur));
        }

        let col_map: HashMap<String, Expr> = upd
            .assignments
            .iter()
            .map(|(col, rhs)| (col.to_ascii_lowercase(), rhs.clone()))
            .collect();

        let projection: Vec<SelectItem> = upd
            .var_assignments
            .iter()
            .map(|(_, expr)| SelectItem::Expr {
                expr: pockettsql_binder::subst::subst_expr(expr, &col_map),
                alias: None,
            })
            .collect();

        let from = if upd.from.is_empty() {
            vec![TableRef {
                factor: TableFactor::Table {
                    name: upd.target.clone(),
                    alias: upd.alias.clone(),
                    hints: Vec::new(),
                    system_time: None,
                    tablesample: None,
                },
                joins: Vec::new(),
            }]
        } else {
            upd.from.clone()
        };

        let sel = SelectStmt {
            xml_namespaces: Vec::new(),
            ctes: upd.ctes.clone(),
            body: SetExpr::Query(QuerySpec {
                distinct: false,
                top: upd.top.clone(),
                projection,
                into: None,
                from,
                where_clause: upd.where_clause.clone(),
                group_by: Vec::new(),
                group_by_sets: None,
                having: None,
                window_defs: Vec::new(),
            }),
            order_by: Vec::new(),
            offset: None,
            fetch: None,
            max_recursion: None,
            for_json: None,
            for_xml: None,
            query_hints: Default::default(),
        };

        let bound = bind_select(&sel, &self.conn, self)?;
        let rs = self.run_bound_query(&bound)?;
        let matched = rs.rows.len();
        if let Some(last_row) = rs.rows.last() {
            for (i, (_, _, slot)) in declared.iter_mut().enumerate() {
                if let Some(v) = last_row.get(i) {
                    *slot = v.clone();
                }
            }
        }
        Ok((matched, declared))
    }

    fn exec_scalar_udf_as_proc(
        &mut self,
        definition: &str,
        fn_object_id: i64,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if self.nestlevel >= 32 {
            return Err(SqlError::new(
                217,
                16,
                1,
                "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32).",
            ));
        }
        let batch = parse_batch(definition)?;
        let Some(Stmt::CreateFunction(cf)) = batch.statements.first() else {
            return Err(SqlError::internal("Corrupt function definition in __sys_modules."));
        };
        let FunctionKind::Scalar { return_type, body } = &cf.kind else {
            return Err(SqlError::internal("Module is not a scalar function."));
        };

        let mut raw_args: Vec<Option<rusqlite::types::Value>> = vec![None; cf.params.len()];
        let mut seen_named = false;
        for (pos_idx, call_p) in params.iter().enumerate() {
            if let Some(ref raw_name) = call_p.name {
                seen_named = true;
                let clean = raw_name.trim_start_matches('@');
                let target_idx = cf
                    .params
                    .iter()
                    .position(|dp| dp.name.trim_start_matches('@').eq_ignore_ascii_case(clean))
                    .ok_or_else(|| {
                        SqlError::new(
                            8145,
                            16,
                            1,
                            format!("@{clean} is not a parameter for function {}.", cf.name.display()),
                        )
                    })?;
                let (eff_ty, _) = resolve_sql_type_alias(&self.conn, &cf.params[target_idx].sql_type)?;
                let v = coerce_value(call_p.value.clone(), &eff_ty)?;
                raw_args[target_idx] = Some(sql_value_to_sqlite_param(&v));
            } else {
                if seen_named {
                    return Err(SqlError::new(
                        119,
                        15,
                        1,
                        "Must pass parameter number and subsequent parameters as '@name = value'. After the form '@name = value' has been used, all subsequent parameters must be passed in the form '@name = value'.",
                    ));
                }
                if pos_idx >= cf.params.len() {
                    return Err(SqlError::new(
                        8144,
                        16,
                        2,
                        format!("Procedure or function {} has too many arguments specified.", cf.name.display()),
                    ));
                }
                let (eff_ty, _) = resolve_sql_type_alias(&self.conn, &cf.params[pos_idx].sql_type)?;
                let v = coerce_value(call_p.value.clone(), &eff_ty)?;
                raw_args[pos_idx] = Some(sql_value_to_sqlite_param(&v));
            }
        }

        let mut final_raw_args = Vec::with_capacity(cf.params.len());
        for (i, dp) in cf.params.iter().enumerate() {
            if let Some(val) = raw_args[i].take() {
                final_raw_args.push(val);
            } else if let Some(def_expr) = &dp.default {
                let (eff_ty, _) = resolve_sql_type_alias(&self.conn, &dp.sql_type)?;
                let dv = self.eval_expr_typed(def_expr, Some(&eff_ty))?;
                final_raw_args.push(sql_value_to_sqlite_param(&dv));
            } else {
                let pname = dp.name.trim_start_matches('@');
                return Err(SqlError::new(
                    201,
                    16,
                    4,
                    format!(
                        "Procedure or function '{}' expects parameter '@{pname}', which was not supplied.",
                        cf.name.table_name()
                    ),
                ));
            }
        }

        let prev_proc_id = {
            let mut rt = self.runtime.write();
            let prev = rt.proc_id;
            rt.proc_id = fn_object_id;
            prev
        };
        let run_res = bind_and_run_udf(
            &self.conn,
            self.session_id,
            &self.runtime,
            &cf.params,
            &final_raw_args,
            return_type.clone(),
            self.nestlevel + 1,
            HashMap::new(),
            body,
        );
        self.runtime.write().proc_id = prev_proc_id;
        let (sig, _) = run_res?;
        let (eff_ret_ty, _) = resolve_sql_type_alias(&self.conn, return_type)?;
        let ret_val = match sig {
            FlowSignal::Return(Some(v)) => coerce_value(v, &eff_ret_ty)?,
            _ => SqlValue::Null,
        };
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: eff_ret_ty,
            value: ret_val,
        });
        outputs.push(ExecOutput::RowCount {
            count: 0,
            is_select: false,
        });
        Ok(())
    }

    fn run_user_procedure(
        &mut self,
        definition: &str,
        params: &[RpcParam],
        proc_object_id: i64,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if self.nestlevel >= 32 {
            return Err(SqlError::new(
                217,
                16,
                1,
                "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32).",
            ));
        }
        let batch = parse_batch(definition)?;
        let Some(Stmt::CreateProcedure(cp)) = batch.statements.first() else {
            return Err(SqlError::internal("Corrupt stored procedure definition in __sys_modules."));
        };

        let mut proc_vars: HashMap<String, (SqlType, SqlValue)> = HashMap::new();
        let mut proc_cursor_vars: HashMap<String, Option<CursorState>> = HashMap::new();
        let mut tvp_payloads: Vec<(String, ObjectName, Option<&RpcParam>)> = Vec::new();
        for (idx, p) in cp.params.iter().enumerate() {
            if p.is_cursor {
                proc_cursor_vars.insert(p.name.to_ascii_lowercase(), None);
                continue;
            }
            let provided = params
                .iter()
                .find(|rp| {
                    rp.name
                        .as_deref()
                        .map(|n| n.trim_start_matches('@').eq_ignore_ascii_case(&p.name))
                        .unwrap_or(false)
                })
                .or_else(|| params.get(idx).filter(|rp| rp.name.is_none()));

            if let Some(tt_obj) = &p.table_type {
                if let Some(alias_ty) = self.resolve_alias_obj(tt_obj)? {
                    let val = match provided {
                        Some(rp) => coerce_value(rp.value.clone(), &alias_ty)?,
                        None => match &p.default {
                            Some(def_expr) => self.eval_expr_typed(def_expr, Some(&alias_ty))?,
                            None => {
                                return Err(SqlError::new(
                                    201,
                                    16,
                                    4,
                                    format!(
                                        "Procedure or function '{}' expects parameter '@{}', which was not supplied.",
                                        cp.name.display(),
                                        p.name
                                    ),
                                ));
                            }
                        },
                    };
                    proc_vars.insert(p.name.to_ascii_lowercase(), (alias_ty, val));
                    continue;
                }
                tvp_payloads.push((p.name.clone(), tt_obj.clone(), provided));
                continue;
            }

            let val = match provided {
                Some(rp) => coerce_value(rp.value.clone(), &p.sql_type)?,
                None => {
                    if let Some(def_expr) = &p.default {
                        self.eval_expr_typed(def_expr, Some(&p.sql_type))?
                    } else {
                        return Err(SqlError::new(
                            201,
                            16,
                            4,
                            format!(
                                "Procedure or function '{}' expects parameter '@{}', which was not supplied.",
                                cp.name.display(),
                                p.name
                            ),
                        ));
                    }
                }
            };
            proc_vars.insert(p.name.to_ascii_lowercase(), (p.sql_type.clone(), val));
        }

        let at_keys: Vec<String> = self
            .temp_tables
            .keys()
            .filter(|k| k.starts_with('@'))
            .cloned()
            .collect();
        let mut saved_at_tables: HashMap<String, TableMeta> = HashMap::new();
        for k in at_keys {
            if let Some(tm) = self.temp_tables.remove(&k) {
                saved_at_tables.insert(k, tm);
            }
        }

        for (pname, tt_obj, provided_opt) in tvp_payloads {
            let meta = self.create_var_from_table_type(&pname, &tt_obj)?;
            if let Some(rp) = provided_opt
                && let Some(rows) = &rp.tvp_rows
                && !rows.is_empty()
            {
                let col_names: Vec<String> = if rp.tvp_cols.len() == meta.columns.len()
                    && rp.tvp_cols.iter().all(|(n, _)| !n.is_empty())
                {
                    rp.tvp_cols.iter().map(|(n, _)| n.clone()).collect()
                } else {
                    meta.columns.iter().map(|c| c.name.clone()).collect()
                };
                self.insert_rows_into_physical(&meta.physical_name, &col_names, rows)?;
            }
        }

        let pre_proc_local_temps: HashSet<String> = self
            .temp_tables
            .keys()
            .filter(|k| k.starts_with('#') && !k.starts_with("##"))
            .cloned()
            .collect();

        let saved_local_cursors = std::mem::take(&mut self.cursors);
        let saved_cursor_vars = std::mem::replace(&mut self.cursor_vars, proc_cursor_vars);
        self.sync_cursor_status();

        std::mem::swap(&mut self.vars, &mut proc_vars);
        self.hoist_declares(&cp.body);
        self.nestlevel += 1;
        self.proc_stack.push(cp.name.table_name().to_string());
        self.proc_id_stack.push(proc_object_id);
        self.runtime.write().proc_id = proc_object_id;
        let proc_schema = cp.name.schema_name().unwrap_or("dbo").to_string();
        let prev_chain = self.ownership_chain_schema.replace(proc_schema);
        let entry_trancount = self.trancount;
        let saved_set = (
            self.nocount,
            self.xact_abort,
            self.ansi_nulls,
            self.ansi_warnings,
            self.ansi_padding,
            self.arithabort,
            self.arithignore,
            self.concat_null_yields_null,
            self.quoted_identifier,
            self.implicit_transactions,
            self.cursor_close_on_commit,
            self.ansi_null_dflt_on,
            self.numeric_roundabort,
            self.datefirst,
            self.dateformat.clone(),
            self.language.clone(),
            self.lock_timeout_ms,
            self.rowcount_limit,
            self.textsize,
        );
        let exec_res = self.exec_stmt_list(&cp.body, outputs);
        (
            self.nocount,
            self.xact_abort,
            self.ansi_nulls,
            self.ansi_warnings,
            self.ansi_padding,
            self.arithabort,
            self.arithignore,
            self.concat_null_yields_null,
            self.quoted_identifier,
            self.implicit_transactions,
            self.cursor_close_on_commit,
            self.ansi_null_dflt_on,
            self.numeric_roundabort,
            self.datefirst,
            self.dateformat,
            self.language,
            self.lock_timeout_ms,
            self.rowcount_limit,
            self.textsize,
        ) = saved_set;
        self.sync_runtime_set_options();
        self.ownership_chain_schema = prev_chain;
        if exec_res.is_err() && self.error_origin_proc.is_none() {
            self.error_origin_proc = self.proc_stack.last().cloned();
        }
        self.proc_id_stack.pop();
        self.runtime.write().proc_id = *self.proc_id_stack.last().unwrap_or(&0);
        self.proc_stack.pop();
        self.nestlevel -= 1;
        self.cursors = saved_local_cursors;
        let proc_out_cursor_vars = std::mem::replace(&mut self.cursor_vars, saved_cursor_vars);
        self.sync_cursor_status();
        self.cleanup_table_vars();
        let proc_local_temps: Vec<String> = self
            .temp_tables
            .keys()
            .filter(|k| k.starts_with('#') && !k.starts_with("##") && !pre_proc_local_temps.contains(*k))
            .cloned()
            .collect();
        for k in proc_local_temps {
            let _ = self.drop_temp_table(&k, true);
        }
        for (k, tm) in saved_at_tables {
            self.temp_tables.insert(k, tm);
        }
        std::mem::swap(&mut self.vars, &mut proc_vars);

        let sig = exec_res?;
        if let FlowSignal::Goto(label) = sig {
            return Err(SqlError::new(
                133,
                15,
                1,
                format!(
                    "A GOTO statement references the label '{label}' but the label has not been declared."
                ),
            ));
        }
        for p in &cp.params {
            if p.is_cursor && p.is_output {
                if let Some(Some(cs)) = proc_out_cursor_vars.get(&p.name.to_ascii_lowercase()) {
                    self.cursor_output_handoff
                        .insert(format!("@{}", p.name.to_ascii_lowercase()), cs.clone());
                }
                continue;
            }
            if p.is_output {
                let (ty, val) = proc_vars
                    .get(&p.name.to_ascii_lowercase())
                    .cloned()
                    .unwrap_or_else(|| (p.sql_type.clone(), SqlValue::Null));
                outputs.push(ExecOutput::ReturnValue {
                    name: format!("@{}", p.name),
                    sql_type: ty,
                    value: val,
                });
            }
        }
        let rc = match sig {
            FlowSignal::Return(Some(v)) => v.as_i64()?.unwrap_or(0) as i32,
            _ => 0,
        };
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(rc),
        });
        if self.trancount != entry_trancount {
            return Err(SqlError::new(
                266,
                16,
                2,
                format!(
                    "Transaction count after EXECUTE indicates a mismatching number of BEGIN and COMMIT statements. Previous count = {entry_trancount}, current count = {}.",
                    self.trancount
                ),
            ));
        }
        Ok(())
    }

    fn has_active_triggers(&self, obj: &ObjectName, ev: TriggerEvent) -> Result<Option<TableMeta>, SqlError> {
        if self.trigger_depth >= 32 || self.nestlevel >= 32 {
            return Ok(None);
        }
        let tbl = obj.table_name();
        if obj.db_name().is_some() || tbl.starts_with('#') || tbl.starts_with('@') {
            return Ok(None);
        }
        let Ok(meta) = self.resolve_user_table(obj) else {
            return Ok(None);
        };
        if meta.object_id <= 0 {
            return Ok(None);
        }
        let trigs = self.triggers_for_table_cached(meta.object_id)?;
        let matches = trigs.iter().any(|t| !t.is_instead_of && match ev {
            TriggerEvent::Insert => t.on_insert,
            TriggerEvent::Update => t.on_update,
            TriggerEvent::Delete => t.on_delete,
        });
        if matches {
            Ok(Some(meta))
        } else {
            Ok(None)
        }
    }

    fn resolve_instead_of_target(
        &self,
        obj: &ObjectName,
        ev: TriggerEvent,
    ) -> Result<Option<(TableMeta, Vec<pockettsql_catalog::TriggerMeta>)>, SqlError> {
        if self.trigger_depth >= 32 || self.nestlevel >= 32 {
            return Ok(None);
        }
        let syn_storage;
        let eff = match self.resolve_synonym_obj(obj)? {
            Some(s) => {
                syn_storage = s;
                &syn_storage
            }
            None => obj,
        };
        let tbl = eff.table_name();
        if eff.db_name().is_some() || tbl.starts_with('#') || tbl.starts_with('@') {
            return Ok(None);
        }
        let meta_opt = if let Ok(tm) = self.resolve_user_table(eff) {
            if tm.object_id > 0 { Some(tm) } else { None }
        } else {
            let schema = eff.schema_name().unwrap_or("dbo");
            let vm_opt = self.find_module_cached(schema, tbl, Some("V"))?.or_else(|| {
                if eff.schema_name().is_none() {
                    self.find_module_cached("dbo", tbl, Some("V")).ok().flatten()
                } else {
                    None
                }
            });
            if let Some(vm) = vm_opt {
                let batch = parse_batch(&vm.definition)?;
                if let Some(Stmt::CreateView(cv)) = batch.statements.first() {
                    let bound = bind_select(&cv.query, &self.conn, self)?;
                    let cols: Vec<ColumnCatalogMeta> = bound
                        .columns
                        .into_iter()
                        .enumerate()
                        .map(|(i, c)| {
                            let cname = cv.columns.get(i).cloned().unwrap_or(c.name);
                            ColumnCatalogMeta {
                                column_id: (i + 1) as i32,
                                name: cname,
                                sql_type: c.sql_type,
                                nullable: c.nullable,
                                is_identity: c.is_identity,
                                identity_seed: 1,
                                identity_increment: 1,
                                is_primary_key: false,
                                is_computed: false,
                                default_expr: None,
                                collation_name: None,
                                masking_function: None,
                            }
                        })
                        .collect();
                    Some(TableMeta {
                        object_id: vm.object_id,
                        schema_id: vm.schema_id,
                        schema_name: vm.schema_name,
                        table_name: vm.name,
                        physical_name: String::new(),
                        filegroup: "PRIMARY".into(),
                        columns: cols,
                    })
                } else {
                    None
                }
            } else {
                None
            }
        };
        let Some(meta) = meta_opt else {
            return Ok(None);
        };
        let trigs: Vec<_> = find_triggers_for_table(&self.conn, meta.object_id)?
            .into_iter()
            .filter(|t| {
                t.is_instead_of
                    && !t.is_disabled
                    && !self.active_instead_of.contains(&t.object_id)
                    && match ev {
                        TriggerEvent::Insert => t.on_insert,
                        TriggerEvent::Update => t.on_update,
                        TriggerEvent::Delete => t.on_delete,
                    }
            })
            .collect();
        if trigs.is_empty() {
            Ok(None)
        } else {
            Ok(Some((meta, trigs)))
        }
    }

    fn exec_insert_with_triggers(
        &mut self,
        ins: &InsertStmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if let Some((io_meta, io_trigs)) = self.resolve_instead_of_target(&ins.table, TriggerEvent::Insert)? {
            let canon_key = format!(
                "{}.{}.{}",
                self.current_db_lower,
                io_meta.schema_name.to_ascii_lowercase(),
                io_meta.table_name.to_ascii_lowercase()
            );
            let allow_id = self.identity_insert_table.as_deref() == Some(canon_key.as_str());
            let target_cols: Vec<String> = if ins.columns.is_empty() {
                io_meta
                    .columns
                    .iter()
                    .filter(|c| {
                        !c.is_computed
                            && !matches!(c.sql_type, SqlType::RowVersion)
                            && (!c.is_identity || allow_id)
                    })
                    .map(|c| c.name.clone())
                    .collect()
            } else {
                ins.columns.clone()
            };
            let mut full_rows: Vec<Vec<SqlValue>> = Vec::new();
            match &ins.source {
                pockettsql_parser::InsertSource::Values(rows) => {
                    for row_exprs in rows {
                        let mut full = vec![SqlValue::Null; io_meta.columns.len()];
                        for (col_name, expr) in target_cols.iter().zip(row_exprs.iter()) {
                            if let Some(pos) = io_meta.columns.iter().position(|c| c.name.eq_ignore_ascii_case(col_name)) {
                                full[pos] = self.eval_expr_typed(expr, Some(&io_meta.columns[pos].sql_type))?;
                            }
                        }
                        full_rows.push(full);
                    }
                }
                pockettsql_parser::InsertSource::Select(sel) => {
                    let (rw, temps) = self.materialize_mstvfs_in_select(sel)?;
                    let eff = rw.as_ref().unwrap_or(sel);
                    let rs_res = bind_select(eff, &self.conn, self).and_then(|b| self.run_bound_query(&b));
                    self.drop_mstvf_temps(&temps);
                    let rs = rs_res?;
                    for src_row in rs.rows {
                        let mut full = vec![SqlValue::Null; io_meta.columns.len()];
                        for (col_name, val) in target_cols.iter().zip(src_row.into_iter()) {
                            if let Some(pos) = io_meta.columns.iter().position(|c| c.name.eq_ignore_ascii_case(col_name)) {
                                full[pos] = coerce_value(val, &io_meta.columns[pos].sql_type)?;
                            }
                        }
                        full_rows.push(full);
                    }
                }
                pockettsql_parser::InsertSource::Exec(ex) => {
                    let mut p_out = Vec::new();
                    self.run_exec_stmt(ex, &mut p_out)?;
                    for o in p_out {
                        if let ExecOutput::ResultSet(rs) = o {
                            for src_row in rs.rows {
                                let mut full = vec![SqlValue::Null; io_meta.columns.len()];
                                for (col_name, val) in target_cols.iter().zip(src_row.into_iter()) {
                                    if let Some(pos) = io_meta.columns.iter().position(|c| c.name.eq_ignore_ascii_case(col_name)) {
                                        full[pos] = val;
                                    }
                                }
                                full_rows.push(full);
                            }
                        }
                    }
                }
                pockettsql_parser::InsertSource::DefaultValues => {
                    full_rows.push(vec![SqlValue::Null; io_meta.columns.len()]);
                }
            }
            if let Some(top) = &ins.top {
                let n = self
                    .eval_expr_typed(&top.expr, Some(&SqlType::BigInt))?
                    .as_i64()?
                    .unwrap_or(0);
                let keep = if top.percent {
                    ((full_rows.len() as f64) * (n as f64) / 100.0).ceil().max(0.0) as usize
                } else {
                    n.max(0) as usize
                };
                full_rows.truncate(keep);
            }
            let count = full_rows.len() as u64;
            self.rowcount = count as i32;
            if !self.nocount {
                outputs.push(ExecOutput::RowCount { count, is_select: false });
            }
            return self.run_trigger_list(&io_meta, io_trigs, &full_rows, &[], true, outputs);
        }

        let mut owned_sel_ins: Option<InsertStmt> = None;
        let mut mstvf_temps_ins = Vec::new();
        if let pockettsql_parser::InsertSource::Select(sel) = &ins.source {
            let (rw, temps) = self.materialize_mstvfs_in_select(sel)?;
            mstvf_temps_ins = temps;
            if let Some(rsel) = rw {
                let mut cp = ins.clone();
                cp.source = pockettsql_parser::InsertSource::Select(Box::new(rsel));
                owned_sel_ins = Some(cp);
            }
        }
        let ins = owned_sel_ins.as_ref().unwrap_or(ins);
        let ins_res = self.exec_insert_with_triggers_inner(ins, outputs);
        self.drop_mstvf_temps(&mstvf_temps_ins);
        ins_res
    }

    fn exec_insert_with_triggers_inner(
        &mut self,
        ins: &InsertStmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let meta_opt = self.has_active_triggers(&ins.table, TriggerEvent::Insert)?;

        if let pockettsql_parser::InsertSource::Exec(exec_stmt) = &ins.source {
            let mut proc_outputs = Vec::new();
            self.run_exec_stmt(exec_stmt, &mut proc_outputs)?;
            let tmeta = self.resolve_user_table(&ins.table)?;
            let target_cols: Vec<String> = if ins.columns.is_empty() {
                tmeta
                    .columns
                    .iter()
                    .filter(|c| !c.is_identity && !c.is_computed)
                    .map(|c| c.name.clone())
                    .collect()
            } else {
                ins.columns.clone()
            };
            let mut inserted_rows = Vec::new();
            for o in proc_outputs {
                if let ExecOutput::ResultSet(rs) = o {
                    for row in rs.rows {
                        inserted_rows.push(row);
                    }
                }
            }
            if let Some(top) = &ins.top {
                let n = self
                    .eval_expr_typed(&top.expr, Some(&SqlType::BigInt))?
                    .as_i64()?
                    .unwrap_or(0);
                let keep = if top.percent {
                    ((inserted_rows.len() as f64) * (n as f64) / 100.0).ceil().max(0.0) as usize
                } else {
                    n.max(0) as usize
                };
                inserted_rows.truncate(keep);
            }
            let pre_max_rowid: i64 = if ins.output.is_some() || meta_opt.is_some() {
                self.conn
                    .query_row(
                        &format!("SELECT COALESCE(MAX(rowid), 0) FROM {}", sqlite_ident(&tmeta.physical_name)),
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0)
            } else {
                0
            };
            let pk_count = tmeta.columns.iter().filter(|c| c.is_primary_key).count();
            let mut exec_target_cols = target_cols;
            if let Some(id_col) = tmeta.columns.iter().find(|c| c.is_identity)
                && (!id_col.is_primary_key
                    || pk_count > 1
                    || id_col.identity_seed != 1
                    || id_col.identity_increment != 1)
                && !exec_target_cols
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(&id_col.name))
                && !inserted_rows.is_empty()
            {
                let agg_fn = if id_col.identity_increment < 0 { "MIN" } else { "MAX" };
                let cur_hwm: Option<i64> = self
                    .conn
                    .query_row(
                        &format!(
                            "SELECT {agg_fn}({}) FROM {}",
                            sqlite_ident(&id_col.name),
                            sqlite_ident(&tmeta.physical_name)
                        ),
                        [],
                        |r| r.get(0),
                    )
                    .ok()
                    .flatten();
                let seq_max: Option<i64> = if id_col.identity_increment > 0 {
                    self.conn
                        .query_row(
                            "SELECT seq FROM sqlite_sequence WHERE name = ?1",
                            params![tmeta.physical_name],
                            |r| r.get(0),
                        )
                        .ok()
                } else {
                    None
                };
                let hwm = match (cur_hwm, seq_max) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                let mut next_val = match hwm {
                    Some(v) => v + id_col.identity_increment,
                    None => id_col.identity_seed,
                };
                exec_target_cols.push(id_col.name.clone());
                let mut last_id = None;
                for row in &mut inserted_rows {
                    let id_v = next_val;
                    next_val += id_col.identity_increment;
                    last_id = Some(id_v);
                    while row.len() < exec_target_cols.len() - 1 {
                        row.push(SqlValue::Null);
                    }
                    row.truncate(exec_target_cols.len() - 1);
                    row.push(match id_col.sql_type {
                        pockettsql_types::SqlType::BigInt => SqlValue::BigInt(id_v),
                        _ => SqlValue::Int(id_v as i32),
                    });
                }
                if last_id.is_some() {
                    self.last_identity = last_id;
                }
            }
            self.insert_rows_into_physical(&tmeta.physical_name, &exec_target_cols, &inserted_rows)?;
            let count = inserted_rows.len() as u64;
            self.rowcount = count as i32;
            let full_rows = if (ins.output.is_some() || meta_opt.is_some()) && count > 0 {
                let all_col_sql: Vec<String> = tmeta.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
                let qsql = format!(
                    "SELECT {} FROM {} WHERE rowid > ?1 ORDER BY rowid ASC",
                    all_col_sql.join(", "),
                    sqlite_ident(&tmeta.physical_name)
                );
                let mut stmt = self.conn.prepare(&qsql).map_err(|e| self.map_sqlite_err(e))?;
                let mut rows_iter = stmt.query(params![pre_max_rowid]).map_err(|e| self.map_sqlite_err(e))?;
                let mut out_full = Vec::with_capacity(inserted_rows.len());
                while let Some(r) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                    let mut vals = Vec::with_capacity(tmeta.columns.len());
                    for (ci, cm) in tmeta.columns.iter().enumerate() {
                        let raw = r.get_ref(ci).map_err(|e| self.map_sqlite_err(e))?;
                        vals.push(sqlite_value_to_sql_value(raw, &cm.sql_type)?);
                    }
                    out_full.push(vals);
                }
                out_full
            } else {
                inserted_rows
            };
            if let Some(out) = &ins.output {
                self.emit_output_rows_for_insert(out, &tmeta.columns, &full_rows, outputs)?;
            }
            if !self.nocount {
                outputs.push(ExecOutput::RowCount {
                    count,
                    is_select: false,
                });
            }
            if let Some(meta) = meta_opt {
                let all_cols: Vec<String> = meta.columns.iter().map(|c| c.name.clone()).collect();
                self.fire_triggers_for_event_with_cols(&meta, TriggerEvent::Insert, &full_rows, &[], &all_cols, outputs)?;
            }
            return Ok(());
        }

        // Enforce per-table SET IDENTITY_INSERT ON/OFF when an INSERT explicitly lists an IDENTITY column.
        if !is_temp_or_var_obj(&ins.table)
            && !ins.columns.is_empty()
            && let Ok(tmeta) = self.resolve_user_table(&ins.table)
            && let Some(id_col) = tmeta.columns.iter().find(|c| c.is_identity)
            && ins.columns.iter().any(|c| c.eq_ignore_ascii_case(&id_col.name))
        {
            let canon_key = format!(
                "{}.{}.{}",
                self.current_db_lower,
                tmeta.schema_name.to_ascii_lowercase(),
                tmeta.table_name.to_ascii_lowercase()
            );
            if self.identity_insert_table.as_deref() != Some(canon_key.as_str()) {
                return Err(SqlError::new(
                    544,
                    16,
                    1,
                    format!(
                        "Cannot insert explicit value for identity column in table '{}' when IDENTITY_INSERT is set to OFF.",
                        tmeta.table_name
                    ),
                ));
            }
        }

        // Handle explicit IDENTITY generation when:
        // - the IDENTITY column is not a single-column INTEGER PRIMARY KEY (SQLite won't auto-generate it), OR
        // - custom IDENTITY(seed, increment) != (1, 1)
        let mut owned_ins: Option<InsertStmt> = None;
        let mut custom_last_id: Option<i64> = None;
        let mut select_ident: Option<(String, i64, i64)> = None;
        let mut explicit_id_col: Option<(String, String, usize, i64)> = None;
        if let Ok(tmeta) = self.resolve_user_table(&ins.table) {
            let pk_count = tmeta.columns.iter().filter(|c| c.is_primary_key).count();
            if let Some((id_pos, id_col)) = tmeta
                .columns
                .iter()
                .enumerate()
                .find(|(_, c)| c.is_identity)
            {
                if ins.columns.iter().any(|c| c.eq_ignore_ascii_case(&id_col.name)) {
                    explicit_id_col = Some((
                        tmeta.physical_name.clone(),
                        id_col.name.clone(),
                        id_pos,
                        id_col.identity_increment,
                    ));
                } else if !id_col.is_primary_key
                    || pk_count > 1
                    || id_col.identity_seed != 1
                    || id_col.identity_increment != 1
                {
                    if !self.tx_staged_ops.is_empty() {
                        self.materialize_tx_to_sqlite()?;
                    }
                    let agg_fn = if id_col.identity_increment < 0 { "MIN" } else { "MAX" };
                    let cur_hwm: Option<i64> = self
                        .conn
                        .query_row(
                            &format!(
                                "SELECT {agg_fn}({}) FROM {}",
                                sqlite_ident(&id_col.name),
                                sqlite_ident(&tmeta.physical_name)
                            ),
                            [],
                            |r| r.get(0),
                        )
                        .ok()
                        .flatten();
                    let seq_max: Option<i64> = if id_col.identity_increment > 0 {
                        self.conn
                            .query_row(
                                "SELECT seq FROM sqlite_sequence WHERE name = ?1",
                                params![tmeta.physical_name],
                                |r| r.get(0),
                            )
                            .ok()
                    } else {
                        None
                    };
                    let hwm = match (cur_hwm, seq_max) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    };
                    let mut next_val = match hwm {
                        Some(v) => v + id_col.identity_increment,
                        None => id_col.identity_seed,
                    };
                    match &ins.source {
                        pockettsql_parser::InsertSource::Values(_) => {
                            let mut new_ins = ins.clone();
                            if new_ins.columns.is_empty() {
                                new_ins.columns = tmeta
                                    .columns
                                    .iter()
                                    .filter(|c| !c.is_identity && !c.is_computed)
                                    .map(|c| c.name.clone())
                                    .collect();
                            }
                            new_ins.columns.push(id_col.name.clone());
                            if let pockettsql_parser::InsertSource::Values(ref mut new_rows) = new_ins.source {
                                for r in new_rows.iter_mut() {
                                    r.push(Expr::Int(next_val.to_string()));
                                    custom_last_id = Some(next_val);
                                    next_val += id_col.identity_increment;
                                }
                            }
                            owned_ins = Some(new_ins);
                        }
                        pockettsql_parser::InsertSource::DefaultValues => {
                            let mut new_ins = ins.clone();
                            new_ins.columns = vec![id_col.name.clone()];
                            new_ins.source = pockettsql_parser::InsertSource::Values(vec![vec![Expr::Int(
                                next_val.to_string(),
                            )]]);
                            custom_last_id = Some(next_val);
                            owned_ins = Some(new_ins);
                        }
                        pockettsql_parser::InsertSource::Select(_) => {
                            select_ident = Some((
                                id_col.name.clone(),
                                next_val,
                                id_col.identity_increment,
                            ));
                        }
                        pockettsql_parser::InsertSource::Exec(_) => {}
                    }
                }
            }
        }

        let eff_ins = owned_ins.as_ref().unwrap_or(ins);
        let sel_ident_ref = select_ident
            .as_ref()
            .map(|(n, s, i)| (n.as_str(), *s, *i));
        let bound = bind_insert_with_identity(eff_ins, &self.conn, self, sel_ident_ref)?;
        let update_explicit_identity = |sess: &mut Self, inserted: Option<&Vec<Vec<SqlValue>>>, meta: Option<&TableMeta>| {
            if let Some(lid) = custom_last_id {
                sess.last_identity = Some(lid);
            } else if let Some((phys_name, id_name, id_pos, inc)) = &explicit_id_col {
                if sess.rowcount > 0 {
                    let explicit_val = inserted
                        .and_then(|rows| rows.last())
                        .and_then(|r| r.get(*id_pos))
                        .and_then(|v| v.as_i64().ok().flatten())
                        .or_else(|| {
                            let last_rid = sess.conn.last_insert_rowid();
                            sess.conn
                                .query_row(
                                    &format!(
                                        "SELECT {} FROM {} WHERE rowid = ?1",
                                        sqlite_ident(id_name),
                                        sqlite_ident(phys_name)
                                    ),
                                    params![last_rid],
                                    |r| r.get::<_, i64>(0),
                                )
                                .ok()
                        });
                    if let Some(v) = explicit_val {
                        sess.last_identity = Some(v);
                        if *inc > 0 {
                            let _ = sess.conn.execute(
                                "UPDATE sqlite_sequence SET seq = ?1 WHERE name = ?2 AND seq < ?1",
                                params![v, phys_name],
                            );
                        }
                    }
                }
            } else if let Some((id_name, start_v, inc)) = &select_ident {
                if let Some(rows) = inserted
                    && let Some(m) = meta
                    && let Some(idx) = m.columns.iter().position(|c| c.name.eq_ignore_ascii_case(id_name))
                    && let Some(last_v) = rows.last().and_then(|r| r.get(idx)).and_then(|v| v.as_i64().ok().flatten())
                {
                    sess.last_identity = Some(last_v);
                } else if sess.rowcount > 0 {
                    sess.last_identity = Some(*start_v + (sess.rowcount as i64 - 1) * *inc);
                }
            }
        };
        let Some(meta) = meta_opt else {
            self.run_bound_write(&bound, outputs)?;
            update_explicit_identity(self, None, None);
            return Ok(());
        };
        if !bound.output_columns.is_empty() || bound.sql.contains(" RETURNING ") {
            self.run_bound_write(&bound, outputs)?;
            update_explicit_identity(self, None, Some(&meta));
            return Ok(());
        }

        let col_list: Vec<String> = meta.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
        let sql_with_ret = format!("{} RETURNING {}", bound.sql, col_list.join(", "));
        let sqlite_params: Vec<rusqlite::types::Value> = bound
            .params
            .iter()
            .map(sql_value_to_sqlite_param)
            .collect();
        let inserted_rows = {
            let mut stmt = self
                .conn
                .prepare(&sql_with_ret)
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut rows_iter = stmt
                .query(rusqlite::params_from_iter(sqlite_params.iter()))
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut rows = Vec::new();
            while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let mut vals = Vec::with_capacity(meta.columns.len());
                for (i, c) in meta.columns.iter().enumerate() {
                    let raw = row.get_ref(i).map_err(|e| self.map_sqlite_err(e))?;
                    vals.push(sqlite_value_to_sql_value(raw, &c.sql_type)?);
                }
                rows.push(vals);
            }
            rows
        };
        let count = inserted_rows.len() as u64;
        self.rowcount = count as i32;
        if bound.track_identity {
            self.last_identity = Some(self.conn.last_insert_rowid());
        }
        update_explicit_identity(self, Some(&inserted_rows), Some(&meta));
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count,
                is_select: false,
            });
        }
        self.fire_triggers_for_event(&meta, TriggerEvent::Insert, &inserted_rows, &[], outputs)
    }

    fn exec_update_with_triggers(
        &mut self,
        upd: &UpdateStmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if !upd.xml_modifies.is_empty() {
            let tm = self.resolve_user_table(&upd.target)?;
            let probe_del = DeleteStmt {
                ctes: Vec::new(),
                top: upd.top.clone(),
                target: upd.target.clone(),
                alias: upd.alias.clone(),
                output: None,
                from: upd.from.clone(),
                where_clause: upd.where_clause.clone(),
            };
            let bound = bind_delete(&probe_del, &self.conn, self)?;
            let sel_sql = bound
                .sql
                .replacen("DELETE FROM ", "SELECT rowid FROM ", 1);
            let sqlite_params: Vec<rusqlite::types::Value> = bound
                .params
                .iter()
                .map(sql_value_to_sqlite_param)
                .collect();
            let rowids: Vec<i64> = {
                let mut stmt = self
                    .conn
                    .prepare(&sel_sql)
                    .map_err(|e| self.map_sqlite_err(e))?;
                let mut rows = stmt
                    .query(rusqlite::params_from_iter(sqlite_params.iter()))
                    .map_err(|e| self.map_sqlite_err(e))?;
                let mut ids = Vec::new();
                while let Some(r) = rows.next().map_err(|e| self.map_sqlite_err(e))? {
                    ids.push(r.get(0).map_err(|e| self.map_sqlite_err(e))?);
                }
                ids
            };
            let vars_map = self.collect_xml_vars();
            let mut modified = 0u64;
            for rid in &rowids {
                for (col_name, dml) in &upd.xml_modifies {
                    let cmeta = tm
                        .columns
                        .iter()
                        .find(|c| c.name.eq_ignore_ascii_case(col_name))
                        .ok_or_else(|| SqlError::invalid_column(col_name))?;
                    let cur: Option<String> = self
                        .conn
                        .query_row(
                            &format!(
                                "SELECT {} FROM {} WHERE rowid = ?1",
                                sqlite_ident(&cmeta.name),
                                sqlite_ident(&tm.physical_name)
                            ),
                            params![rid],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| self.map_sqlite_err(e))?
                        .flatten();
                    if let Some(xml_doc) = cur {
                        let next_xml =
                            pockettsql_catalog::xml::xml_modify(&xml_doc, dml, &vars_map)
                                .map_err(|e| SqlError::internal(format!("XML modify error: {e}")))?;
                        self.conn
                            .execute(
                                &format!(
                                    "UPDATE {} SET {} = ?1 WHERE rowid = ?2",
                                    sqlite_ident(&tm.physical_name),
                                    sqlite_ident(&cmeta.name)
                                ),
                                params![next_xml, rid],
                            )
                            .map_err(|e| self.map_sqlite_err(e))?;
                    }
                }
                modified += 1;
            }
            if !upd.assignments.is_empty() {
                let mut upd_reg = upd.clone();
                upd_reg.xml_modifies.clear();
                let bound_reg = bind_update(&upd_reg, &self.conn, self)?;
                return self.run_bound_write(&bound_reg, outputs);
            }
            self.rowcount = modified as i32;
            if !self.nocount {
                outputs.push(ExecOutput::RowCount {
                    count: modified,
                    is_select: false,
                });
            }
            return Ok(());
        }
        if let Some((io_meta, io_trigs)) = self.resolve_instead_of_target(&upd.target, TriggerEvent::Update)? {
            let del_sel = build_target_select(&upd.target, upd.alias.as_deref(), &upd.from, &upd.where_clause, upd.top.as_ref(), &io_meta.columns, None);
            let ins_sel = build_target_select(&upd.target, upd.alias.as_deref(), &upd.from, &upd.where_clause, upd.top.as_ref(), &io_meta.columns, Some(&upd.assignments));
            let del_rs = self.run_bound_query(&bind_select(&del_sel, &self.conn, self)?)?;
            let ins_rs = self.run_bound_query(&bind_select(&ins_sel, &self.conn, self)?)?;
            let count = ins_rs.rows.len() as u64;
            self.rowcount = count as i32;
            if !self.nocount {
                outputs.push(ExecOutput::RowCount { count, is_select: false });
            }
            return self.run_trigger_list(&io_meta, io_trigs, &ins_rs.rows, &del_rs.rows, true, outputs);
        }
        let meta_opt = self.has_active_triggers(&upd.target, TriggerEvent::Update)?;
        if upd.output.is_none() && meta_opt.is_none() {
            let bound = bind_update(upd, &self.conn, self)?;
            return self.run_bound_write(&bound, outputs);
        }

        let has_triggers = meta_opt.is_some();
        let meta = match meta_opt {
            Some(m) => m,
            None => self.resolve_user_table(&upd.target)?,
        };
        let mut upd_no_out = upd.clone();
        upd_no_out.output = None;
        let bound_no_out = bind_update(&upd_no_out, &self.conn, self)?;
        let bound_with_out = if upd.output.is_some() {
            Some(bind_update(upd, &self.conn, self)?)
        } else {
            None
        };

        let col_list: Vec<String> = meta.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
        let mut pre_rows: HashMap<i64, Vec<SqlValue>> = HashMap::new();
        {
            let snap_sql = format!(
                "SELECT rowid, {} FROM {}",
                col_list.join(", "),
                sqlite_ident(&meta.physical_name)
            );
            let mut stmt = self.conn.prepare(&snap_sql).map_err(|e| self.map_sqlite_err(e))?;
            let mut rows_iter = stmt.query([]).map_err(|e| self.map_sqlite_err(e))?;
            while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let rowid: i64 = row.get(0).map_err(|e| self.map_sqlite_err(e))?;
                let mut vals = Vec::with_capacity(meta.columns.len());
                for (i, c) in meta.columns.iter().enumerate() {
                    let raw = row.get_ref(i + 1).map_err(|e| self.map_sqlite_err(e))?;
                    vals.push(sqlite_value_to_sql_value(raw, &c.sql_type)?);
                }
                pre_rows.insert(rowid, vals);
            }
        }

        let sql_with_ret = format!("{} RETURNING rowid, {}", bound_no_out.sql, col_list.join(", "));
        let sqlite_params: Vec<rusqlite::types::Value> = bound_no_out
            .params
            .iter()
            .map(sql_value_to_sqlite_param)
            .collect();
        let mut inserted_rows = Vec::new();
        let mut deleted_rows = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(&sql_with_ret)
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut rows_iter = stmt
                .query(rusqlite::params_from_iter(sqlite_params.iter()))
                .map_err(|e| self.map_sqlite_err(e))?;
            while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let rowid: i64 = row.get(0).map_err(|e| self.map_sqlite_err(e))?;
                let mut vals = Vec::with_capacity(meta.columns.len());
                for (i, c) in meta.columns.iter().enumerate() {
                    let raw = row.get_ref(i + 1).map_err(|e| self.map_sqlite_err(e))?;
                    vals.push(sqlite_value_to_sql_value(raw, &c.sql_type)?);
                }
                inserted_rows.push(vals);
                if let Some(old) = pre_rows.remove(&rowid) {
                    deleted_rows.push(old);
                }
            }
        }

        if let (Some(out), Some(bo)) = (&upd.output, &bound_with_out) {
            let mut out_rows = Vec::with_capacity(inserted_rows.len());
            for (new_r, old_r) in inserted_rows.iter().zip(deleted_rows.iter()) {
                out_rows.push(build_update_output_row(out, &meta.columns, old_r, new_r));
            }
            if let Some((into_phys, into_cols)) = &bo.output_into {
                self.insert_rows_into_physical(into_phys, into_cols, &out_rows)?;
            } else {
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: bo.output_columns.clone(),
                    rows: out_rows,
                }));
            }
        }

        let count = inserted_rows.len() as u64;
        self.rowcount = count as i32;
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count,
                is_select: false,
            });
        }
        let mut updated_col_names: Vec<String> = upd
            .assignments
            .iter()
            .map(|(c, _)| c.clone())
            .collect();
        for (c, _) in &upd.xml_modifies {
            updated_col_names.push(c.clone());
        }
        if has_triggers {
            self.fire_triggers_for_event_with_cols(
                &meta,
                TriggerEvent::Update,
                &inserted_rows,
                &deleted_rows,
                &updated_col_names,
                outputs,
            )?;
        }
        Ok(())
    }

    fn exec_delete_with_triggers(
        &mut self,
        del: &DeleteStmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if let Some((io_meta, io_trigs)) = self.resolve_instead_of_target(&del.target, TriggerEvent::Delete)? {
            let del_sel = build_target_select(&del.target, del.alias.as_deref(), &del.from, &del.where_clause, del.top.as_ref(), &io_meta.columns, None);
            let del_rs = self.run_bound_query(&bind_select(&del_sel, &self.conn, self)?)?;
            let count = del_rs.rows.len() as u64;
            self.rowcount = count as i32;
            if !self.nocount {
                outputs.push(ExecOutput::RowCount { count, is_select: false });
            }
            return self.run_trigger_list(&io_meta, io_trigs, &[], &del_rs.rows, true, outputs);
        }
        let meta_opt = self.has_active_triggers(&del.target, TriggerEvent::Delete)?;
        let bound = bind_delete(del, &self.conn, self)?;
        let Some(meta) = meta_opt else {
            return self.run_bound_write(&bound, outputs);
        };
        if !bound.output_columns.is_empty() || bound.sql.contains(" RETURNING ") {
            return self.run_bound_write(&bound, outputs);
        }

        let col_list: Vec<String> = meta.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
        let sql_with_ret = format!("{} RETURNING {}", bound.sql, col_list.join(", "));
        let sqlite_params: Vec<rusqlite::types::Value> = bound
            .params
            .iter()
            .map(sql_value_to_sqlite_param)
            .collect();
        let deleted_rows = {
            let mut stmt = self
                .conn
                .prepare(&sql_with_ret)
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut rows_iter = stmt
                .query(rusqlite::params_from_iter(sqlite_params.iter()))
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut rows = Vec::new();
            while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let mut vals = Vec::with_capacity(meta.columns.len());
                for (i, c) in meta.columns.iter().enumerate() {
                    let raw = row.get_ref(i).map_err(|e| self.map_sqlite_err(e))?;
                    vals.push(sqlite_value_to_sql_value(raw, &c.sql_type)?);
                }
                rows.push(vals);
            }
            rows
        };
        let count = deleted_rows.len() as u64;
        self.rowcount = count as i32;
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count,
                is_select: false,
            });
        }
        self.fire_triggers_for_event(&meta, TriggerEvent::Delete, &[], &deleted_rows, outputs)
    }

    fn fire_triggers_for_event(
        &mut self,
        meta: &TableMeta,
        ev: TriggerEvent,
        inserted_rows: &[Vec<SqlValue>],
        deleted_rows: &[Vec<SqlValue>],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let default_cols: Vec<String> = if ev == TriggerEvent::Insert {
            meta.columns.iter().map(|c| c.name.clone()).collect()
        } else {
            Vec::new()
        };
        self.fire_triggers_for_event_with_cols(meta, ev, inserted_rows, deleted_rows, &default_cols, outputs)
    }

    fn fire_triggers_for_event_with_cols(
        &mut self,
        meta: &TableMeta,
        ev: TriggerEvent,
        inserted_rows: &[Vec<SqlValue>],
        deleted_rows: &[Vec<SqlValue>],
        updated_col_names: &[String],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let trigs = self.triggers_for_table_cached(meta.object_id)?;
        let matching: Vec<_> = trigs
            .into_iter()
            .filter(|t| {
                !t.is_instead_of
                    && !t.is_disabled
                    && match ev {
                        TriggerEvent::Insert => t.on_insert,
                        TriggerEvent::Update => t.on_update,
                        TriggerEvent::Delete => t.on_delete,
                    }
            })
            .collect();
        if matching.is_empty() {
            return Ok(());
        }
        let upd_entry = build_columns_updated_entry(meta, updated_col_names);
        self.runtime.write().trigger_updated_cols.push(upd_entry);
        let res = self.run_trigger_list(meta, matching, inserted_rows, deleted_rows, false, outputs);
        self.runtime.write().trigger_updated_cols.pop();
        res
    }

    fn run_trigger_list(
        &mut self,
        meta: &TableMeta,
        matching: Vec<pockettsql_catalog::TriggerMeta>,
        inserted_rows: &[Vec<SqlValue>],
        deleted_rows: &[Vec<SqlValue>],
        is_instead_of: bool,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if self.nestlevel >= 32 || self.trigger_depth >= 32 {
            return Err(SqlError::new(
                217,
                16,
                1,
                "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32).",
            ));
        }

        let col_defs: Vec<ColumnDef> = meta
            .columns
            .iter()
            .map(|c| ColumnDef {
                name: c.name.clone(),
                sql_type: c.sql_type.clone(),
                nullable: Some(true),
                identity: None,
                default: None,
                is_primary_key: false,
                is_unique: false,
                references: None,
                fk_constraint_name: None,
                collation: None,
                computed_expr: None,
                persisted: false,
                check_expr: None,
                check_constraint_name: None,
                is_row_start: false,
                is_row_end: false,
                masking_function: None,
                encrypted_with: None,
            })
            .collect();
        let col_names: Vec<String> = meta.columns.iter().map(|c| c.name.clone()).collect();

        let prev_ins = self.temp_tables.remove("inserted");
        let prev_del = self.temp_tables.remove("deleted");

        let ins_meta = self.create_temp_table("inserted", &col_defs, &[], false)?;
        let del_meta = self.create_temp_table("deleted", &col_defs, &[], false)?;
        self.insert_rows_into_physical(&ins_meta.physical_name, &col_names, inserted_rows)?;
        self.insert_rows_into_physical(&del_meta.physical_name, &col_names, deleted_rows)?;

        let mut trig_vars = HashMap::new();
        std::mem::swap(&mut self.vars, &mut trig_vars);
        self.trigger_depth += 1;
        self.nestlevel += 1;

        let mut trig_res = Ok(());
        for t in matching {
            if self
                .active_trigger_stack
                .iter()
                .any(|(oid, _)| *oid == t.object_id)
            {
                continue;
            }
            if is_instead_of {
                self.active_instead_of.push(t.object_id);
            }
            self.active_trigger_stack.push((t.object_id, is_instead_of));
            self.proc_stack.push(t.name.clone());
            self.proc_id_stack.push(t.object_id);
            {
                let mut rt = self.runtime.write();
                rt.trigger_stack = self.active_trigger_stack.clone();
                rt.proc_id = t.object_id;
            }
            if let Ok(batch) = parse_batch(&t.definition)
                && let Some(Stmt::CreateTrigger(ct)) = batch.statements.first()
            {
                self.hoist_declares(&ct.body);
                match self.exec_stmt_list(&ct.body, outputs) {
                    Ok(FlowSignal::Goto(label)) => {
                        trig_res = Err(SqlError::new(
                            133,
                            15,
                            1,
                            format!(
                                "A GOTO statement references the label '{label}' but the label has not been declared."
                            ),
                        ));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        trig_res = Err(e);
                    }
                }
            }
            if trig_res.is_err() && self.error_origin_proc.is_none() {
                self.error_origin_proc = self.proc_stack.last().cloned();
            }
            self.proc_id_stack.pop();
            self.proc_stack.pop();
            self.active_trigger_stack.pop();
            {
                let mut rt = self.runtime.write();
                rt.trigger_stack = self.active_trigger_stack.clone();
                rt.proc_id = *self.proc_id_stack.last().unwrap_or(&0);
            }
            if is_instead_of {
                self.active_instead_of.pop();
            }
            if trig_res.is_err() {
                break;
            }
        }

        self.nestlevel -= 1;
        self.trigger_depth -= 1;
        std::mem::swap(&mut self.vars, &mut trig_vars);
        let _ = self.drop_temp_table("inserted", true);
        let _ = self.drop_temp_table("deleted", true);
        if let Some(p) = prev_ins {
            self.temp_tables.insert("inserted".into(), p);
        }
        if let Some(p) = prev_del {
            self.temp_tables.insert("deleted".into(), p);
        }

        trig_res
    }
    #[inline(never)]
    fn exec_crypto_or_approle_stmt(
        &mut self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::CreateSymmetricKey {
                name,
                algorithm,
                encryptor_cert,
                password,
            } => {
                pockettsql_catalog::tde::create_symmetric_key(
                    &self.conn,
                    name,
                    algorithm,
                    encryptor_cert.as_deref(),
                    password.as_deref(),
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::OpenSymmetricKey {
                name,
                decryptor_cert,
                password,
            } => {
                let (guid, key) = pockettsql_catalog::tde::open_symmetric_key(
                    &self.conn,
                    name,
                    decryptor_cert.as_deref(),
                    password.as_deref(),
                )?;
                self.runtime.write().open_symmetric_keys.insert(guid, key);
                Ok(FlowSignal::None)
            }
            Stmt::CloseSymmetricKey { name } => {
                match name {
                    None => self.runtime.write().open_symmetric_keys.clear(),
                    Some(kname) => {
                        let guid_opt: Option<Vec<u8>> = self
                            .conn
                            .query_row(
                                "SELECT key_guid FROM __sys_symmetric_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                                params![kname],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(|e| self.map_sqlite_err(e))?;
                        if let Some(gv) = guid_opt
                            && gv.len() == 16
                        {
                            let mut g = [0u8; 16];
                            g.copy_from_slice(&gv);
                            self.runtime.write().open_symmetric_keys.remove(&g);
                        }
                    }
                }
                Ok(FlowSignal::None)
            }
            Stmt::DropSymmetricKey { name, if_exists } => {
                let guid_opt: Option<Vec<u8>> = self
                    .conn
                    .query_row(
                        "SELECT key_guid FROM __sys_symmetric_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                        params![name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                pockettsql_catalog::tde::drop_symmetric_key(&self.conn, name, *if_exists)?;
                if let Some(gv) = guid_opt
                    && gv.len() == 16
                {
                    let mut g = [0u8; 16];
                    g.copy_from_slice(&gv);
                    self.runtime.write().open_symmetric_keys.remove(&g);
                }
                Ok(FlowSignal::None)
            }
            Stmt::CreateAsymmetricKey {
                name,
                algorithm,
                password,
            } => {
                pockettsql_catalog::tde::create_asymmetric_key(
                    &self.conn,
                    name,
                    algorithm,
                    password.as_deref(),
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::DropAsymmetricKey { name, if_exists } => {
                pockettsql_catalog::tde::drop_asymmetric_key(&self.conn, name, *if_exists)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateApplicationRole {
                name,
                password,
                default_schema,
            } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_create_application_role(
                    &self.conn,
                    name,
                    password,
                    default_schema.as_deref(),
                )?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::AlterApplicationRole {
                name,
                new_name,
                password,
                default_schema,
            } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_alter_application_role(
                    &self.conn,
                    name,
                    new_name.as_deref(),
                    password.as_deref(),
                    default_schema.as_deref(),
                )?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            Stmt::DropApplicationRole { name, if_exists } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_drop_application_role(&self.conn, name, *if_exists)?;
                outputs.push(ExecOutput::RowCount {
                    count: 0,
                    is_select: false,
                });
                Ok(FlowSignal::None)
            }
            _ => Ok(FlowSignal::None),
        }
    }

    pub(crate) fn current_user_name(&self) -> &str {
        self.user_stack.last().map(|s| s.as_str()).unwrap_or("dbo")
    }

    fn collect_xml_vars(&self) -> HashMap<String, String> {
        self.vars
            .iter()
            .filter(|(_, (_, v))| !v.is_null())
            .map(|(k, (_, v))| (k.clone(), v.to_display_string()))
            .collect()
    }

    fn check_select_permissions(&self, sel: &SelectStmt) -> Result<(), SqlError> {
        if self.is_current_principal_sysadmin() {
            return Ok(());
        }
        let user = self.current_user_name();
        if user.eq_ignore_ascii_case("dbo") || user.eq_ignore_ascii_case("sa") {
            return Ok(());
        }
        let mut cte_names: Vec<String> = sel
            .ctes
            .iter()
            .map(|c| c.name.to_ascii_lowercase())
            .collect();
        for c in &sel.ctes {
            self.check_select_permissions_inner(&c.query, user, &cte_names)?;
        }
        self.check_set_expr_permissions(&sel.body, user, &mut cte_names)
    }

    fn check_select_permissions_inner(
        &self,
        sel: &SelectStmt,
        user: &str,
        outer_ctes: &[String],
    ) -> Result<(), SqlError> {
        let mut cte_names = outer_ctes.to_vec();
        for c in &sel.ctes {
            cte_names.push(c.name.to_ascii_lowercase());
            self.check_select_permissions_inner(&c.query, user, &cte_names)?;
        }
        self.check_set_expr_permissions(&sel.body, user, &mut cte_names)
    }

    fn check_set_expr_permissions(
        &self,
        se: &SetExpr,
        user: &str,
        cte_names: &mut Vec<String>,
    ) -> Result<(), SqlError> {
        match se {
            SetExpr::Query(q) => {
                for tref in &q.from {
                    self.check_table_factor_permissions(&tref.factor, user, cte_names)?;
                    for j in &tref.joins {
                        self.check_table_factor_permissions(&j.right, user, cte_names)?;
                    }
                }
                Ok(())
            }
            SetExpr::SetOp { left, right, .. } => {
                self.check_set_expr_permissions(left, user, cte_names)?;
                self.check_set_expr_permissions(right, user, cte_names)
            }
            SetExpr::Parenthesized(inner) => self.check_select_permissions_inner(inner, user, cte_names),
        }
    }

    fn check_table_factor_permissions(
        &self,
        tf: &TableFactor,
        user: &str,
        cte_names: &[String],
    ) -> Result<(), SqlError> {
        match tf {
            TableFactor::Table { name, .. } => {
                if is_temp_or_var_obj(name)
                    || (name.schema_name().is_none()
                        && cte_names.contains(&name.table_name().to_ascii_lowercase()))
                {
                    return Ok(());
                }
                let schema = name.schema_name().unwrap_or("dbo");
                if schema.eq_ignore_ascii_case("sys")
                    || schema.eq_ignore_ascii_case("INFORMATION_SCHEMA")
                {
                    return Ok(());
                }
                if let Some(tm) = find_table(&self.conn, schema, name.table_name())? {
                    let db_now = self.current_db();
                    crate::security::check_object_permission_with_chain(
                        &self.conn,
                        &db_now,
                        user,
                        tm.object_id,
                        "SELECT",
                        self.ownership_chain_schema.as_deref(),
                    )?;
                }
                Ok(())
            }
            TableFactor::Derived { query, .. } => {
                self.check_select_permissions_inner(query, user, cte_names)
            }
            _ => Ok(()),
        }
    }

    fn has_any_disabled_clustered_cached(&self) -> bool {
        if self.tx_had_ddl {
            return self
                .conn
                .prepare_cached(
                    "SELECT 1 FROM __sys_indexes WHERE index_id = 1 AND is_disabled = 1 LIMIT 1",
                )
                .and_then(|mut s| s.exists([]))
                .unwrap_or(false);
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        {
            let guard = self.catalog_cache.inner.read();
            if let Some(flag) = guard.has_any_disabled_clustered {
                return flag;
            }
        }
        let val = self
            .conn
            .prepare_cached(
                "SELECT 1 FROM __sys_indexes WHERE index_id = 1 AND is_disabled = 1 LIMIT 1",
            )
            .and_then(|mut s| s.exists([]))
            .unwrap_or(false);
        let mut guard = self.catalog_cache.inner.write();
        if guard.schema_ver == cur_ver {
            guard.has_any_disabled_clustered = Some(val);
        }
        val
    }

    fn has_disabled_clustered_index(&self, object_id: i64) -> bool {
        if !self.has_any_disabled_clustered_cached() {
            return false;
        }
        self.conn
            .prepare_cached(
                "SELECT 1 FROM __sys_indexes WHERE object_id = ?1 AND index_id = 1 AND is_disabled = 1 LIMIT 1",
            )
            .and_then(|mut s| s.exists(params![object_id]))
            .unwrap_or(false)
    }

    fn check_table_clustered_index_enabled(
        &self,
        object_id: i64,
        display_name: &str,
    ) -> Result<(), SqlError> {
        if !self.has_any_disabled_clustered_cached() {
            return Ok(());
        }
        let disabled_idx: Option<String> = self
            .conn
            .prepare_cached(
                "SELECT name FROM __sys_indexes WHERE object_id = ?1 AND index_id = 1 AND is_disabled = 1 LIMIT 1",
            )
            .map_err(|e| SqlError::internal(e.to_string()))?
            .query_row(params![object_id], |r| r.get(0))
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if let Some(idx_name) = disabled_idx {
            return Err(SqlError::new(
                8655,
                16,
                1,
                format!(
                    "The query processor is unable to produce a plan because the index '{idx_name}' on table or view '{display_name}' is disabled."
                ),
            ));
        }
        Ok(())
    }

    fn check_select_disabled_clustered_indexes(&self, sel: &SelectStmt) -> Result<(), SqlError> {
        if !self.has_any_disabled_clustered_cached() {
            return Ok(());
        }
        let mut tables: Vec<&ObjectName> = Vec::new();
        collect_table_names_from_set_expr(&sel.body, &mut tables);
        for cte in &sel.ctes {
            collect_table_names_from_set_expr(&cte.query.body, &mut tables);
        }
        for name in tables {
            if is_temp_or_var_obj(name) {
                continue;
            }
            let schema = name.schema_name().unwrap_or("dbo");
            if let Some(tm) = self.find_table_cached(schema, name.table_name())? {
                self.check_table_clustered_index_enabled(tm.object_id, &name.display())?;
            }
        }
        Ok(())
    }

    fn exec_alter_index(
        &self,
        index_name: Option<&str>,
        table: &ObjectName,
        action: AlterIndexAction,
    ) -> Result<(), SqlError> {
        let tm = self.resolve_user_table(table)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT index_id, name, is_unique, is_disabled, columns_json, filter_definition FROM __sys_indexes WHERE object_id = ?1 ORDER BY index_id",
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let all_idxs: Vec<(i64, String, bool, bool, String, Option<String>)> = stmt
            .query_map(params![tm.object_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? != 0,
                    r.get::<_, i64>(3)? != 0,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(|e| SqlError::internal(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        drop(stmt);

        let matching: Vec<_> = all_idxs
            .into_iter()
            .filter(|(_, nm, _, _, _, _)| match index_name {
                Some(target) => nm.eq_ignore_ascii_case(target),
                None => true,
            })
            .collect();
        if index_name.is_some() && matching.is_empty() {
            return Err(SqlError::new(
                1088,
                16,
                1,
                format!(
                    "Cannot find the index '{}' because it does not exist or you do not have permission.",
                    index_name.unwrap_or("")
                ),
            ));
        }

        for (idx_id, nm, is_unique, is_disabled, cols_json, filter_def) in matching {
            let idx_phys = format!("{}__{}", tm.physical_name, nm.to_ascii_lowercase());
            let (idx_qual, tbl_bare) = match tm.physical_name.split_once('.') {
                Some((sch_alias, bare)) => (
                    format!("{}.{}", sqlite_ident(sch_alias), sqlite_ident(&idx_phys)),
                    sqlite_ident(bare),
                ),
                None => (sqlite_ident(&idx_phys), sqlite_ident(&tm.physical_name)),
            };
            match action {
                AlterIndexAction::Disable => {
                    self.conn
                        .execute(
                            "UPDATE __sys_indexes SET is_disabled = 1 WHERE object_id = ?1 AND index_id = ?2",
                            params![tm.object_id, idx_id],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    if idx_id > 1 {
                        self.conn
                            .execute_batch(&format!("DROP INDEX IF EXISTS {idx_qual}"))
                            .map_err(|e| SqlError::internal(e.to_string()))?;
                    }
                }
                AlterIndexAction::Rebuild => {
                    if idx_id > 1 {
                        self.conn
                            .execute_batch(&format!("DROP INDEX IF EXISTS {idx_qual}"))
                            .map_err(|e| SqlError::internal(e.to_string()))?;
                        let mut ic_stmt = self
                            .conn
                            .prepare(
                                r#"
                                SELECT c.name, ic.is_descending_key, ic.is_included_column
                                FROM __sys_index_columns ic
                                JOIN __sys_columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
                                WHERE ic.object_id = ?1 AND ic.index_id = ?2
                                ORDER BY ic.is_included_column ASC, ic.key_ordinal ASC, ic.index_column_id ASC
                                "#,
                            )
                            .map_err(|e| SqlError::internal(e.to_string()))?;
                        let ic_cols: Vec<(String, bool, bool)> = ic_stmt
                            .query_map(params![tm.object_id, idx_id], |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, i64>(1)? != 0,
                                    r.get::<_, i64>(2)? != 0,
                                ))
                            })
                            .map_err(|e| SqlError::internal(e.to_string()))?
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|e| SqlError::internal(e.to_string()))?;
                        let mut col_exprs: Vec<String> = Vec::new();
                        if !ic_cols.is_empty() {
                            let mut key_names = Vec::new();
                            for (cname, is_desc, is_inc) in ic_cols {
                                if !is_inc {
                                    let dir = if is_desc { "DESC" } else { "ASC" };
                                    col_exprs.push(format!("{} {dir}", sqlite_ident(&cname)));
                                    key_names.push(cname);
                                } else if !is_unique
                                    && !key_names.iter().any(|k| k.eq_ignore_ascii_case(&cname))
                                {
                                    col_exprs.push(format!("{} ASC", sqlite_ident(&cname)));
                                }
                            }
                        } else {
                            let parsed_cols: Vec<String> = if cols_json.trim().starts_with('[') {
                                serde_json::from_str(&cols_json).unwrap_or_default()
                            } else {
                                cols_json
                                    .split(',')
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect()
                            };
                            for cname in parsed_cols {
                                col_exprs.push(format!("{} ASC", sqlite_ident(&cname)));
                            }
                        }
                        if !col_exprs.is_empty() {
                            let uniq = if is_unique { "UNIQUE " } else { "" };
                            let where_sql = filter_def
                                .as_deref()
                                .filter(|w| !w.trim().is_empty())
                                .map(|w| format!(" WHERE {w}"))
                                .unwrap_or_default();
                            let sql = format!(
                                "CREATE {uniq}INDEX {idx_qual} ON {tbl_bare} ({}){where_sql}",
                                col_exprs.join(", ")
                            );
                            if let Err(e) = self.conn.execute_batch(&sql) {
                                if matches!(
                                    e,
                                    rusqlite::Error::SqliteFailure(
                                        rusqlite::ffi::Error {
                                            code: rusqlite::ErrorCode::ConstraintViolation,
                                            ..
                                        },
                                        _
                                    )
                                ) {
                                    return Err(SqlError::new(
                                        1505,
                                        16,
                                        1,
                                        format!(
                                            "The CREATE UNIQUE INDEX statement terminated because a duplicate key was found for the object name '{}' and the index name '{nm}'.",
                                            table.display()
                                        ),
                                    ));
                                }
                                return Err(self.map_sqlite_err(e));
                            }
                        }
                    }
                    self.conn
                        .execute(
                            "UPDATE __sys_indexes SET is_disabled = 0 WHERE object_id = ?1 AND index_id = ?2",
                            params![tm.object_id, idx_id],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                }
                AlterIndexAction::Reorganize => {
                    if is_disabled && index_name.is_some() {
                        return Err(SqlError::new(
                            2552,
                            16,
                            1,
                            format!(
                                "The index '{nm}' on table '{}' cannot be reorganized because it is disabled.",
                                table.display()
                            ),
                        ));
                    }
                    let _ = self.conn.execute_batch("PRAGMA optimize;");
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_with_ddl_trigger<F>(
        &mut self,
        event_type: &str,
        schema_name: &str,
        object_name: &str,
        object_type: &str,
        tsql_cmd: &str,
        outputs: &mut Vec<ExecOutput>,
        ddl_op: F,
    ) -> Result<(), SqlError>
    where
        F: FnOnce(&mut Self) -> Result<(), SqlError>,
    {
        if self.in_ddl_trigger {
            return ddl_op(self);
        }
        let db_trigs = find_ddl_triggers(&self.conn, 0)?;
        let srv_trigs = {
            let cur_db = self.current_db();
            if cur_db.eq_ignore_ascii_case("master") {
                find_ddl_triggers(&self.conn, 100)?
            } else {
                let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                    "master",
                    &self.runtime.read().login_name,
                )));
                let (_, mconn) = self.instance.open_database_connection("master", rt)?;
                find_ddl_triggers(&mconn, 100)?
            }
        };
        let matching: Vec<_> = db_trigs
            .into_iter()
            .chain(srv_trigs)
            .filter(|t| !t.is_disabled && ddl_event_matches(&t.ddl_events, event_type))
            .collect();
        if matching.is_empty() {
            return ddl_op(self);
        }

        let sp_name = format!("__ddl_trig_sp_{}", self.trigger_depth);
        self.conn
            .execute_batch(&format!("SAVEPOINT \"{sp_name}\""))
            .map_err(|e| self.map_sqlite_err(e))?;

        if let Err(e) = ddl_op(self) {
            let _ = self.conn.execute_batch(&format!(
                "ROLLBACK TO SAVEPOINT \"{sp_name}\"; RELEASE SAVEPOINT \"{sp_name}\";"
            ));
            return Err(e);
        }

        let xml = build_eventdata_xml(
            event_type,
            schema_name,
            object_name,
            object_type,
            tsql_cmd,
            self.session_id as u32,
            &self.current_db(),
            &self.runtime.read().login_name,
            self.current_user_name(),
        );
        let prev_in_ddl = self.in_ddl_trigger;
        let prev_rb = self.ddl_trigger_rolled_back;
        let prev_eventdata = self.runtime.read().eventdata_xml.clone();
        self.runtime.write().eventdata_xml = Some(xml);
        self.in_ddl_trigger = true;
        self.ddl_trigger_rolled_back = false;
        self.trigger_depth += 1;
        self.nestlevel += 1;

        let mut trig_res: Result<(), SqlError> = Ok(());
        for trig in matching {
            if let Ok(parsed) = parse_batch(&trig.definition)
                && let Some(Stmt::CreateTrigger(ct)) = parsed.statements.first()
            {
                for st in &ct.body {
                    match self.exec_stmt(st, outputs) {
                        Ok(FlowSignal::Return(_)) | Ok(FlowSignal::None) => {}
                        Ok(_) => {}
                        Err(err) => {
                            trig_res = Err(err);
                            break;
                        }
                    }
                    if self.ddl_trigger_rolled_back {
                        break;
                    }
                }
            }
            if trig_res.is_err() || self.ddl_trigger_rolled_back {
                break;
            }
        }

        self.trigger_depth -= 1;
        self.nestlevel -= 1;
        self.in_ddl_trigger = prev_in_ddl;
        let was_rb = self.ddl_trigger_rolled_back;
        self.ddl_trigger_rolled_back = prev_rb;
        self.runtime.write().eventdata_xml = prev_eventdata;

        if was_rb || trig_res.is_err() {
            let _ = self.conn.execute_batch(&format!(
                "ROLLBACK TO SAVEPOINT \"{sp_name}\"; RELEASE SAVEPOINT \"{sp_name}\";"
            ));
            self.invalidate_db_schema();
            return match trig_res {
                Err(e) => Err(e),
                Ok(()) => Err(SqlError::new(
                    3609,
                    16,
                    1,
                    "The transaction ended in the trigger. The batch has been aborted.",
                )),
            };
        }

        self.conn
            .execute_batch(&format!("RELEASE SAVEPOINT \"{sp_name}\""))
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok(())
    }
}

fn ddl_event_matches(configured: &[String], event_type: &str) -> bool {
    let ev = event_type.to_ascii_uppercase();
    for raw in configured {
        let g = raw.trim().to_ascii_uppercase();
        if g == ev || g == "DDL_EVENTS" || g == "DDL_DATABASE_LEVEL_EVENTS" || g == "DDL_SERVER_LEVEL_EVENTS" {
            return true;
        }
        let matched = match g.as_str() {
            "DDL_TABLE_VIEW_EVENTS" => matches!(
                ev.as_str(),
                "CREATE_TABLE"
                    | "ALTER_TABLE"
                    | "DROP_TABLE"
                    | "CREATE_VIEW"
                    | "ALTER_VIEW"
                    | "DROP_VIEW"
            ),
            "DDL_TABLE_EVENTS" => {
                matches!(ev.as_str(), "CREATE_TABLE" | "ALTER_TABLE" | "DROP_TABLE")
            }
            "DDL_VIEW_EVENTS" => matches!(ev.as_str(), "CREATE_VIEW" | "ALTER_VIEW" | "DROP_VIEW"),
            "DDL_INDEX_EVENTS" => {
                matches!(ev.as_str(), "CREATE_INDEX" | "ALTER_INDEX" | "DROP_INDEX")
            }
            "DDL_PROCEDURE_EVENTS" => matches!(
                ev.as_str(),
                "CREATE_PROCEDURE" | "ALTER_PROCEDURE" | "DROP_PROCEDURE"
            ),
            "DDL_FUNCTION_EVENTS" => matches!(
                ev.as_str(),
                "CREATE_FUNCTION" | "ALTER_FUNCTION" | "DROP_FUNCTION"
            ),
            "DDL_TRIGGER_EVENTS" => matches!(
                ev.as_str(),
                "CREATE_TRIGGER" | "ALTER_TRIGGER" | "DROP_TRIGGER"
            ),
            "DDL_PROGRAMMING_EVENTS" => matches!(
                ev.as_str(),
                "CREATE_PROCEDURE"
                    | "ALTER_PROCEDURE"
                    | "DROP_PROCEDURE"
                    | "CREATE_FUNCTION"
                    | "ALTER_FUNCTION"
                    | "DROP_FUNCTION"
                    | "CREATE_TRIGGER"
                    | "ALTER_TRIGGER"
                    | "DROP_TRIGGER"
            ),
            _ => false,
        };
        if matched {
            return true;
        }
    }
    false
}

fn xml_escape_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[allow(clippy::too_many_arguments)]
fn build_eventdata_xml(
    event_type: &str,
    schema_name: &str,
    object_name: &str,
    object_type: &str,
    tsql_cmd: &str,
    spid: u32,
    db_name: &str,
    login_name: &str,
    user_name: &str,
) -> String {
    let post_time = chrono::Utc::now()
        .naive_utc()
        .format("%Y-%m-%dT%H:%M:%S%.3f")
        .to_string();
    format!(
        "<EVENT_INSTANCE><EventType>{}</EventType><PostTime>{}</PostTime><SPID>{}</SPID><ServerName>pockettsql</ServerName><LoginName>{}</LoginName><UserName>{}</UserName><DatabaseName>{}</DatabaseName><SchemaName>{}</SchemaName><ObjectName>{}</ObjectName><ObjectType>{}</ObjectType><TSQLCommand><SetOptions ANSI_NULLS=\"ON\" /><CommandText>{}</CommandText></TSQLCommand></EVENT_INSTANCE>",
        xml_escape_text(event_type),
        post_time,
        spid,
        xml_escape_text(login_name),
        xml_escape_text(user_name),
        xml_escape_text(db_name),
        xml_escape_text(schema_name),
        xml_escape_text(object_name),
        xml_escape_text(object_type),
        xml_escape_text(tsql_cmd),
    )
}

impl SessionVarsView for Session {
    fn get_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
        self.vars.get(&name.to_ascii_lowercase()).cloned()
    }

    fn get_sys_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
        match name.to_ascii_uppercase().as_str() {
            "VERSION" => Some((
                SqlType::NVarChar(Some(256)),
                SqlValue::String(self.instance.sql_version().version_banner()),
            )),
            "SERVERNAME" => Some((
                SqlType::NVarChar(Some(128)),
                SqlValue::String("pockettsql".into()),
            )),
            "SPID" => Some((SqlType::SmallInt, SqlValue::SmallInt(self.session_id as i16))),
            "ROWCOUNT" => Some((SqlType::Int, SqlValue::Int(self.rowcount))),
            "TRANCOUNT" => Some((SqlType::Int, SqlValue::Int(self.trancount))),
            "IDENTITY" => Some((
                SqlType::Decimal {
                    precision: 38,
                    scale: 0,
                },
                match self.last_identity {
                    Some(id) => SqlValue::Decimal(SqlDecimal::from_i64(id)),
                    None => SqlValue::Null,
                },
            )),
            "ERROR" => Some((SqlType::Int, SqlValue::Int(self.last_error))),
            "FETCH_STATUS" => Some((SqlType::Int, SqlValue::Int(self.fetch_status))),
            "CURSOR_ROWS" => Some((SqlType::Int, SqlValue::Int(self.last_cursor_rows))),
            "PROCID" => Some((
                SqlType::Int,
                SqlValue::Int(*self.proc_id_stack.last().unwrap_or(&0) as i32),
            )),
            "TEXTSIZE" => Some((SqlType::Int, SqlValue::Int(self.textsize as i32))),
            "MAX_PRECISION" => Some((SqlType::TinyInt, SqlValue::TinyInt(38))),
            "SERVICENAME" => Some((
                SqlType::NVarChar(Some(128)),
                SqlValue::String("MSSQLSERVER".into()),
            )),
            "DBTS" => {
                let rv: u64 = self
                    .conn
                    .query_row(
                        "SELECT COALESCE(val, 0) FROM __sys_rowversion_seq WHERE id = 1",
                        [],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap_or(0) as u64;
                Some((SqlType::Binary(8), SqlValue::Binary(rv.to_be_bytes().to_vec())))
            }
            "NESTLEVEL" => Some((SqlType::Int, SqlValue::Int(self.nestlevel))),
            "LANGUAGE" => Some((
                SqlType::NVarChar(Some(128)),
                SqlValue::String(self.language.clone()),
            )),
            "DATEFIRST" => Some((
                SqlType::TinyInt,
                SqlValue::TinyInt(self.datefirst as u8),
            )),
            "LOCK_TIMEOUT" => Some((
                SqlType::Int,
                SqlValue::Int(self.lock_timeout_ms as i32),
            )),
            "OPTIONS" => Some((SqlType::Int, SqlValue::Int(self.options_bitmask()))),
            "MICROSOFTVERSION" => Some((SqlType::Int, SqlValue::Int(0x1000_03E8_u32 as i32))),
            "XACT_STATE" => Some((
                SqlType::SmallInt,
                SqlValue::SmallInt(if self.xact_uncommittable {
                    -1
                } else if self.trancount > 0 {
                    1
                } else {
                    0
                }),
            )),
            other => builtin_static_sys_var(other),
        }
    }

    fn last_identity(&self) -> Option<i64> {
        self.last_identity
    }

    fn last_catch_error(&self) -> Option<&SqlError> {
        self.last_catch_error.as_ref()
    }

    fn last_catch_procedure(&self) -> Option<&str> {
        self.last_catch_procedure.as_deref()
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
        self.active_trigger_stack
            .iter()
            .filter(|(oid, is_io)| {
                obj_id.is_none_or(|f| *oid == f) && type_filter.is_none_or(|io| *is_io == io)
            })
            .count() as i32
    }

    fn find_temp_table(&self, name: &str) -> Option<TableMeta> {
        self.temp_tables.get(&name.to_ascii_lowercase()).cloned()
    }

    fn get_xml_doc(&self, handle: i32) -> Option<String> {
        self.xml_docs.get(&handle).cloned()
    }

    fn current_user(&self) -> &str {
        self.current_user_name()
    }

    fn has_unmask(&self) -> bool {
        crate::security::has_unmask_permission(&self.conn, self.current_user_name())
    }

    fn compat_level(&self) -> i32 {
        self.runtime.read().compat_level
    }

    fn ansi_nulls(&self) -> bool {
        self.ansi_nulls
    }

    fn concat_null_yields_null(&self) -> bool {
        self.concat_null_yields_null
    }

    fn quoted_identifier(&self) -> bool {
        self.quoted_identifier
    }

    fn arithabort(&self) -> bool {
        self.arithabort
    }

    fn arithignore(&self) -> bool {
        self.arithignore
    }

    fn ansi_warnings(&self) -> bool {
        self.ansi_warnings
    }

    fn datefirst(&self) -> i32 {
        self.datefirst
    }

    fn dateformat(&self) -> &str {
        &self.dateformat
    }

    fn rowcount_limit(&self) -> i64 {
        self.rowcount_limit
    }

    fn current_database(&self) -> String {
        self.current_db()
    }

    fn cached_database_id(&self) -> Option<u32> {
        if self.tx_had_ddl {
            return Some(pockettsql_catalog::tde::lookup_database_id(
                &self.conn,
                &self.current_db_cached,
            ));
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        {
            let guard = self.catalog_cache.inner.read();
            if let Some(id) = guard.database_id {
                return Some(id);
            }
        }
        let id = pockettsql_catalog::tde::lookup_database_id(&self.conn, &self.current_db_cached);
        let mut guard = self.catalog_cache.inner.write();
        if guard.schema_ver == cur_ver {
            guard.database_id = Some(id);
        }
        Some(id)
    }

    fn cached_find_synonym(&self, schema: &str, name: &str) -> Option<Option<String>> {
        if self.tx_had_ddl {
            return find_synonym(&self.conn, schema, name).ok();
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        let key = (schema.to_ascii_lowercase(), name.to_ascii_lowercase());
        {
            let guard = self.catalog_cache.inner.read();
            if let Some(hit) = guard.synonyms.get(&key) {
                return Some(hit.clone());
            }
        }
        let val = find_synonym(&self.conn, schema, name).ok()?;
        let mut guard = self.catalog_cache.inner.write();
        if guard.schema_ver == cur_ver {
            if guard.synonyms.len() >= 1024 {
                guard.synonyms.clear();
            }
            guard.synonyms.insert(key, val.clone());
        }
        Some(val)
    }

    fn cached_find_table(&self, schema: &str, name: &str) -> Option<Option<TableMeta>> {
        self.find_table_cached(schema, name).ok()
    }

    fn cached_find_module(
        &self,
        schema: &str,
        name: &str,
        obj_type: Option<&str>,
    ) -> Option<Option<ModuleMeta>> {
        self.find_module_cached(schema, name, obj_type).ok()
    }

    fn cached_rls_policies(&self, object_id: i64) -> Option<Vec<SecurityPolicyMeta>> {
        if self.tx_had_ddl {
            return find_active_rls_policies(&self.conn, object_id).ok();
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        {
            let guard = self.catalog_cache.inner.read();
            if let Some(hit) = guard.rls_policies.get(&object_id) {
                return Some(hit.to_vec());
            }
        }
        let val = find_active_rls_policies(&self.conn, object_id).ok()?;
        let mut guard = self.catalog_cache.inner.write();
        if guard.schema_ver == cur_ver {
            if guard.rls_policies.len() >= 1024 {
                guard.rls_policies.clear();
            }
            guard
                .rls_policies
                .insert(object_id, Arc::from(val.clone()));
        }
        Some(val)
    }

    fn cached_table_crypto_map(&self, object_id: i64) -> Option<HashMap<String, ColumnCryptoMeta>> {
        if self.tx_had_ddl {
            let db_id = self.cached_database_id().unwrap_or(5);
            return pockettsql_catalog::tde::load_table_column_crypto_map(
                &self.conn, db_id, object_id,
            )
            .ok();
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        {
            let guard = self.catalog_cache.inner.read();
            if let Some(hit) = guard.crypto_maps.get(&object_id) {
                return Some((**hit).clone());
            }
        }
        let db_id = self.cached_database_id().unwrap_or(5);
        let val = pockettsql_catalog::tde::load_table_column_crypto_map(&self.conn, db_id, object_id)
            .ok()?;
        let mut guard = self.catalog_cache.inner.write();
        if guard.schema_ver == cur_ver {
            if guard.crypto_maps.len() >= 1024 {
                guard.crypto_maps.clear();
            }
            guard
                .crypto_maps
                .insert(object_id, Arc::new(val.clone()));
        }
        Some(val)
    }

    fn cached_temporal_meta(&self, object_id: i64) -> Option<Option<TemporalMeta>> {
        if self.tx_had_ddl {
            return find_temporal_meta(&self.conn, object_id).ok();
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        {
            let guard = self.catalog_cache.inner.read();
            if let Some(hit) = guard.temporal_metas.get(&object_id) {
                return Some(hit.clone());
            }
        }
        let val = find_temporal_meta(&self.conn, object_id).ok()?;
        let mut guard = self.catalog_cache.inner.write();
        if guard.schema_ver == cur_ver {
            if guard.temporal_metas.len() >= 1024 {
                guard.temporal_metas.clear();
            }
            guard.temporal_metas.insert(object_id, val.clone());
        }
        Some(val)
    }

    fn attach_external_db(&self, db: &str) -> Option<String> {
        if db.eq_ignore_ascii_case(&self.current_db()) {
            return Some("main".to_string());
        }
        self.attach_external_db_only(db)
    }

    fn resolve_external_table(
        &self,
        db: &str,
        schema: &str,
        table: &str,
    ) -> Option<(String, TableMeta)> {
        if db.eq_ignore_ascii_case(&self.current_db()) {
            if let Ok(Some(tm)) = find_table(&self.conn, schema, table)
                .or_else(|_| find_table(&self.conn, "dbo", table))
            {
                return Some(("main".to_string(), tm));
            }
            return None;
        }
        let alias = self.attach_external_db_only(db)?;
        let tm = find_table_in_attached_schema(&self.conn, &alias, schema, table)
            .or_else(|| find_table_in_attached_schema(&self.conn, &alias, "dbo", table))?;
        Some((alias, tm))
    }
}

impl Session {
    fn attach_external_db_only(&self, db: &str) -> Option<String> {
        let db_key = db.to_ascii_lowercase();
        if let Some(a) = self.attached_dbs.borrow().get(&db_key) {
            return Some(a.clone());
        }
        let (canonical, dsn) = self.instance.db_attach_spec(db).ok()?;
        let alias = format!(
            "__ext_{}",
            canonical
                .to_ascii_lowercase()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect::<String>()
        );
        self.conn
            .execute(
                &format!("ATTACH DATABASE ?1 AS {}", sqlite_ident(&alias)),
                rusqlite::params![dsn],
            )
            .ok()?;
        self.attached_dbs.borrow_mut().insert(db_key, alias.clone());
        Some(alias)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.trancount > 0 || self.tx_sqlite_active || !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
            self.tx_sqlite_active = false;
        }
        self.instance
            .app_locks
            .release_all_for_owner(LockOwner::Transaction(self.session_id));
        self.instance
            .app_locks
            .release_all_for_owner(LockOwner::Session(self.session_id));
        self.instance.lock_manager.release_all(self.session_id);
        self.instance.lock_manager.clear_session(self.session_id);
    }
}

#[derive(Default, Clone, Copy)]
struct DynSysViewFlags {
    msgs: bool,
    cfgs: bool,
    logins: bool,
    srv_mem: bool,
    locks: bool,
    hadr: bool,
}

impl Session {
    fn collect_expr_sys_views(expr: &Expr, flags: &mut DynSysViewFlags) {
        match expr {
            Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => {
                Self::collect_sys_view_flags(sub, flags);
            }
            Expr::InSubquery { expr, subquery, .. } => {
                Self::collect_expr_sys_views(expr, flags);
                Self::collect_sys_view_flags(subquery, flags);
            }
            Expr::QuantifiedCompare { left, subquery, .. } => {
                Self::collect_expr_sys_views(left, flags);
                Self::collect_sys_view_flags(subquery, flags);
            }
            Expr::Unary { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Collate { expr, .. } => Self::collect_expr_sys_views(expr, flags),
            Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
                Self::collect_expr_sys_views(left, flags);
                Self::collect_expr_sys_views(right, flags);
            }
            Expr::AtTimeZone { expr, tz } => {
                Self::collect_expr_sys_views(expr, flags);
                Self::collect_expr_sys_views(tz, flags);
            }
            Expr::InList { expr, list, .. } => {
                Self::collect_expr_sys_views(expr, flags);
                for item in list {
                    Self::collect_expr_sys_views(item, flags);
                }
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                Self::collect_expr_sys_views(expr, flags);
                Self::collect_expr_sys_views(low, flags);
                Self::collect_expr_sys_views(high, flags);
            }
            Expr::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                Self::collect_expr_sys_views(expr, flags);
                Self::collect_expr_sys_views(pattern, flags);
                if let Some(esc) = escape {
                    Self::collect_expr_sys_views(esc, flags);
                }
            }
            Expr::Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                if let Some(op) = operand {
                    Self::collect_expr_sys_views(op, flags);
                }
                for (w, t) in when_clauses {
                    Self::collect_expr_sys_views(w, flags);
                    Self::collect_expr_sys_views(t, flags);
                }
                if let Some(e) = else_clause {
                    Self::collect_expr_sys_views(e, flags);
                }
            }
            Expr::Convert { expr, style, .. } => {
                Self::collect_expr_sys_views(expr, flags);
                if let Some(st) = style {
                    Self::collect_expr_sys_views(st, flags);
                }
            }
            Expr::FunctionCall {
                name,
                args,
                within_group,
                over,
                ..
            } => {
                if name.table_name().eq_ignore_ascii_case("FORMATMESSAGE") {
                    flags.msgs = true;
                }
                for arg in args {
                    if let pockettsql_parser::FunctionArg::Expr(e) = arg {
                        Self::collect_expr_sys_views(e, flags);
                    }
                }
                if let Some(wg) = within_group {
                    for ob in wg {
                        Self::collect_expr_sys_views(&ob.expr, flags);
                    }
                }
                if let Some(w) = over {
                    for p in &w.partition_by {
                        Self::collect_expr_sys_views(p, flags);
                    }
                    for ob in &w.order_by {
                        Self::collect_expr_sys_views(&ob.expr, flags);
                    }
                }
            }
            Expr::MethodCall { target, args, .. } => {
                Self::collect_expr_sys_views(target, flags);
                for a in args {
                    Self::collect_expr_sys_views(a, flags);
                }
            }
            Expr::StaticMethodCall { args, .. } => {
                for a in args {
                    Self::collect_expr_sys_views(a, flags);
                }
            }
            Expr::JsonObject { pairs, .. } => {
                for (k, v) in pairs {
                    Self::collect_expr_sys_views(k, flags);
                    Self::collect_expr_sys_views(v, flags);
                }
            }
            Expr::JsonArray { items, .. } => {
                for item in items {
                    Self::collect_expr_sys_views(item, flags);
                }
            }
            Expr::JsonObjectAgg { key, value, .. } => {
                Self::collect_expr_sys_views(key, flags);
                Self::collect_expr_sys_views(value, flags);
            }
            Expr::JsonArrayAgg {
                value, order_by, ..
            } => {
                Self::collect_expr_sys_views(value, flags);
                for ob in order_by {
                    Self::collect_expr_sys_views(&ob.expr, flags);
                }
            }
            _ => {}
        }
    }

    fn collect_tf_sys_views(tf: &TableFactor, flags: &mut DynSysViewFlags) {
        match tf {
            TableFactor::Table { name, .. } => {
                let sch = name.schema_name().unwrap_or("");
                if sch.eq_ignore_ascii_case("sys") {
                    match name.table_name().to_ascii_uppercase().as_str() {
                        "MESSAGES" | "SYSMESSAGES" => flags.msgs = true,
                        "SYSCONFIGURES" | "SYSCURCONFIGS" => flags.cfgs = true,
                        "SYSLOGINS" => flags.logins = true,
                        "SERVER_ROLE_MEMBERS" => flags.srv_mem = true,
                        "DM_TRAN_LOCKS" => flags.locks = true,
                        "DM_HADR_DATABASE_REPLICA_STATES" => flags.hadr = true,
                        _ => {}
                    }
                }
            }
            TableFactor::Derived { query, .. } => {
                Self::collect_sys_view_flags(query, flags);
            }
            TableFactor::Pivot { source, .. } | TableFactor::Unpivot { source, .. } => {
                Self::collect_tf_sys_views(source, flags);
            }
            _ => {}
        }
    }

    fn collect_sys_view_flags(sel: &SelectStmt, flags: &mut DynSysViewFlags) {
        for c in &sel.ctes {
            Self::collect_sys_view_flags(&c.query, flags);
        }
        Self::collect_set_expr_sys_views(&sel.body, flags);
    }

    fn collect_set_expr_sys_views(se: &SetExpr, flags: &mut DynSysViewFlags) {
        match se {
            SetExpr::Query(q) => {
                for item in &q.projection {
                    if let SelectItem::Expr { expr, .. } = item {
                        Self::collect_expr_sys_views(expr, flags);
                    }
                }
                for tr in &q.from {
                    Self::collect_tf_sys_views(&tr.factor, flags);
                    for j in &tr.joins {
                        Self::collect_tf_sys_views(&j.right, flags);
                        if let Some(on_expr) = &j.on {
                            Self::collect_expr_sys_views(on_expr, flags);
                        }
                    }
                }
                if let Some(w) = &q.where_clause {
                    Self::collect_expr_sys_views(w, flags);
                }
                if let Some(h) = &q.having {
                    Self::collect_expr_sys_views(h, flags);
                }
            }
            SetExpr::SetOp { left, right, .. } => {
                Self::collect_set_expr_sys_views(left, flags);
                Self::collect_set_expr_sys_views(right, flags);
            }
            SetExpr::Parenthesized(inner) => Self::collect_sys_view_flags(inner, flags),
        }
    }

    fn maybe_sync_dynamic_sys_views(&self, sel: &SelectStmt) -> Result<(), SqlError> {
        let mut flags = DynSysViewFlags::default();
        Self::collect_sys_view_flags(sel, &mut flags);
        if flags.msgs {
            sync_messages_cache(&self.conn, &self.instance.list_custom_messages())?;
        }
        if flags.cfgs {
            sync_configs_cache(&self.conn, &self.instance.list_configurations())?;
        }
        if flags.logins {
            sync_syslogins_cache(&self.conn, &self.instance.list_logins_detailed())?;
        }
        if flags.srv_mem {
            sync_server_role_members_cache(
                &self.conn,
                &self.instance.list_server_role_members_detailed(),
            )?;
        }
        if flags.locks {
            let db_id: i64 = self
                .instance
                .list_databases()?
                .into_iter()
                .find(|(_, n, _, _)| n.eq_ignore_ascii_case(&self.current_db_cached))
                .map(|(id, ..)| id)
                .unwrap_or(1);
            sync_dm_tran_locks_cache(
                &self.conn,
                db_id,
                &self.instance.lock_manager.active_locks_snapshot(),
            )?;
        }
        if flags.hadr {
            let ids: Vec<i64> = self
                .instance
                .list_databases()?
                .into_iter()
                .map(|(id, ..)| id)
                .collect();
            let is_pri = self.instance.replication_hook().is_none_or(|h| h.is_leader());
            sync_dm_hadr_replica_states_cache(&self.conn, &ids, is_pri)?;
        }
        Ok(())
    }

    fn acquire_select_logical_locks(&self, sel: &SelectStmt) -> Result<(), SqlError> {
        if self.trancount <= 0 {
            return Ok(());
        }
        let SetExpr::Query(q) = &sel.body else {
            return Ok(());
        };
        let db_now = self.current_db();
        for tref in &q.from {
            let mut factors: Vec<&TableFactor> = vec![&tref.factor];
            for j in &tref.joins {
                factors.push(&j.right);
            }
            for f in factors {
                let TableFactor::Table { name, hints, .. } = f else {
                    continue;
                };
                if is_temp_or_var_obj(name) {
                    continue;
                }
                let has_nolock = hints
                    .iter()
                    .any(|h| h == "NOLOCK" || h == "READUNCOMMITTED");
                if has_nolock || self.isolation_level == IsolationLevel::ReadUncommitted {
                    continue;
                }
                let mode = if hints.iter().any(|h| h == "XLOCK") {
                    Some(LockMode::Exclusive)
                } else if hints.iter().any(|h| h == "UPDLOCK") {
                    Some(LockMode::Update)
                } else if hints.iter().any(|h| h == "HOLDLOCK" || h == "REPEATABLEREAD" || h == "SERIALIZABLE")
                    || matches!(
                        self.isolation_level,
                        IsolationLevel::RepeatableRead | IsolationLevel::Serializable
                    )
                {
                    Some(LockMode::Shared)
                } else {
                    None
                };
                let Some(lock_mode) = mode else {
                    continue;
                };
                let schema = name.schema_name().unwrap_or("dbo");
                let Some(tm) = find_table(&self.conn, schema, name.table_name())? else {
                    continue;
                };
                // Probe matching rowids on filtered single-table SELECT so disjoint rows do not block each other.
                let mut row_locked = false;
                if q.from.len() == 1
                    && tref.joins.is_empty()
                    && let Some(w) = &q.where_clause
                    && let Some(first_col) = tm.columns.first()
                {
                    let rowid_sel = SelectStmt {
                        ctes: sel.ctes.clone(),
                        xml_namespaces: Vec::new(),
                        body: SetExpr::Query(QuerySpec {
                            distinct: false,
                            top: q.top.clone(),
                            projection: vec![SelectItem::Expr {
                                expr: Expr::Ident(first_col.name.clone()),
                                alias: None,
                            }],
                            into: None,
                            from: vec![pockettsql_parser::TableRef {
                                factor: TableFactor::Table {
                                    name: name.clone(),
                                    system_time: None,
                                    tablesample: None,
                                    hints: Vec::new(),
                                    alias: None,
                                },
                                joins: Vec::new(),
                            }],
                            where_clause: Some(w.clone()),
                            group_by: Vec::new(),
                            group_by_sets: None,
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
                    if let Ok(b) = bind_select(&rowid_sel, &self.conn, self)
                        && let Some(from_idx) = b.sql.find(" FROM ")
                    {
                        let probe_sql = format!("SELECT rowid{}", &b.sql[from_idx..]);
                        let sqlite_params: Vec<rusqlite::types::Value> =
                            b.params.iter().map(sql_value_to_sqlite_param).collect();
                        if let Ok(mut st) = self.conn.prepare(&probe_sql)
                            && let Ok(mut rows) =
                                st.query(rusqlite::params_from_iter(sqlite_params.iter()))
                        {
                            while let Ok(Some(r)) = rows.next() {
                                if let Ok(rid) = r.get::<_, i64>(0) {
                                    self.instance.lock_manager.acquire(
                                        self.session_id,
                                        LockKey::row(&db_now, tm.object_id, rid.to_string()),
                                        lock_mode,
                                        self.lock_timeout_ms,
                                    )?;
                                    row_locked = true;
                                }
                            }
                        }
                    }
                }
                if !row_locked {
                    self.instance.lock_manager.acquire(
                        self.session_id,
                        LockKey::table(&db_now, tm.object_id),
                        lock_mode,
                        self.lock_timeout_ms,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn acquire_write_logical_locks_and_check_snapshot(
        &mut self,
        bound: &pockettsql_binder::BoundWrite,
        sqlite_params: &[rusqlite::types::Value],
    ) -> Result<(), SqlError> {
        let Some(oid) = self.current_dml_target_oid else {
            return Ok(());
        };
        let db_now = self.current_db();
        let meta_info: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT name, physical_name FROM __sys_tables WHERE object_id = ?1 LIMIT 1",
                params![oid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        let Some((tname, phys)) = meta_info else {
            return Ok(());
        };

        let mut target_row_keys: Vec<String> = Vec::new();
        if let Some(where_idx) = bound.sql.find(" WHERE ")
            && (bound.sql.starts_with("UPDATE ") || bound.sql.starts_with("DELETE FROM "))
        {
            let where_part = &bound.sql[where_idx..];
            let (rewritten_where, probe_params) = remap_sqlite_numbered_params(where_part, sqlite_params);
            let probe_sql = format!(
                "SELECT rowid FROM {}{}",
                sqlite_table_ref(&phys),
                rewritten_where
            );
            if let Ok(mut st) = self.conn.prepare(&probe_sql)
                && let Ok(mut rows) = st.query(rusqlite::params_from_iter(probe_params.iter()))
            {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(rid) = r.get::<_, i64>(0) {
                        target_row_keys.push(rid.to_string());
                    }
                }
            }
        }
        if target_row_keys.is_empty() {
            target_row_keys.push("__table__".to_string());
        }

        if self.trancount > 0 {
            if self.isolation_level == IsolationLevel::Snapshot
                && let Some(snap_ver) = self.tx_snapshot_ver
            {
                for rk in &target_row_keys {
                    self.instance.snapshot_manager.check_write_conflict(
                        &db_now,
                        oid,
                        rk,
                        snap_ver,
                        &tname,
                    )?;
                }
            }
            for rk in &target_row_keys {
                let lkey = if rk == "__table__" {
                    LockKey::table(&db_now, oid)
                } else {
                    LockKey::row(&db_now, oid, rk.clone())
                };
                self.instance.lock_manager.acquire(
                    self.session_id,
                    lkey,
                    LockMode::Exclusive,
                    self.lock_timeout_ms,
                )?;
                self.tx_touched_rows.push((oid, rk.clone()));
            }
        } else {
            // Track auto-commit modifications for concurrent SNAPSHOT transactions.
            let touched: Vec<(i64, String)> = target_row_keys.into_iter().map(|rk| (oid, rk)).collect();
            self.instance.snapshot_manager.record_commit(&db_now, &touched);
        }
        Ok(())
    }

    fn materialize_tx_to_sqlite(&mut self) -> Result<(), SqlError> {
        if self.tx_sqlite_active {
            return Ok(());
        }
        let ops = std::mem::take(&mut self.tx_staged_ops);
        if let Err(e) = retry_busy_cancellable(&self.cancel_flag, || self.conn.execute_batch("BEGIN IMMEDIATE;")) {
            self.tx_staged_ops = ops;
            return Err(self.map_sqlite_err(e));
        }
        self.tx_sqlite_active = true;
        for op in ops {
            match op {
                StagedTxOp::Savepoint(name) => {
                    let escaped = name.replace('"', "\"\"");
                    self.conn
                        .execute_batch(&format!("SAVEPOINT \"{escaped}\""))
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
                StagedTxOp::Write(w) => {
                    self.conn
                        .execute_batch("SAVEPOINT __stage_step")
                        .map_err(|e| self.map_sqlite_err(e))?;
                    let res = retry_busy_cancellable(&self.cancel_flag, || {
                        self.conn
                            .execute(&w.bound.sql, rusqlite::params_from_iter(w.params.iter()))
                    });
                    match res {
                        Ok(_) => {
                            let _ = self.conn.execute_batch("RELEASE SAVEPOINT __stage_step");
                        }
                        Err(e) => {
                            let _ = self
                                .conn
                                .execute_batch("ROLLBACK TO SAVEPOINT __stage_step; RELEASE SAVEPOINT __stage_step");
                            return Err(self.map_sqlite_err_for_write(e, &w.bound));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn can_stage_tx_write(&self, bound: &pockettsql_binder::BoundWrite) -> Option<(i64, String)> {
        if self.trancount <= 0
            || self.tx_sqlite_active
            || self.trigger_depth > 0
            || !bound.output_columns.is_empty()
            || bound.track_identity
            || bound.sql.contains(" RETURNING ")
            || !self.attached_dbs.borrow().is_empty()
            || bound.sql.contains("\"__temp_")
            || bound.sql.contains("\"#")
            || bound.sql.contains("\"__db_")
        {
            return None;
        }
        let oid = self.current_dml_target_oid?;
        let phys: String = self
            .conn
            .query_row(
                "SELECT physical_name FROM __sys_tables WHERE object_id = ?1 LIMIT 1",
                params![oid],
                |r| r.get(0),
            )
            .ok()?;
        if phys.contains("__temp_") {
            return None;
        }
        if !find_triggers_for_table(&self.conn, oid).ok()?.is_empty() {
            return None;
        }
        let has_sqlite_trig: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND tbl_name = ?1 LIMIT 1",
                params![&phys],
                |_| Ok(true),
            )
            .unwrap_or(false);
        if has_sqlite_trig {
            return None;
        }
        let has_fk = {
            let mut st = self
                .conn
                .prepare(&format!("PRAGMA foreign_key_list({})", sqlite_ident(&phys)))
                .ok()?;
            st.query([]).ok()?.next().ok()?.is_some()
        };
        if has_fk || contains_subquery_select(&bound.sql) {
            return None;
        }
        let is_insert = bound.sql.starts_with("INSERT INTO ");
        let is_update = bound.sql.starts_with("UPDATE ");
        let is_delete = bound.sql.starts_with("DELETE FROM ");
        if !is_insert && !is_update && !is_delete {
            return None;
        }
        if is_insert
            && (find_top_level_keyword_outside_quotes(&bound.sql, " VALUES ").is_none()
                || find_top_level_keyword_outside_quotes(&bound.sql, " ON CONFLICT ").is_some()
                || bound.sql.starts_with("INSERT OR "))
        {
            return None;
        }
        if is_update && find_top_level_keyword_outside_quotes(&bound.sql, " FROM ").is_some() {
            return None;
        }
        // If this same transaction already staged writes against the same table and this
        // write is an UPDATE/DELETE, materialize first so predicates observe uncommitted rows.
        if (is_update || is_delete)
            && self
                .tx_staged_ops
                .iter()
                .any(|op| matches!(op, StagedTxOp::Write(w) if w.target_oid == oid))
        {
            return None;
        }
        Some((oid, phys))
    }

    fn try_count_staged_affected(
        &self,
        phys: &str,
        bound: &pockettsql_binder::BoundWrite,
        sqlite_params: &[rusqlite::types::Value],
    ) -> Result<usize, SqlError> {
        if bound.sql.starts_with("INSERT INTO ") {
            if let Some(v_idx) = find_top_level_keyword_outside_quotes(&bound.sql, " VALUES ") {
                return Ok(count_insert_values_tuples(&bound.sql[v_idx + 8..]));
            }
            return Ok(1);
        }
        if let Some(where_idx) = find_top_level_keyword_outside_quotes(&bound.sql, " WHERE ") {
            let where_part = &bound.sql[where_idx..];
            let (rewritten_where, probe_params) =
                remap_sqlite_numbered_params(where_part, sqlite_params);
            let count_sql = format!(
                "SELECT COUNT(*) FROM {}{}",
                sqlite_table_ref(phys),
                rewritten_where
            );
            let cnt: i64 = self
                .conn
                .query_row(
                    &count_sql,
                    rusqlite::params_from_iter(probe_params.iter()),
                    |r| r.get(0),
                )
                .map_err(|e| self.map_sqlite_err(e))?;
            Ok(cnt.max(0) as usize)
        } else {
            let count_sql = format!("SELECT COUNT(*) FROM {}", sqlite_table_ref(phys));
            let cnt: i64 = self
                .conn
                .query_row(&count_sql, [], |r| r.get(0))
                .map_err(|e| self.map_sqlite_err(e))?;
            Ok(cnt.max(0) as usize)
        }
    }
}

fn find_top_level_keyword_outside_quotes(sql: &str, kw_upper: &str) -> Option<usize> {
    let bytes = sql.as_bytes();
    let kw_bytes = kw_upper.as_bytes();
    if bytes.len() < kw_bytes.len() {
        return None;
    }
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => {
                in_single = true;
                i += 1;
                continue;
            }
            b'"' => {
                in_double = true;
                i += 1;
                continue;
            }
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ => {}
        }
        if depth == 0
            && i + kw_bytes.len() <= bytes.len()
            && sql[i..i + kw_bytes.len()].eq_ignore_ascii_case(kw_upper)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn contains_subquery_select(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = true;
            i += 1;
            continue;
        }
        if i + 6 <= bytes.len() && sql[i..i + 6].eq_ignore_ascii_case("SELECT") {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let next_ok = i + 6 == bytes.len() || !bytes[i + 6].is_ascii_alphanumeric();
            if prev_ok && next_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn count_insert_values_tuples(values_tail: &str) -> usize {
    let bytes = values_tail.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0i32;
    let mut tuples = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'(' => {
                if depth == 0 {
                    tuples += 1;
                }
                depth += 1;
            }
            b')' => depth = (depth - 1).max(0),
            b';' if depth == 0 => break,
            _ => {}
        }
        i += 1;
    }
    tuples.max(1)
}

impl Session {
    fn explain_sqlite_plan(&self, sqlite_sql: &str) -> Vec<String> {
        let eqp_sql = format!("EXPLAIN QUERY PLAN {sqlite_sql}");
        let mut details = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(&eqp_sql)
            && let Ok(mut rows) = stmt.query([])
        {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(d) = r.get::<_, String>(3) {
                    details.push(d);
                }
            }
        }
        if details.is_empty() {
            details.push("CONSTANT ROW".to_string());
        }
        details
    }

    fn format_showplan_xml(&self, stmt_text: &str, details: &[String]) -> String {
        let escaped_stmt = xml_escape_attr(stmt_text);
        let mut ops_xml = String::new();
        for (idx, detail) in details.iter().enumerate() {
            let phys_op = if detail.contains("USING INDEX") || detail.contains("USING COVERING INDEX") {
                "Index Seek"
            } else if detail.starts_with("SEARCH") {
                "Clustered Index Seek"
            } else if detail.starts_with("SCAN") {
                "Table Scan"
            } else if detail.contains("TEMP B-TREE") {
                "Sort"
            } else {
                "Compute Scalar"
            };
            let escaped_detail = xml_escape_attr(detail);
            ops_xml.push_str(&format!(
                "<RelOp NodeId=\"{idx}\" PhysicalOp=\"{phys_op}\" LogicalOp=\"{phys_op}\" EstimateRows=\"1\" Parallel=\"0\" EstimatedTotalSubtreeCost=\"0.001\" TableCardinality=\"1\"><OutputList/><Warnings><PlanAffectingConvert Expression=\"{escaped_detail}\"/></Warnings></RelOp>"
            ));
        }
        format!(
            "<ShowPlanXML xmlns=\"http://schemas.microsoft.com/sqlserver/2004/07/showplan\" Version=\"1.5\" Build=\"16.0.1000.6\"><BatchSequence><Batch><Statements><StmtSimple StatementText=\"{escaped_stmt}\" StatementId=\"1\" StatementCompId=\"1\" StatementType=\"SELECT\"><QueryPlan CachedPlanSize=\"16\" CompileTime=\"1\" CompileCPU=\"1\">{ops_xml}</QueryPlan></StmtSimple></Statements></Batch></BatchSequence></ShowPlanXML>"
        )
    }

    fn build_showplan_all_rows(stmt_text: &str, details: &[String]) -> ResultSet {
        let cols = vec![
            ColumnMeta::new("StmtText", SqlType::NVarChar(None), true, false),
            ColumnMeta::new("StmtId", SqlType::Int, false, false),
            ColumnMeta::new("NodeId", SqlType::Int, false, false),
            ColumnMeta::new("Parent", SqlType::Int, false, false),
            ColumnMeta::new("PhysicalOp", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("LogicalOp", SqlType::NVarChar(Some(128)), true, false),
            ColumnMeta::new("Argument", SqlType::NVarChar(None), true, false),
            ColumnMeta::new("DefinedValues", SqlType::NVarChar(None), true, false),
            ColumnMeta::new("EstimateRows", SqlType::Float, false, false),
            ColumnMeta::new("EstimateIO", SqlType::Float, false, false),
            ColumnMeta::new("EstimateCPU", SqlType::Float, false, false),
            ColumnMeta::new("AvgRowSize", SqlType::Int, false, false),
            ColumnMeta::new("TotalSubtreeCost", SqlType::Float, false, false),
            ColumnMeta::new("OutputList", SqlType::NVarChar(None), true, false),
            ColumnMeta::new("Warnings", SqlType::NVarChar(None), true, false),
            ColumnMeta::new("Type", SqlType::NVarChar(Some(128)), false, false),
            ColumnMeta::new("Parallel", SqlType::Bit, false, false),
            ColumnMeta::new("EstimateExecutions", SqlType::Float, false, false),
        ];
        let mut rows = vec![vec![
            SqlValue::String(stmt_text.to_string()),
            SqlValue::Int(1),
            SqlValue::Int(1),
            SqlValue::Int(0),
            SqlValue::Null,
            SqlValue::Null,
            SqlValue::Null,
            SqlValue::Null,
            SqlValue::Float(1.0),
            SqlValue::Float(0.0),
            SqlValue::Float(0.0001),
            SqlValue::Int(32),
            SqlValue::Float(0.001),
            SqlValue::Null,
            SqlValue::Null,
            SqlValue::String("SELECT".into()),
            SqlValue::Bit(false),
            SqlValue::Float(1.0),
        ]];
        for (idx, d) in details.iter().enumerate() {
            rows.push(vec![
                SqlValue::String(format!("  |--{d}")),
                SqlValue::Int(1),
                SqlValue::Int((idx + 2) as i32),
                SqlValue::Int(1),
                SqlValue::String("PlanNode".into()),
                SqlValue::String(d.clone()),
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::Float(1.0),
                SqlValue::Float(0.003125),
                SqlValue::Float(0.0001581),
                SqlValue::Int(32),
                SqlValue::Float(0.0032831),
                SqlValue::Null,
                SqlValue::Null,
                SqlValue::String("PLAN_ROW".into()),
                SqlValue::Bit(false),
                SqlValue::Float(1.0),
            ]);
        }
        ResultSet { columns: cols, rows }
    }

    fn emit_planner_showplan(
        &mut self,
        sel: &SelectStmt,
        plan: &pockettsql_planner::PhysicalPlan,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        let stmt_summary = format!("SELECT /*+ CBO */ FROM {}", first_select_table_name(sel));
        if self.showplan_xml {
            let xml = pockettsql_planner::format_plan_xml(&stmt_summary, plan);
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![ColumnMeta::new(
                    "Microsoft SQL Server 2005 XML Showplan",
                    SqlType::NVarChar(None),
                    true,
                    false,
                )],
                rows: vec![vec![SqlValue::String(xml)]],
            }));
            self.rowcount = 1;
        } else if self.showplan_all {
            let lines = pockettsql_planner::format_plan_text(&stmt_summary, plan);
            let rs = Self::build_showplan_all_rows(&stmt_summary, &lines);
            self.rowcount = rs.rows.len() as i32;
            outputs.push(ExecOutput::ResultSet(rs));
        } else {
            let lines = pockettsql_planner::format_plan_text(&stmt_summary, plan);
            let rows: Vec<Vec<SqlValue>> =
                lines.into_iter().map(|s| vec![SqlValue::String(s)]).collect();
            self.rowcount = rows.len() as i32;
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![ColumnMeta::new("StmtText", SqlType::NVarChar(None), true, false)],
                rows,
            }));
        }
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count: self.rowcount as u64,
                is_select: true,
            });
        }
        Ok(FlowSignal::None)
    }

    fn emit_showplan(
        &mut self,
        sqlite_sql: &str,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        let details = self.explain_sqlite_plan(sqlite_sql);
        if self.showplan_xml {
            let xml = self.format_showplan_xml(sqlite_sql, &details);
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![ColumnMeta::new(
                    "Microsoft SQL Server 2005 XML Showplan",
                    SqlType::NVarChar(None),
                    true,
                    false,
                )],
                rows: vec![vec![SqlValue::String(xml)]],
            }));
            self.rowcount = 1;
        } else if self.showplan_all {
            let rs = Self::build_showplan_all_rows(sqlite_sql, &details);
            self.rowcount = rs.rows.len() as i32;
            outputs.push(ExecOutput::ResultSet(rs));
        } else {
            let mut rows = vec![vec![SqlValue::String(sqlite_sql.to_string())]];
            for d in details {
                rows.push(vec![SqlValue::String(format!("  |--{d}"))]);
            }
            self.rowcount = rows.len() as i32;
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: vec![ColumnMeta::new("StmtText", SqlType::NVarChar(None), true, false)],
                rows,
            }));
        }
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count: self.rowcount as u64,
                is_select: true,
            });
        }
        Ok(FlowSignal::None)
    }

    fn emit_stats_io(&self, table: &str, rows: u64, outputs: &mut Vec<ExecOutput>) {
        let logical_reads = (rows.max(1)).div_ceil(8);
        outputs.push(ExecOutput::Message(format!(
            "Table '{table}'. Scan count 1, logical reads {logical_reads}, physical reads 0, page server reads 0, read-ahead reads 0, lob logical reads 0, lob physical reads 0, lob page server reads 0, lob read-ahead reads 0."
        )));
    }

    fn flush_query_store_for_current_db(&mut self) -> Result<(), SqlError> {
        let db = self.current_db();
        let dirty = self.instance.take_dirty_query_store_entries(&db);
        if dirty.is_empty() {
            return Ok(());
        }
        let own_tx = self.trancount == 0 && !self.tx_sqlite_active;
        if own_tx {
            let _ = retry_busy(|| self.conn.execute_batch("BEGIN IMMEDIATE;"));
        }
        for (sql, count_exec, total_us, last_us, last_ms) in dirty {
            let trimmed = sql.trim();
            if trimmed.is_empty() {
                continue;
            }
            let now = chrono::DateTime::from_timestamp_millis(last_ms as i64)
                .map(|dt| dt.naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string())
                .unwrap_or_else(|| {
                    chrono::Utc::now()
                        .naive_utc()
                        .format("%Y-%m-%d %H:%M:%S%.3f")
                        .to_string()
                });
            let _ = self.conn.prepare_cached(
                "INSERT OR IGNORE INTO __sys_query_store_query_text (query_sql_text) VALUES (?1)",
            ).and_then(|mut s| s.execute(params![trimmed]));
            let Ok(text_id) = self.conn.prepare_cached(
                "SELECT query_text_id FROM __sys_query_store_query_text WHERE query_sql_text = ?1",
            ).and_then(|mut s| s.query_row(params![trimmed], |r| r.get::<_, i64>(0))) else {
                continue;
            };
            let qid_opt: Option<i64> = self
                .conn
                .prepare_cached("SELECT query_id FROM __sys_query_store_query WHERE query_text_id = ?1 LIMIT 1")
                .and_then(|mut s| s.query_row(params![text_id], |r| r.get(0)).optional())
                .ok()
                .flatten();
            let query_id = match qid_opt {
                Some(id) => {
                    let _ = self.conn.execute(
                        "UPDATE __sys_query_store_query SET last_execution_time = ?1 WHERE query_id = ?2",
                        params![now, id],
                    );
                    id
                }
                None => {
                    if self.conn.execute(
                        "INSERT INTO __sys_query_store_query (query_text_id, object_id, count_compiles, last_execution_time) VALUES (?1, 0, 1, ?2)",
                        params![text_id, now],
                    ).is_err() {
                        continue;
                    }
                    self.conn.last_insert_rowid()
                }
            };
            let pid_opt: Option<i64> = self
                .conn
                .prepare_cached("SELECT plan_id FROM __sys_query_store_plan WHERE query_id = ?1 LIMIT 1")
                .and_then(|mut s| s.query_row(params![query_id], |r| r.get(0)).optional())
                .ok()
                .flatten();
            let plan_id = match pid_opt {
                Some(pid) => {
                    let _ = self.conn.execute(
                        "UPDATE __sys_query_store_plan SET last_execution_time = ?1 WHERE plan_id = ?2",
                        params![now, pid],
                    );
                    pid
                }
                None => {
                    let bound_sql = self.parse_cached(&sql).ok().and_then(|entry| {
                        let st = entry
                            .batches
                            .iter()
                            .flat_map(|b| b.statements.iter())
                            .find(|s| {
                                matches!(
                                    s,
                                    Stmt::Select(_) | Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_)
                                )
                            })?;
                        match st {
                            Stmt::Select(s) => bind_select(s, &self.conn, self).map(|b| b.sql).ok(),
                            Stmt::Insert(i) => bind_insert(i, &self.conn, self).map(|b| b.sql).ok(),
                            Stmt::Update(u) => bind_update(u, &self.conn, self).map(|b| b.sql).ok(),
                            Stmt::Delete(d) => bind_delete(d, &self.conn, self).map(|b| b.sql).ok(),
                            _ => None,
                        }
                    });
                    let plan_xml = match bound_sql.as_deref() {
                        Some(bsql) => {
                            let details = self.explain_sqlite_plan(bsql);
                            self.format_showplan_xml(&sql, &details)
                        }
                        None => self.format_showplan_xml(&sql, &[String::from("PLAN CACHED")]),
                    };
                    if self.conn.execute(
                        "INSERT INTO __sys_query_store_plan (query_id, query_plan, is_forced_plan, last_execution_time) VALUES (?1, ?2, 0, ?3)",
                        params![query_id, plan_xml, now],
                    ).is_err() {
                        continue;
                    }
                    self.conn.last_insert_rowid()
                }
            };
            let avg_d = if count_exec > 0 {
                (total_us as f64) / (count_exec as f64)
            } else {
                last_us as f64
            };
            let last_d = last_us as f64;
            let reads = 1.0_f64;
            let cur_rs: Option<i64> = self
                .conn
                .prepare_cached("SELECT runtime_stats_id FROM __sys_query_store_runtime_stats WHERE plan_id = ?1 LIMIT 1")
                .and_then(|mut s| s.query_row(params![plan_id], |r| r.get(0)).optional())
                .ok()
                .flatten();
            if let Some(rs_id) = cur_rs {
                let _ = self.conn.execute(
                    "UPDATE __sys_query_store_runtime_stats SET count_executions = ?1, avg_duration = ?2, last_duration = ?3, avg_logical_io_reads = ?4, last_execution_time = ?5 WHERE runtime_stats_id = ?6",
                    params![count_exec as i64, avg_d, last_d, reads, now, rs_id],
                );
            } else {
                let _ = self.conn.execute(
                    "INSERT INTO __sys_query_store_runtime_stats (plan_id, count_executions, avg_duration, last_duration, avg_logical_io_reads, last_execution_time) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![plan_id, count_exec as i64, avg_d, last_d, reads, now],
                );
            }
        }
        if own_tx {
            let _ = retry_busy(|| self.conn.execute_batch("COMMIT;"));
        }
        Ok(())
    }
}

fn factor_has_4part_table(tf: &TableFactor) -> bool {
    match tf {
        TableFactor::Table { name, .. } => name.parts.len() == 4,
        TableFactor::TableFunction { name, .. } => {
            name.parts.len() == 1
                && (name.table_name().eq_ignore_ascii_case("OPENQUERY")
                    || name.table_name().eq_ignore_ascii_case("OPENROWSET"))
        }
        TableFactor::Derived { query, .. } => select_has_4part_table(query),
        _ => false,
    }
}

fn set_expr_has_4part_table(se: &SetExpr) -> bool {
    match se {
        SetExpr::Query(q) => q.from.iter().any(|tr| {
            factor_has_4part_table(&tr.factor)
                || tr.joins.iter().any(|j| factor_has_4part_table(&j.right))
        }),
        SetExpr::SetOp { left, right, .. } => {
            set_expr_has_4part_table(left) || set_expr_has_4part_table(right)
        }
        SetExpr::Parenthesized(inner) => select_has_4part_table(inner),
    }
}

fn select_has_4part_table(sel: &SelectStmt) -> bool {
    sel.ctes.iter().any(|c| select_has_4part_table(&c.query))
        || set_expr_has_4part_table(&sel.body)
}

fn first_select_table_name(sel: &SelectStmt) -> &str {
    if let SetExpr::Query(q) = &sel.body
        && let Some(tr) = q.from.first()
        && let TableFactor::Table { name, .. } = &tr.factor
    {
        return name.table_name();
    }
    "Worktable"
}

fn xml_escape_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn format_raiserror_message(template: &str, args: &[SqlValue]) -> String {
    if args.is_empty() {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len());
    let chars: Vec<char> = template.chars().collect();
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
            while j < chars.len() && (chars[j].is_ascii_digit() || matches!(chars[j], '-' | '+' | '.' | '*' | 'l' | 'I')) {
                j += 1;
            }
            if j < chars.len() && matches!(chars[j], 'd' | 'i' | 'u' | 'o' | 'x' | 'X' | 's' | 'S') {
                if let Some(val) = args.get(arg_idx) {
                    out.push_str(&val.to_display_string());
                    arg_idx += 1;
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

fn remap_sqlite_numbered_params(
    sql_frag: &str,
    all_params: &[rusqlite::types::Value],
) -> (String, Vec<rusqlite::types::Value>) {
    let bytes = sql_frag.as_bytes();
    let mut out = String::with_capacity(sql_frag.len());
    let mut mapped = Vec::new();
    let mut idx_map: HashMap<usize, usize> = HashMap::new();
    let mut i = 0usize;
    let mut in_single = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            in_single = !in_single;
            out.push('\'');
            i += 1;
            continue;
        }
        if !in_single && b == b'?' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > start
                && let Ok(orig_idx) = sql_frag[start..end].parse::<usize>()
                && orig_idx >= 1
                && orig_idx <= all_params.len()
            {
                let new_idx = *idx_map.entry(orig_idx).or_insert_with(|| {
                    mapped.push(all_params[orig_idx - 1].clone());
                    mapped.len()
                });
                out.push('?');
                out.push_str(&new_idx.to_string());
                i = end;
                continue;
            }
        }
        out.push(b as char);
        i += 1;
    }
    (out, mapped)
}

pub(crate) fn find_param<'a>(params: &'a [RpcParam], name: &str, pos: usize) -> Option<&'a RpcParam> {
    params
        .iter()
        .find(|p| {
            p.name
                .as_deref()
                .map(|n| n.trim_start_matches('@').eq_ignore_ascii_case(name))
                .unwrap_or(false)
        })
        .or_else(|| params.get(pos).filter(|p| p.name.is_none()))
}

pub(crate) fn coerce_value(val: SqlValue, target: &SqlType) -> Result<SqlValue, SqlError> {
    if val.is_null() {
        return Ok(SqlValue::Null);
    }
    match target {
        SqlType::Bit => Ok(SqlValue::Bit(val.as_bool()?.unwrap_or(false))),
        SqlType::TinyInt => {
            let v = val.as_i64()?.unwrap_or(0);
            u8::try_from(v).map(SqlValue::TinyInt).map_err(|_| {
                SqlError::new(220, 16, 2, "Arithmetic overflow error for data type tinyint.")
            })
        }
        SqlType::SmallInt => {
            let v = val.as_i64()?.unwrap_or(0);
            i16::try_from(v).map(SqlValue::SmallInt).map_err(|_| {
                SqlError::new(220, 16, 2, "Arithmetic overflow error for data type smallint.")
            })
        }
        SqlType::Int => {
            let v = val.as_i64()?.unwrap_or(0);
            i32::try_from(v).map(SqlValue::Int).map_err(|_| {
                SqlError::new(220, 16, 2, "Arithmetic overflow error for data type int.")
            })
        }
        SqlType::BigInt => Ok(SqlValue::BigInt(val.as_i64()?.unwrap_or(0))),
        SqlType::Decimal { scale, .. } => match val {
            SqlValue::Decimal(d) => Ok(SqlValue::Decimal(d.rescale(*scale)?)),
            SqlValue::Int(i) => Ok(SqlValue::Decimal(SqlDecimal::from_i64(i as i64).rescale(*scale)?)),
            SqlValue::BigInt(i) => Ok(SqlValue::Decimal(SqlDecimal::from_i64(i).rescale(*scale)?)),
            SqlValue::String(s) => Ok(SqlValue::Decimal(SqlDecimal::parse(&s)?.rescale(*scale)?)),
            other => Ok(SqlValue::Decimal(
                SqlDecimal::parse(&other.to_display_string())?.rescale(*scale)?,
            )),
        },
        SqlType::Money | SqlType::SmallMoney => {
            let is_sm = matches!(target, SqlType::SmallMoney);
            let dec = match val {
                SqlValue::Decimal(d) => d.rescale(4)?,
                SqlValue::Int(i) => SqlDecimal::from_i64(i as i64).rescale(4)?,
                SqlValue::BigInt(i) => SqlDecimal::from_i64(i).rescale(4)?,
                SqlValue::String(s) => SqlDecimal::parse_money(&s, is_sm)?,
                other => SqlDecimal::parse_money(&other.to_display_string(), is_sm)?,
            };
            if is_sm && (dec.unscaled < i32::MIN as i128 || dec.unscaled > i32::MAX as i128) {
                return Err(SqlError::new(
                    8115,
                    16,
                    8,
                    "Arithmetic overflow error converting expression to data type smallmoney.",
                ));
            }
            Ok(SqlValue::Decimal(dec))
        }
        SqlType::Float => match val {
            SqlValue::Float(f) => Ok(SqlValue::Float(f)),
            SqlValue::Real(f) => Ok(SqlValue::Float(f as f64)),
            SqlValue::TinyInt(i) => Ok(SqlValue::Float(i as f64)),
            SqlValue::SmallInt(i) => Ok(SqlValue::Float(i as f64)),
            SqlValue::Int(i) => Ok(SqlValue::Float(i as f64)),
            SqlValue::BigInt(i) => Ok(SqlValue::Float(i as f64)),
            SqlValue::Bit(b) => Ok(SqlValue::Float(if b { 1.0 } else { 0.0 })),
            SqlValue::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(SqlValue::Float(0.0))
                } else {
                    Ok(SqlValue::Float(
                        t.parse::<f64>()
                            .map_err(|_| SqlError::conversion_failed(&s, "float"))?,
                    ))
                }
            }
            other => Ok(SqlValue::Float(
                other
                    .to_display_string()
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| SqlError::conversion_failed(&other.to_display_string(), "float"))?,
            )),
        },
        SqlType::Real => match val {
            SqlValue::Real(f) => Ok(SqlValue::Real(f)),
            SqlValue::Float(f) => Ok(SqlValue::Real(f as f32)),
            other => {
                let f = match coerce_value(other, &SqlType::Float)? {
                    SqlValue::Float(f) => f as f32,
                    _ => 0.0,
                };
                Ok(SqlValue::Real(f))
            }
        },
        SqlType::Date => match val {
            SqlValue::Date(d) => Ok(SqlValue::Date(d)),
            SqlValue::DateTime2(dt) => Ok(SqlValue::Date(dt.date())),
            SqlValue::DateTimeOffset { dt, .. } => Ok(SqlValue::Date(dt.date())),
            SqlValue::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(SqlValue::Date(
                        chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
                    ))
                } else {
                    pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                        .map(|(dt, _)| SqlValue::Date(dt.date()))
                        .ok_or_else(|| SqlError::conversion_failed(&s, "date"))
                }
            }
            other => Ok(other),
        },
        SqlType::DateTime => match val {
            SqlValue::DateTime2(dt) => pockettsql_catalog::functions::round_sql_datetime(dt)
                .map(SqlValue::DateTime2)
                .map_err(|msg| {
                    SqlError::new(
                        242,
                        16,
                        3,
                        msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                    )
                }),
            SqlValue::Date(d) => pockettsql_catalog::functions::round_sql_datetime(
                d.and_hms_opt(0, 0, 0).unwrap(),
            )
            .map(SqlValue::DateTime2)
            .map_err(|msg| {
                SqlError::new(
                    242,
                    16,
                    3,
                    msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                )
            }),
            SqlValue::DateTimeOffset { dt, .. } => {
                pockettsql_catalog::functions::round_sql_datetime(dt)
                    .map(SqlValue::DateTime2)
                    .map_err(|msg| {
                        SqlError::new(
                            242,
                            16,
                            3,
                            msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                        )
                    })
            }
            SqlValue::String(s) => {
                let t = s.trim();
                let dt = if t.is_empty() {
                    chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap()
                } else {
                    pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                        .map(|(dt, _)| dt)
                        .ok_or_else(|| SqlError::conversion_failed(&s, "datetime"))?
                };
                pockettsql_catalog::functions::round_sql_datetime(dt)
                    .map(SqlValue::DateTime2)
                    .map_err(|msg| {
                        SqlError::new(
                            242,
                            16,
                            3,
                            msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                        )
                    })
            }
            other => Ok(other),
        },
        SqlType::SmallDateTime => match val {
            SqlValue::DateTime2(dt) => pockettsql_catalog::functions::round_smalldatetime(dt)
                .map(SqlValue::DateTime2)
                .map_err(|msg| {
                    SqlError::new(
                        242,
                        16,
                        3,
                        msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                    )
                }),
            SqlValue::Date(d) => pockettsql_catalog::functions::round_smalldatetime(
                d.and_hms_opt(0, 0, 0).unwrap(),
            )
            .map(SqlValue::DateTime2)
            .map_err(|msg| {
                SqlError::new(
                    242,
                    16,
                    3,
                    msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                )
            }),
            SqlValue::DateTimeOffset { dt, .. } => {
                pockettsql_catalog::functions::round_smalldatetime(dt)
                    .map(SqlValue::DateTime2)
                    .map_err(|msg| {
                        SqlError::new(
                            242,
                            16,
                            3,
                            msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                        )
                    })
            }
            SqlValue::String(s) => {
                let t = s.trim();
                let dt = if t.is_empty() {
                    chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                        .unwrap()
                        .and_hms_opt(0, 0, 0)
                        .unwrap()
                } else {
                    pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                        .map(|(dt, _)| dt)
                        .ok_or_else(|| SqlError::conversion_failed(&s, "smalldatetime"))?
                };
                pockettsql_catalog::functions::round_smalldatetime(dt)
                    .map(SqlValue::DateTime2)
                    .map_err(|msg| {
                        SqlError::new(
                            242,
                            16,
                            3,
                            msg.split_once(':').map(|x| x.1).unwrap_or(msg),
                        )
                    })
            }
            other => Ok(other),
        },
        SqlType::DateTime2(scale) => {
            use chrono::Datelike;
            let sc = u32::from(*scale);
            match val {
                SqlValue::DateTime2(dt) => {
                    if !(1..=9999).contains(&dt.date().year()) {
                        return Err(SqlError::conversion_failed("datetime2", "datetime2"));
                    }
                    Ok(SqlValue::DateTime2(pockettsql_catalog::tz::round_dt_to_scale(
                        dt, sc,
                    )))
                }
                SqlValue::Date(d) => Ok(SqlValue::DateTime2(d.and_hms_opt(0, 0, 0).unwrap())),
                SqlValue::DateTimeOffset { dt, .. } => {
                    if !(1..=9999).contains(&dt.date().year()) {
                        return Err(SqlError::conversion_failed("datetime2", "datetime2"));
                    }
                    Ok(SqlValue::DateTime2(pockettsql_catalog::tz::round_dt_to_scale(
                        dt, sc,
                    )))
                }
                SqlValue::String(s) => {
                    let t = s.trim();
                    if t.is_empty() {
                        Ok(SqlValue::DateTime2(
                            chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                                .unwrap()
                                .and_hms_opt(0, 0, 0)
                                .unwrap(),
                        ))
                    } else {
                        let (dt, _) = pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                            .ok_or_else(|| SqlError::conversion_failed(&s, "datetime2"))?;
                        if !(1..=9999).contains(&dt.date().year()) {
                            return Err(SqlError::conversion_failed(&s, "datetime2"));
                        }
                        Ok(SqlValue::DateTime2(pockettsql_catalog::tz::round_dt_to_scale(
                            dt, sc,
                        )))
                    }
                }
                other => Ok(other),
            }
        }
        SqlType::DateTimeOffset(scale) => {
            use chrono::Datelike;
            let sc = u32::from(*scale);
            match val {
                SqlValue::DateTimeOffset { dt, offset_minutes } => {
                    if !(1..=9999).contains(&dt.date().year()) {
                        return Err(SqlError::conversion_failed("datetimeoffset", "datetimeoffset"));
                    }
                    Ok(SqlValue::DateTimeOffset {
                        dt: pockettsql_catalog::tz::round_dt_to_scale(dt, sc),
                        offset_minutes,
                    })
                }
                SqlValue::Date(d) => Ok(SqlValue::DateTimeOffset {
                    dt: d.and_hms_opt(0, 0, 0).unwrap(),
                    offset_minutes: 0,
                }),
                SqlValue::DateTime2(dt) => Ok(SqlValue::DateTimeOffset {
                    dt: pockettsql_catalog::tz::round_dt_to_scale(dt, sc),
                    offset_minutes: 0,
                }),
                SqlValue::String(s) => {
                    let t = s.trim();
                    if t.is_empty() {
                        Ok(SqlValue::DateTimeOffset {
                            dt: chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                                .unwrap()
                                .and_hms_opt(0, 0, 0)
                                .unwrap(),
                            offset_minutes: 0,
                        })
                    } else {
                        let (dt, offset_minutes) =
                            pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                                .ok_or_else(|| SqlError::conversion_failed(&s, "datetimeoffset"))?;
                        if !(1..=9999).contains(&dt.date().year()) {
                            return Err(SqlError::conversion_failed(&s, "datetimeoffset"));
                        }
                        Ok(SqlValue::DateTimeOffset {
                            dt: pockettsql_catalog::tz::round_dt_to_scale(dt, sc),
                            offset_minutes,
                        })
                    }
                }
                other => Ok(other),
            }
        }
        SqlType::UniqueIdentifier => match val {
            SqlValue::Guid(g) => Ok(SqlValue::Guid(g)),
            SqlValue::String(s) => pockettsql_types::parse_guid_str(&s).map(SqlValue::Guid),
            SqlValue::Binary(b) if b.len() == 16 => {
                let mut arr = [0u8; 16];
                arr.copy_from_slice(&b);
                Ok(SqlValue::Guid(arr))
            }
            other => Ok(other),
        },
        SqlType::Char(_)
        | SqlType::VarChar(_)
        | SqlType::NChar(_)
        | SqlType::NVarChar(_)
        | SqlType::Xml
        | SqlType::HierarchyId
        | SqlType::Geometry
        | SqlType::Geography
        | SqlType::Json
        | SqlType::Vector(_) => Ok(SqlValue::String(val.to_display_string())),
        SqlType::SqlVariant => match val {
            v @ SqlValue::Variant { .. } => Ok(v),
            other => Ok(SqlValue::Variant {
                base_type: Box::new(other.default_type()),
                value: Box::new(other),
            }),
        },
        _ => Ok(val),
    }
}

fn apply_assign_op(
    op: AssignOp,
    cur: SqlValue,
    rhs: SqlValue,
    ty: &SqlType,
) -> Result<SqlValue, SqlError> {
    if matches!(op, AssignOp::Assign) {
        return Ok(rhs);
    }
    if cur.is_null() || rhs.is_null() {
        return Ok(SqlValue::Null);
    }
    if ty.is_string()
        && matches!(op, AssignOp::AddAssign) {
            return Ok(SqlValue::String(format!(
                "{}{}",
                cur.to_display_string(),
                rhs.to_display_string()
            )));
        }
    if let (SqlValue::Decimal(a), SqlValue::Decimal(b)) = (&cur, &rhs) {
        let res = match op {
            AssignOp::AddAssign => a.checked_add(*b)?,
            AssignOp::SubAssign => a.checked_sub(*b)?,
            AssignOp::MulAssign => a.checked_mul(*b)?,
            AssignOp::DivAssign => a.checked_div(*b)?,
            _ => *b,
        };
        return Ok(SqlValue::Decimal(res));
    }
    let a = cur.as_i64()?.unwrap_or(0);
    let b = rhs.as_i64()?.unwrap_or(0);
    let out = match op {
        AssignOp::AddAssign => a.wrapping_add(b),
        AssignOp::SubAssign => a.wrapping_sub(b),
        AssignOp::MulAssign => a.wrapping_mul(b),
        AssignOp::DivAssign => {
            if b == 0 {
                return Err(SqlError::divide_by_zero());
            }
            a / b
        }
        AssignOp::ModAssign => {
            if b == 0 {
                return Err(SqlError::divide_by_zero());
            }
            a % b
        }
        AssignOp::Assign => b,
    };
    coerce_value(SqlValue::BigInt(out), ty)
}

fn build_update_output_row(
    out: &pockettsql_parser::OutputClause,
    cols: &[pockettsql_catalog::ColumnCatalogMeta],
    old_row: &[SqlValue],
    new_row: &[SqlValue],
) -> Vec<SqlValue> {
    let mut row = Vec::new();
    for item in &out.items {
        match item {
            pockettsql_parser::SelectItem::Wildcard => {
                row.extend(new_row.iter().cloned());
            }
            pockettsql_parser::SelectItem::QualifiedWildcard(q) => {
                if q.table_name().eq_ignore_ascii_case("DELETED") {
                    row.extend(old_row.iter().cloned());
                } else {
                    row.extend(new_row.iter().cloned());
                }
            }
            pockettsql_parser::SelectItem::Expr { expr, .. } => match expr {
                Expr::CompoundIdent(parts) if parts.len() >= 2 => {
                    let qual = &parts[parts.len() - 2];
                    let cname = &parts[parts.len() - 1];
                    let idx = cols
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(cname));
                    let val = idx
                        .and_then(|i| {
                            if qual.eq_ignore_ascii_case("DELETED") {
                                old_row.get(i).cloned()
                            } else {
                                new_row.get(i).cloned()
                            }
                        })
                        .unwrap_or(SqlValue::Null);
                    row.push(val);
                }
                Expr::Ident(cname) => {
                    let idx = cols
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(cname));
                    row.push(idx.and_then(|i| new_row.get(i).cloned()).unwrap_or(SqlValue::Null));
                }
                Expr::Int(s) => row.push(s.parse::<i32>().map(SqlValue::Int).unwrap_or(SqlValue::Null)),
                Expr::String { value, .. } => row.push(SqlValue::String(value.clone())),
                _ => row.push(SqlValue::Null),
            },
        }
    }
    row
}

pub(crate) fn split_two_part_name(raw: &str) -> (Option<&str>, &str) {
    let parts: Vec<&str> = raw
        .split('.')
        .map(|p| p.trim().trim_matches(|c| c == '[' || c == ']' || c == '"'))
        .collect();
    if parts.len() >= 2 {
        (Some(parts[parts.len() - 2]), parts[parts.len() - 1])
    } else {
        (None, parts[0])
    }
}

fn find_table_in_attached_schema(
    conn: &Connection,
    attach_alias: &str,
    schema_name: &str,
    table_name: &str,
) -> Option<TableMeta> {
    let qa = sqlite_ident(attach_alias);
    let row: (i64, i64, String, String, String) = conn
        .query_row(
            &format!(
                r#"
                SELECT t.object_id, t.schema_id, s.name, t.name, t.physical_name
                FROM {qa}.__sys_tables t
                JOIN {qa}.__sys_schemas s ON s.schema_id = t.schema_id
                WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                  AND t.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                "#
            ),
            rusqlite::params![schema_name, table_name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .ok()??;

    let mut stmt = conn
        .prepare(&format!(
            r#"
            SELECT column_id, name, type_spec, is_nullable, is_identity,
                   identity_seed, identity_increment, is_primary_key,
                   default_expr, collation_name
            FROM {qa}.__sys_columns
            WHERE object_id = ?1
            ORDER BY column_id ASC
            "#
        ))
        .ok()?;
    let rows = stmt
        .query_map(rusqlite::params![row.0], |r| {
            let type_spec: String = r.get(2)?;
            let sql_type = SqlType::deserialize_spec(&type_spec).unwrap_or(SqlType::NVarChar(None));
            Ok(ColumnCatalogMeta {
                column_id: r.get(0)?,
                name: r.get(1)?,
                sql_type,
                nullable: r.get::<_, i64>(3)? != 0,
                is_identity: r.get::<_, i64>(4)? != 0,
                identity_seed: r.get(5)?,
                identity_increment: r.get(6)?,
                is_primary_key: r.get::<_, i64>(7)? != 0,
                is_computed: false,
                default_expr: r.get(8)?,
                collation_name: r.get(9)?,
                masking_function: None,
            })
        })
        .ok()?;
    let mut columns = Vec::new();
    for item in rows {
        columns.push(item.ok()?);
    }
    Some(TableMeta {
        object_id: row.0,
        schema_id: row.1,
        schema_name: row.2,
        table_name: row.3,
        physical_name: row.4,
        filegroup: "PRIMARY".into(),
        columns,
    })
}

fn format_resultset_as_json(
    rs: &ResultSet,
    fj: &ForJsonSpec,
    json_flags: &[bool],
) -> Result<String, SqlError> {
    if !fj.auto_mode && rs.columns.iter().any(|c| c.name.is_empty()) {
        return Err(SqlError::new(
            13600,
            16,
            1,
            "Column expressions and data sources without names or aliases cannot be formatted as JSON text using FOR JSON clause. Add alias to the unnamed column or table.",
        ));
    }
    let mut row_strs = Vec::with_capacity(rs.rows.len());
    for row in &rs.rows {
        let mut obj = serde_json::Map::new();
        let mut auto_pairs: Vec<(String, serde_json::Value)> = Vec::new();
        for (idx, (col, val)) in rs.columns.iter().zip(row.iter()).enumerate() {
            if val.is_null() && !fj.include_null_values {
                continue;
            }
            let key = col.name.clone();
            let jv = if json_flags.get(idx).copied().unwrap_or(false)
                && let SqlValue::String(s) = val
            {
                serde_json::from_str::<serde_json::Value>(s)
                    .unwrap_or_else(|_| sql_value_to_json(val))
            } else {
                sql_value_to_json(val)
            };
            if fj.auto_mode {
                auto_pairs.push((key, jv));
            } else if key.contains('.') {
                insert_nested_json(&mut obj, &key, jv);
            } else {
                obj.insert(key, jv);
            }
        }
        if fj.auto_mode {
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
    if fj.without_array_wrapper && fj.root.is_none() {
        if row_strs.is_empty() {
            return Ok(String::new());
        }
        return Ok(row_strs.join(","));
    }
    let body_str = if fj.without_array_wrapper && row_strs.len() == 1 {
        row_strs.into_iter().next().unwrap()
    } else {
        format!("[{}]", row_strs.join(","))
    };
    Ok(if let Some(root_key) = &fj.root {
        let rk = serde_json::to_string(root_key).unwrap_or_else(|_| "\"root\"".to_string());
        format!("{{{rk}:{body_str}}}")
    } else {
        body_str
    })
}

fn format_resultset_as_xml_for_select(
    sel: &SelectStmt,
    rs: &ResultSet,
    fx: &ForXmlSpec,
) -> String {
    match &fx.mode {
        ForXmlMode::Auto => {
            let col_names: Vec<String> = rs.columns.iter().map(|c| c.name.clone()).collect();
            let col_tables = derive_for_xml_auto_tables(sel, col_names.len());
            let rows: Vec<Vec<Option<String>>> = rs
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|val| {
                            if val.is_null() {
                                None
                            } else {
                                Some(val.to_display_string())
                            }
                        })
                        .collect()
                })
                .collect();
            pockettsql_catalog::xml::format_rows_as_xml_auto_with_ns(
                &col_names,
                &col_tables,
                &rows,
                fx.root.as_deref(),
                fx.elements,
                fx.elements_xsinil,
                &sel.xml_namespaces,
            )
        }
        ForXmlMode::Explicit => {
            let col_names: Vec<String> = rs.columns.iter().map(|c| c.name.clone()).collect();
            let rows: Vec<Vec<Option<String>>> = rs
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|val| {
                            if val.is_null() {
                                None
                            } else {
                                Some(val.to_display_string())
                            }
                        })
                        .collect()
                })
                .collect();
            pockettsql_catalog::xml::format_rows_as_xml_explicit(
                &col_names,
                &rows,
                fx.root.as_deref(),
                fx.elements_xsinil,
            )
        }
        _ => format_resultset_as_xml_with_ns(rs, fx, &sel.xml_namespaces),
    }
}

fn derive_for_xml_auto_tables(sel: &SelectStmt, col_len: usize) -> Vec<String> {
    let SetExpr::Query(q) = &sel.body else {
        return vec!["row".into(); col_len];
    };
    let mut table_entries: Vec<(String, String)> = Vec::new();
    let push_tf = |tf: &TableFactor, entries: &mut Vec<(String, String)>| {
        if let TableFactor::Table { name, alias, .. } = tf {
            let tname = name.table_name().to_string();
            let key = alias
                .as_ref()
                .map(|a| a.to_string())
                .unwrap_or_else(|| tname.clone());
            entries.push((key, tname));
        }
    };
    for tr in &q.from {
        push_tf(&tr.factor, &mut table_entries);
        for j in &tr.joins {
            push_tf(&j.right, &mut table_entries);
        }
    }
    let default_tbl = table_entries
        .first()
        .map(|(k, _)| k.clone())
        .unwrap_or_else(|| "row".into());
    if table_entries.len() <= 1 && q.projection.len() != col_len {
        return vec![default_tbl; col_len];
    }
    let mut out = Vec::with_capacity(col_len);
    for item in &q.projection {
        match item {
            SelectItem::QualifiedWildcard(qual_name) => {
                let qual = qual_name.table_name();
                let tag = table_entries
                    .iter()
                    .find(|(k, t)| k.eq_ignore_ascii_case(qual) || t.eq_ignore_ascii_case(qual))
                    .map(|(k, _)| k.clone())
                    .unwrap_or_else(|| qual.to_string());
                out.push(tag);
            }
            SelectItem::Wildcard => out.push(default_tbl.clone()),
            SelectItem::Expr { expr, .. } => {
                let tag = match expr {
                    Expr::CompoundIdent(parts) if parts.len() >= 2 => {
                        let q = &parts[parts.len() - 2];
                        table_entries
                            .iter()
                            .find(|(k, t)| k.eq_ignore_ascii_case(q) || t.eq_ignore_ascii_case(q))
                            .map(|(k, _)| k.clone())
                            .unwrap_or_else(|| q.clone())
                    }
                    _ => default_tbl.clone(),
                };
                out.push(tag);
            }
        }
    }
    while out.len() < col_len {
        out.push(default_tbl.clone());
    }
    out.truncate(col_len);
    out
}

fn format_resultset_as_xml_with_ns(
    rs: &ResultSet,
    fx: &ForXmlSpec,
    xml_namespaces: &[(Option<String>, String)],
) -> String {
    let row_tag: Option<String> = match &fx.mode {
        ForXmlMode::Raw(opt) => Some(opt.clone().unwrap_or_else(|| "row".into())),
        ForXmlMode::Auto | ForXmlMode::Explicit => Some("row".into()),
        ForXmlMode::Path(None) => Some("row".into()),
        ForXmlMode::Path(Some(p)) => {
            if p.is_empty() {
                None
            } else {
                Some(p.clone())
            }
        }
    };
    let use_elements = matches!(fx.mode, ForXmlMode::Path(_)) || fx.elements;
    let col_names: Vec<String> = rs.columns.iter().map(|c| c.name.clone()).collect();
    let rows: Vec<Vec<Option<String>>> = rs
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|val| {
                    if val.is_null() {
                        None
                    } else {
                        Some(val.to_display_string())
                    }
                })
                .collect()
        })
        .collect();
    pockettsql_catalog::xml::format_rows_as_xml_with_ns(
        &col_names,
        &rows,
        row_tag.as_deref(),
        fx.root.as_deref(),
        use_elements,
        fx.elements_xsinil,
        xml_namespaces,
    )
}

fn insert_nested_json(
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

fn sql_value_to_json(val: &SqlValue) -> serde_json::Value {
    match val {
        SqlValue::Null => serde_json::Value::Null,
        SqlValue::Bit(b) => serde_json::Value::Bool(*b),
        SqlValue::TinyInt(v) => serde_json::Value::Number((*v).into()),
        SqlValue::SmallInt(v) => serde_json::Value::Number((*v).into()),
        SqlValue::Int(v) => serde_json::Value::Number((*v).into()),
        SqlValue::BigInt(v) => serde_json::Value::Number((*v).into()),
        SqlValue::Real(f) => serde_json::Number::from_f64(*f as f64)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        SqlValue::Float(f) => serde_json::Number::from_f64(*f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        SqlValue::Decimal(d) => {
            if let Ok(n) = serde_json::from_str::<serde_json::Number>(&d.to_string()) {
                serde_json::Value::Number(n)
            } else {
                serde_json::Value::String(d.to_string())
            }
        }
        _ => serde_json::Value::String(val.to_display_string()),
    }
}

fn retry_busy<T, F>(mut op: F) -> Result<T, rusqlite::Error>
where
    F: FnMut() -> Result<T, rusqlite::Error>,
{
    let started = std::time::Instant::now();
    let mut attempt = 0u32;
    loop {
        match op() {
            Ok(v) => return Ok(v),
            Err(rusqlite::Error::SqliteFailure(f, _))
                if (f.code == rusqlite::ErrorCode::DatabaseBusy
                    || f.code == rusqlite::ErrorCode::DatabaseLocked)
                    && attempt < 4
                    && started.elapsed() < std::time::Duration::from_secs(10) =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis((5 * attempt as u64).min(50)));
            }
            Err(e) => return Err(e),
        }
    }
}

fn retry_busy_cancellable<T, F>(cancel_flag: &AtomicBool, mut op: F) -> Result<T, rusqlite::Error>
where
    F: FnMut() -> Result<T, rusqlite::Error>,
{
    let started = std::time::Instant::now();
    let mut attempt = 0u32;
    loop {
        if cancel_flag.load(Ordering::Acquire) {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
                Some("interrupted".to_string()),
            ));
        }
        match op() {
            Ok(v) => return Ok(v),
            Err(rusqlite::Error::SqliteFailure(f, _))
                if (f.code == rusqlite::ErrorCode::DatabaseBusy
                    || f.code == rusqlite::ErrorCode::DatabaseLocked)
                    && attempt < 4
                    && started.elapsed() < std::time::Duration::from_secs(10)
                    && !cancel_flag.load(Ordering::Acquire) =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis((5 * attempt as u64).min(50)));
            }
            Err(e) => return Err(e),
        }
    }
}

impl Session {
    fn resolve_alias_obj(&self, obj: &ObjectName) -> Result<Option<SqlType>, SqlError> {
        resolve_alias_obj_on_conn(&self.conn, obj)
    }

    fn emit_output_rows_for_insert(
        &mut self,
        out: &pockettsql_parser::OutputClause,
        cols: &[pockettsql_catalog::ColumnCatalogMeta],
        inserted_rows: &[Vec<SqlValue>],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let mut out_columns = Vec::new();
        for item in &out.items {
            match item {
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                    for c in cols {
                        out_columns.push(ColumnMeta::new(
                            c.name.clone(),
                            c.sql_type.clone(),
                            c.nullable,
                            c.is_identity,
                        ));
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let (cname, cty) = match expr {
                        Expr::CompoundIdent(parts) if parts.len() >= 2 => {
                            let cname = parts.last().cloned().unwrap_or_default();
                            let found = cols.iter().find(|c| c.name.eq_ignore_ascii_case(&cname));
                            (
                                alias.clone().unwrap_or(cname),
                                found.map(|c| c.sql_type.clone()).unwrap_or(SqlType::NVarChar(None)),
                            )
                        }
                        Expr::Ident(c) => {
                            let found = cols.iter().find(|col| col.name.eq_ignore_ascii_case(c));
                            (
                                alias.clone().unwrap_or_else(|| c.clone()),
                                found.map(|col| col.sql_type.clone()).unwrap_or(SqlType::NVarChar(None)),
                            )
                        }
                        Expr::Int(_) => (alias.clone().unwrap_or_default(), SqlType::Int),
                        _ => (alias.clone().unwrap_or_default(), SqlType::NVarChar(None)),
                    };
                    out_columns.push(ColumnMeta::new(cname, cty, true, false));
                }
            }
        }
        let empty: Vec<SqlValue> = Vec::new();
        let out_rows: Vec<Vec<SqlValue>> = inserted_rows
            .iter()
            .map(|r| build_update_output_row(out, cols, &empty, r))
            .collect();
        if let Some((into_obj, into_cols)) = &out.into_table {
            let (into_phys, into_meta_cols) = self.resolve_table_or_temp(into_obj)?;
            let target_cols = if into_cols.is_empty() {
                into_meta_cols.iter().map(|c| c.name.clone()).collect()
            } else {
                into_cols.clone()
            };
            self.insert_rows_into_physical(&into_phys, &target_cols, &out_rows)?;
        } else {
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns: out_columns,
                rows: out_rows,
            }));
        }
        Ok(())
    }

    fn resolve_table_or_temp(
        &self,
        obj: &ObjectName,
    ) -> Result<(String, Vec<pockettsql_catalog::ColumnCatalogMeta>), SqlError> {
        let tname = obj.table_name();
        if is_temp_or_var_obj(obj)
            && let Some(tm) = self.temp_tables.get(&tname.to_ascii_lowercase())
        {
            return Ok((tm.physical_name.clone(), tm.columns.clone()));
        }
        let tm = self.resolve_user_table(obj)?;
        Ok((tm.physical_name, tm.columns))
    }

    fn apply_result_sets_spec(
        &self,
        rpc_outputs: &mut [ExecOutput],
        spec: &ResultSetsSpec,
    ) -> Result<(), SqlError> {
        match spec {
            ResultSetsSpec::Undefined => Ok(()),
            ResultSetsSpec::None => {
                if rpc_outputs.iter().any(|o| matches!(o, ExecOutput::ResultSet(_))) {
                    return Err(SqlError::new(
                        11535,
                        16,
                        1,
                        "EXECUTE statement failed because its WITH RESULT SETS clause specified 0 result set(s), and the statement tried to send more result sets than this.",
                    ));
                }
                Ok(())
            }
            ResultSetsSpec::Definitions(defs) => {
                let mut rs_idx = 0usize;
                for out in rpc_outputs.iter_mut() {
                    if let ExecOutput::ResultSet(rs) = out {
                        let Some(col_defs) = defs.get(rs_idx) else {
                            return Err(SqlError::new(
                                11535,
                                16,
                                1,
                                "EXECUTE statement failed because its WITH RESULT SETS clause specified fewer result set(s) than the statement sent.",
                            ));
                        };
                        if rs.columns.len() != col_defs.len() {
                            return Err(SqlError::new(
                                11537,
                                16,
                                1,
                                format!(
                                    "EXECUTE statement failed because its WITH RESULT SETS clause specified {} column(s) for result set number {}, but the statement sent {} column(s) at run time.",
                                    col_defs.len(),
                                    rs_idx + 1,
                                    rs.columns.len()
                                ),
                            ));
                        }
                        let mut resolved_defs = Vec::with_capacity(col_defs.len());
                        for (ci, (cname, cty, cnull)) in col_defs.iter().enumerate() {
                            let (eff_ty, alias_null) = resolve_sql_type_alias(&self.conn, cty)?;
                            let eff_null = *cnull && alias_null.unwrap_or(true);
                            rs.columns[ci].name = cname.clone();
                            rs.columns[ci].sql_type = eff_ty.clone();
                            rs.columns[ci].nullable = eff_null;
                            resolved_defs.push(eff_ty);
                        }
                        for row in &mut rs.rows {
                            for (ci, val) in row.iter_mut().enumerate() {
                                let taken = std::mem::replace(val, SqlValue::Null);
                                *val = coerce_value(taken, &resolved_defs[ci])?;
                            }
                        }
                        rs_idx += 1;
                    }
                }
                if rs_idx != defs.len() {
                    return Err(SqlError::new(
                        11535,
                        16,
                        1,
                        format!(
                            "EXECUTE statement failed because its WITH RESULT SETS clause specified {} result set(s), and the statement tried to send {} result set(s).",
                            defs.len(),
                            rs_idx
                        ),
                    ));
                }
                Ok(())
            }
        }
    }

    fn create_var_from_table_type(
        &mut self,
        var_name: &str,
        tt_obj: &ObjectName,
    ) -> Result<TableMeta, SqlError> {
        let schema = tt_obj.schema_name().unwrap_or("dbo");
        let tbl = tt_obj.table_name();
        let (_, json_str) = find_table_type(&self.conn, schema, tbl)?
            .or_else(|| {
                if tt_obj.schema_name().is_none() {
                    find_table_type(&self.conn, "dbo", tbl).ok().flatten()
                } else {
                    None
                }
            })
            .ok_or_else(|| {
                SqlError::new(
                    2715,
                    16,
                    3,
                    format!(
                        "Column, parameter, or variable : Cannot find data type {}.",
                        tt_obj.display()
                    ),
                )
            })?;
        let val: serde_json::Value = serde_json::from_str(&json_str)
            .map_err(|e| SqlError::internal(format!("Corrupt table type metadata: {e}")))?;
        let ddl = val
            .get("ddl")
            .and_then(|v| v.as_str())
            .ok_or_else(|| SqlError::internal("Missing ddl in table type metadata."))?;
        let batch = parse_batch(ddl)?;
        let Some(Stmt::CreateTable(ct)) = batch.statements.first() else {
            return Err(SqlError::internal("Corrupt table type DDL."));
        };
        let full_name = if var_name.starts_with('@') {
            var_name.to_string()
        } else {
            format!("@{var_name}")
        };
        self.create_temp_table(&full_name, &ct.columns, &ct.constraints, false)
    }

    fn read_all_table_rows(&self, tm: &TableMeta) -> Result<Vec<Vec<SqlValue>>, SqlError> {
        if tm.columns.is_empty() {
            return Ok(Vec::new());
        }
        let cols_sql: Vec<String> = tm.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
        let sql = format!(
            "SELECT {} FROM {}",
            cols_sql.join(", "),
            sqlite_ident(&tm.physical_name)
        );
        let mut stmt = self.conn.prepare(&sql).map_err(|e| self.map_sqlite_err(e))?;
        let mut iter = stmt.query([]).map_err(|e| self.map_sqlite_err(e))?;
        let mut rows = Vec::new();
        while let Some(r) = iter.next().map_err(|e| self.map_sqlite_err(e))? {
            let mut vals = Vec::with_capacity(tm.columns.len());
            for (i, c) in tm.columns.iter().enumerate() {
                let raw = r.get_ref(i).map_err(|e| self.map_sqlite_err(e))?;
                vals.push(sqlite_value_to_sql_value(raw, &c.sql_type)?);
            }
            rows.push(vals);
        }
        Ok(rows)
    }

    fn has_any_mstvf_cached(&self) -> bool {
        if self.tx_had_ddl {
            return self
                .conn
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM __sys_modules WHERE object_type = 'TF')")
                .and_then(|mut s| s.query_row([], |r| r.get::<_, i64>(0)))
                .map(|v| v != 0)
                .unwrap_or(true);
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        {
            let guard = self.catalog_cache.inner.read();
            if let Some(has) = guard.has_any_mstvf {
                return has;
            }
        }
        let has: bool = self
            .conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM __sys_modules WHERE object_type = 'TF')")
            .and_then(|mut s| s.query_row([], |r| r.get::<_, i64>(0)))
            .map(|v| v != 0)
            .unwrap_or(true);
        let mut guard = self.catalog_cache.inner.write();
        if guard.schema_ver == cur_ver {
            guard.has_any_mstvf = Some(has);
        }
        has
    }

    fn materialize_mstvfs_in_select(
        &mut self,
        sel: &SelectStmt,
    ) -> Result<(Option<SelectStmt>, Vec<String>), SqlError> {
        if !self.has_any_mstvf_cached() && !select_has_4part_table(sel) {
            return Ok((None, Vec::new()));
        }
        let mut temps = Vec::new();
        let mut changed = false;

        let mut new_ctes = Vec::with_capacity(sel.ctes.len());
        for cte in &sel.ctes {
            let (rw, t) = self.materialize_mstvfs_in_select(&cte.query)?;
            temps.extend(t);
            if let Some(q) = rw {
                changed = true;
                let mut cp = cte.clone();
                cp.query = Box::new(q);
                new_ctes.push(cp);
            } else {
                new_ctes.push(cte.clone());
            }
        }

        let (new_body, b_changed) = match self.materialize_mstvfs_in_set_expr(&sel.body, &mut temps) {
            Ok(v) => v,
            Err(e) => {
                self.drop_mstvf_temps(&temps);
                return Err(e);
            }
        };
        if b_changed {
            changed = true;
        }

        if !changed {
            return Ok((None, temps));
        }
        let mut out = sel.clone();
        out.ctes = new_ctes;
        out.body = new_body;
        Ok((Some(out), temps))
    }

    fn materialize_mstvfs_in_set_expr(
        &mut self,
        se: &SetExpr,
        temps: &mut Vec<String>,
    ) -> Result<(SetExpr, bool), SqlError> {
        match se {
            SetExpr::Query(q) => {
                let mut changed = false;
                let mut new_from = Vec::with_capacity(q.from.len());
                for tr in &q.from {
                    let (new_fac, f_ch) = self.materialize_mstvfs_in_factor(&tr.factor, temps)?;
                    changed |= f_ch;
                    let mut new_joins = Vec::with_capacity(tr.joins.len());
                    for j in &tr.joins {
                        let (nj_fac, j_ch) = self.materialize_mstvfs_in_factor(&j.right, temps)?;
                        changed |= j_ch;
                        let mut nj = j.clone();
                        nj.right = nj_fac;
                        new_joins.push(nj);
                    }
                    new_from.push(pockettsql_parser::TableRef {
                        factor: new_fac,
                        joins: new_joins,
                    });
                }
                if !changed {
                    return Ok((se.clone(), false));
                }
                let mut nq = q.clone();
                nq.from = new_from;
                Ok((SetExpr::Query(nq), true))
            }
            SetExpr::SetOp {
                op,
                all,
                left,
                right,
            } => {
                let (nl, lc) = self.materialize_mstvfs_in_set_expr(left, temps)?;
                let (nr, rc) = self.materialize_mstvfs_in_set_expr(right, temps)?;
                if !lc && !rc {
                    return Ok((se.clone(), false));
                }
                Ok((
                    SetExpr::SetOp {
                        op: *op,
                        all: *all,
                        left: Box::new(nl),
                        right: Box::new(nr),
                    },
                    true,
                ))
            }
            SetExpr::Parenthesized(inner) => {
                let (rw, t) = self.materialize_mstvfs_in_select(inner)?;
                temps.extend(t);
                if let Some(q) = rw {
                    Ok((SetExpr::Parenthesized(Box::new(q)), true))
                } else {
                    Ok((se.clone(), false))
                }
            }
        }
    }

    fn materialize_mstvfs_in_factor(
        &mut self,
        tf: &TableFactor,
        temps: &mut Vec<String>,
    ) -> Result<(TableFactor, bool), SqlError> {
        match tf {
            TableFactor::Table { name, alias, .. } if name.parts.len() == 4 => {
                let server = &name.parts[0];
                let remote_db = &name.parts[1];
                let remote_schema = &name.parts[2];
                let remote_table = &name.parts[3];
                let cfg = self.instance.get_linked_server(server)?.ok_or_else(|| {
                    SqlError::new(
                        7202,
                        11,
                        2,
                        format!("Could not find server '{server}' in sys.servers."),
                    )
                })?;
                let client = self.instance.linked_server_client().ok_or_else(|| {
                    SqlError::internal("No LinkedServerClient configured on server instance.")
                })?;
                let esc = |s: &str| format!("[{}]", s.replace(']', "]]"));
                let remote_sql = format!(
                    "SELECT * FROM {}.{}.{};",
                    esc(remote_db),
                    esc(remote_schema),
                    esc(remote_table)
                );
                let rs = client.execute_query(&cfg, &remote_sql)?;
                let col_defs: Vec<ColumnDef> = rs
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(idx, c)| ColumnDef {
                        name: if c.name.is_empty() {
                            format!("col_{}", idx + 1)
                        } else {
                            c.name.clone()
                        },
                        sql_type: c.sql_type.clone(),
                        nullable: Some(c.nullable),
                        identity: None,
                        default: None,
                        is_primary_key: false,
                        is_unique: false,
                        references: None,
                        fk_constraint_name: None,
                        collation: None,
                        computed_expr: None,
                        persisted: false,
                        check_expr: None,
                        check_constraint_name: None,
                        is_row_start: false,
                        is_row_end: false,
                        masking_function: None,
                        encrypted_with: None,
                    })
                    .collect();
                self.temp_counter += 1;
                let tmp_name = format!("#__linked_{}", self.temp_counter);
                self.create_temp_table(&tmp_name, &col_defs, &[], false)?;
                let col_names: Vec<String> = col_defs.iter().map(|c| c.name.clone()).collect();
                let meta = self.resolve_user_table(&ObjectName::single(&tmp_name))?;
                self.insert_rows_into_physical(&meta.physical_name, &col_names, &rs.rows)?;
                temps.push(tmp_name.clone());
                Ok((
                    TableFactor::Table {
                        name: ObjectName::single(tmp_name),
                        system_time: None,
                        tablesample: None,
                        hints: Vec::new(),
                        alias: alias.clone().or_else(|| Some(remote_table.clone())),
                    },
                    true,
                ))
            }
            TableFactor::TableFunction { name, args, alias, .. } => {
                if name.parts.len() == 1 && name.table_name().eq_ignore_ascii_case("OPENQUERY") {
                    let server = match args.first() {
                        Some(Expr::Ident(s))
                        | Some(Expr::QuotedIdent(s))
                        | Some(Expr::String { value: s, .. }) => s.clone(),
                        _ => {
                            return Err(SqlError::syntax(
                                "OPENQUERY requires a linked server name as first argument.",
                                1,
                            ));
                        }
                    };
                    let remote_sql = match args.get(1) {
                        Some(q_expr) => self.eval_expr_typed(q_expr, None)?.to_display_string(),
                        None => {
                            return Err(SqlError::syntax(
                                "OPENQUERY requires a query string as second argument.",
                                1,
                            ));
                        }
                    };
                    let cfg = self.instance.get_linked_server(&server)?.ok_or_else(|| {
                        SqlError::new(
                            7202,
                            11,
                            2,
                            format!("Could not find server '{server}' in sys.servers."),
                        )
                    })?;
                    let client = self.instance.linked_server_client().ok_or_else(|| {
                        SqlError::internal("No LinkedServerClient configured on server instance.")
                    })?;
                    let rs = client.execute_query(&cfg, &remote_sql)?;
                    let col_defs: Vec<ColumnDef> = rs
                        .columns
                        .iter()
                        .enumerate()
                        .map(|(idx, c)| ColumnDef {
                            name: if c.name.is_empty() {
                                format!("col_{}", idx + 1)
                            } else {
                                c.name.clone()
                            },
                            sql_type: c.sql_type.clone(),
                            nullable: Some(c.nullable),
                            identity: None,
                            default: None,
                            is_primary_key: false,
                            is_unique: false,
                            references: None,
                            fk_constraint_name: None,
                            collation: None,
                            computed_expr: None,
                            persisted: false,
                            check_expr: None,
                            check_constraint_name: None,
                            is_row_start: false,
                            is_row_end: false,
                            masking_function: None,
                            encrypted_with: None,
                        })
                        .collect();
                    self.temp_counter += 1;
                    let tmp_name = format!("#__openquery_{}", self.temp_counter);
                    let meta = self.create_temp_table(&tmp_name, &col_defs, &[], false)?;
                    let cnames: Vec<String> = col_defs.iter().map(|c| c.name.clone()).collect();
                    if !rs.rows.is_empty() {
                        self.insert_rows_into_physical(&meta.physical_name, &cnames, &rs.rows)?;
                    }
                    temps.push(tmp_name.clone());
                    return Ok((
                        TableFactor::Table {
                            name: ObjectName::single(tmp_name),
                            system_time: None,
                            tablesample: None,
                            hints: Vec::new(),
                            alias: alias.clone().or_else(|| Some("openquery".into())),
                        },
                        true,
                    ));
                }
                if name.parts.len() == 1 && name.table_name().eq_ignore_ascii_case("OPENROWSET") {
                    if args.len() < 2 {
                        return Err(SqlError::syntax(
                            "OPENROWSET(BULK) requires file path and SINGLE_CLOB/SINGLE_NCLOB/SINGLE_BLOB.",
                            1,
                        ));
                    }
                    let raw_path = self.eval_expr_typed(&args[0], None)?.to_display_string();
                    let mode = self
                        .eval_expr_typed(&args[1], None)?
                        .to_display_string()
                        .to_ascii_uppercase();
                    let resolved = self.instance.resolve_bulk_path(&raw_path)?;
                    let bytes = std::fs::read(&resolved).map_err(|e| {
                        SqlError::new(
                            4860,
                            16,
                            1,
                            format!(
                                "Cannot bulk load. The file \"{raw_path}\" does not exist or could not be opened: {e}"
                            ),
                        )
                    })?;
                    let (col_ty, cell_val) = match mode.as_str() {
                        "SINGLE_BLOB" => (SqlType::VarBinary(None), SqlValue::Binary(bytes)),
                        "SINGLE_CLOB" => (
                            SqlType::VarChar(None),
                            SqlValue::String(String::from_utf8_lossy(&bytes).into_owned()),
                        ),
                        "SINGLE_NCLOB" => {
                            let s = decode_nclob_bytes(&bytes);
                            (SqlType::NVarChar(None), SqlValue::String(s))
                        }
                        other => {
                            return Err(SqlError::syntax(
                                format!("Unsupported OPENROWSET(BULK) option '{other}'."),
                                1,
                            ));
                        }
                    };
                    let cdef = ColumnDef {
                        name: "BulkColumn".into(),
                        sql_type: col_ty,
                        nullable: Some(true),
                        identity: None,
                        default: None,
                        is_primary_key: false,
                        is_unique: false,
                        references: None,
                        fk_constraint_name: None,
                        collation: None,
                        computed_expr: None,
                        persisted: false,
                        check_expr: None,
                        check_constraint_name: None,
                        is_row_start: false,
                        is_row_end: false,
                        masking_function: None,
                        encrypted_with: None,
                    };
                    self.temp_counter += 1;
                    let tmp_name = format!("#__openrowset_{}", self.temp_counter);
                    let meta = self.create_temp_table(&tmp_name, &[cdef], &[], false)?;
                    self.insert_rows_into_physical(
                        &meta.physical_name,
                        &["BulkColumn".to_string()],
                        &[vec![cell_val]],
                    )?;
                    temps.push(tmp_name.clone());
                    return Ok((
                        TableFactor::Table {
                            name: ObjectName::single(tmp_name),
                            system_time: None,
                            tablesample: None,
                            hints: Vec::new(),
                            alias: alias.clone().or_else(|| Some("openrowset".into())),
                        },
                        true,
                    ));
                }
                let schema = name.schema_name().unwrap_or("dbo");
                let tbl = name.table_name();
                let m_opt = find_module(&self.conn, schema, tbl, Some("TF"))?.or_else(|| {
                    if name.schema_name().is_none() {
                        find_module(&self.conn, "dbo", tbl, Some("TF")).ok().flatten()
                    } else {
                        None
                    }
                });
                let Some(m) = m_opt else {
                    return Ok((tf.clone(), false));
                };
                if self.nestlevel >= 32 {
                    return Err(SqlError::new(
                        217,
                        16,
                        1,
                        "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32).",
                    ));
                }
                let batch = parse_batch(&m.definition)?;
                let Some(Stmt::CreateFunction(cf)) = batch.statements.first() else {
                    return Ok((tf.clone(), false));
                };
                let FunctionKind::MultiStatementTable {
                    return_var,
                    columns,
                    constraints,
                    body,
                } = &cf.kind
                else {
                    return Ok((tf.clone(), false));
                };

                if args.iter().any(expr_needs_from_scope) {
                    return Ok((tf.clone(), false));
                }
                let mut tf_vars: HashMap<String, (SqlType, SqlValue)> = HashMap::new();
                for (i, p) in cf.params.iter().enumerate() {
                    let (eff_ty, _) = resolve_sql_type_alias(&self.conn, &p.sql_type)?;
                    let arg_expr = args.get(i).cloned().or_else(|| p.default.clone()).unwrap_or(Expr::Null);
                    let val = self.eval_expr_typed(&arg_expr, Some(&eff_ty))?;
                    tf_vars.insert(p.name.to_ascii_lowercase(), (eff_ty, val));
                }

                let at_keys: Vec<String> = self
                    .temp_tables
                    .keys()
                    .filter(|k| k.starts_with('@'))
                    .cloned()
                    .collect();
                let mut saved_at = HashMap::new();
                for k in at_keys {
                    if let Some(tm) = self.temp_tables.remove(&k) {
                        saved_at.insert(k, tm);
                    }
                }

                let ret_key = format!("@{}", return_var.to_ascii_lowercase());
                self.create_temp_table(&ret_key, columns, constraints, false)?;
                std::mem::swap(&mut self.vars, &mut tf_vars);
                self.hoist_declares(body);
                self.nestlevel += 1;
                let mut discard = Vec::new();
                let body_res = self.exec_stmt_list(body, &mut discard);
                self.nestlevel -= 1;
                std::mem::swap(&mut self.vars, &mut tf_vars);

                let ret_meta = self.temp_tables.remove(&ret_key);
                self.cleanup_table_vars();
                for (k, tm) in saved_at {
                    self.temp_tables.insert(k, tm);
                }

                match body_res {
                    Ok(FlowSignal::Goto(label)) => {
                        if let Some(rm) = ret_meta {
                            let _ = self.conn.execute_batch(&format!(
                                "DROP TABLE IF EXISTS {}",
                                sqlite_ident(&rm.physical_name)
                            ));
                        }
                        return Err(SqlError::new(
                            133,
                            15,
                            1,
                            format!(
                                "A GOTO statement references the label '{label}' but the label has not been declared."
                            ),
                        ));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        if let Some(rm) = ret_meta {
                            let _ = self.conn.execute_batch(&format!(
                                "DROP TABLE IF EXISTS {}",
                                sqlite_ident(&rm.physical_name)
                            ));
                        }
                        return Err(e);
                    }
                }

                self.temp_counter += 1;
                let tmp_name = format!("#__mstvf_{}", self.temp_counter);
                if let Some(mut rm) = ret_meta {
                    rm.table_name = tmp_name.clone();
                    self.temp_tables.insert(tmp_name.to_ascii_lowercase(), rm);
                    temps.push(tmp_name.clone());
                }
                Ok((
                    TableFactor::Table {
                        name: ObjectName::single(tmp_name),
                        system_time: None,
                        tablesample: None,
                        hints: Vec::new(),
                        alias: alias.clone().or_else(|| Some(tbl.to_string())),
                    },
                    true,
                ))
            }
            TableFactor::Derived {
                query,
                alias,
                columns,
            } => {
                let (rw, t) = self.materialize_mstvfs_in_select(query)?;
                temps.extend(t);
                if let Some(q) = rw {
                    Ok((
                        TableFactor::Derived {
                            query: Box::new(q),
                            alias: alias.clone(),
                            columns: columns.clone(),
                        },
                        true,
                    ))
                } else {
                    Ok((tf.clone(), false))
                }
            }
            _ => Ok((tf.clone(), false)),
        }
    }

    fn drop_mstvf_temps(&mut self, temps: &[String]) {
        for t in temps {
            let _ = self.drop_temp_table(t, true);
        }
    }
}

fn fn_dml_target_is_table_var(target: &ObjectName, from: &[TableRef]) -> bool {
    if target.parts.len() == 1 && target.table_name().starts_with('@') {
        return true;
    }
    if target.parts.len() == 1 {
        let want = target.table_name();
        for tr in from {
            let factors = std::iter::once(&tr.factor).chain(tr.joins.iter().map(|j| &j.right));
            for f in factors {
                if let TableFactor::Table { name, alias, .. } = f
                    && alias
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(want))
                {
                    return name.parts.len() == 1 && name.table_name().starts_with('@');
                }
            }
        }
    }
    false
}

fn validate_function_stmt(stmt: &Stmt) -> Result<(), SqlError> {
    let err_443 = |op: &str| {
        SqlError::new(
            443,
            16,
            15,
            format!("Invalid use of a side-effecting operator '{op}' within a function."),
        )
    };
    match stmt {
        Stmt::Insert(ins) => {
            if matches!(ins.source, pockettsql_parser::InsertSource::Exec(_)) {
                return Err(err_443("INSERT EXEC"));
            }
            if !(ins.table.parts.len() == 1 && ins.table.table_name().starts_with('@')) {
                return Err(err_443("INSERT"));
            }
        }
        Stmt::Update(upd) => {
            if !fn_dml_target_is_table_var(&upd.target, &upd.from) {
                return Err(err_443("UPDATE"));
            }
        }
        Stmt::Delete(del) => {
            if !fn_dml_target_is_table_var(&del.target, &del.from) {
                return Err(err_443("DELETE"));
            }
        }
        Stmt::Merge(_) => return Err(err_443("MERGE")),
        Stmt::TruncateTable { .. } => return Err(err_443("TRUNCATE TABLE")),
        Stmt::If {
            then_branch,
            else_branch,
            ..
        } => {
            validate_function_stmt(then_branch)?;
            if let Some(el) = else_branch {
                validate_function_stmt(el)?;
            }
        }
        Stmt::While { body, .. } => validate_function_stmt(body)?,
        Stmt::BeginEnd(stmts) => validate_function_body(stmts)?,
        Stmt::TryCatch {
            try_body,
            catch_body,
        } => {
            validate_function_body(try_body)?;
            validate_function_body(catch_body)?;
        }
        _ => {}
    }
    Ok(())
}

fn validate_function_body(stmts: &[Stmt]) -> Result<(), SqlError> {
    for s in stmts {
        validate_function_stmt(s)?;
    }
    Ok(())
}

fn build_columns_updated_entry(
    meta: &TableMeta,
    updated_col_names: &[String],
) -> (Vec<u8>, Vec<String>) {
    let nbytes = meta.columns.len().div_ceil(8).max(1);
    let mut mask = vec![0u8; nbytes];
    let mut names = Vec::with_capacity(updated_col_names.len());
    for uc in updated_col_names {
        let lower = uc.to_ascii_lowercase();
        if !names.contains(&lower) {
            names.push(lower);
        }
        if let Some(pos) = meta
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(uc))
        {
            mask[pos / 8] |= 1u8 << (pos % 8);
        }
    }
    (mask, names)
}

fn resolve_alias_obj_on_conn(
    conn: &Connection,
    obj: &ObjectName,
) -> Result<Option<SqlType>, SqlError> {
    let schema = obj.schema_name().unwrap_or("dbo");
    let tname = obj.table_name();
    if let Some(meta) = find_alias_type(conn, schema, tname)? {
        return Ok(Some(meta.base_type));
    }
    if obj.schema_name().is_none()
        && !schema.eq_ignore_ascii_case("dbo")
        && let Some(meta) = find_alias_type(conn, "dbo", tname)?
    {
        return Ok(Some(meta.base_type));
    }
    Ok(None)
}

fn params_to_catalog_meta(
    conn: &Connection,
    params: &[ProcParam],
    scalar_return_type: Option<&SqlType>,
) -> Vec<ParamCatalogMeta> {
    let mut out = Vec::with_capacity(params.len() + usize::from(scalar_return_type.is_some()));
    if let Some(ret_ty) = scalar_return_type {
        let eff_ty = resolve_sql_type_alias(conn, ret_ty)
            .map(|(t, _)| t)
            .unwrap_or_else(|_| ret_ty.clone());
        let (prec, scale) = eff_ty.catalog_precision_scale();
        out.push(ParamCatalogMeta {
            parameter_id: 0,
            name: String::new(),
            system_type_id: eff_ty.system_type_id() as i32,
            max_length: eff_ty.max_length_bytes(),
            precision: prec,
            scale,
            is_output: true,
            is_readonly: false,
            has_default_value: false,
        });
    }
    for (idx, p) in params.iter().enumerate() {
        let (sys_id, max_len, prec, scale) = if let Some(tt_obj) = &p.table_type {
            if let Ok(Some(alias_ty)) = resolve_alias_obj_on_conn(conn, tt_obj) {
                let (pr, sc) = alias_ty.catalog_precision_scale();
                (
                    alias_ty.system_type_id() as i32,
                    alias_ty.max_length_bytes(),
                    pr,
                    sc,
                )
            } else {
                (243, -1, 0, 0)
            }
        } else {
            let eff_ty = resolve_sql_type_alias(conn, &p.sql_type)
                .map(|(t, _)| t)
                .unwrap_or_else(|_| p.sql_type.clone());
            let (pr, sc) = eff_ty.catalog_precision_scale();
            (
                eff_ty.system_type_id() as i32,
                eff_ty.max_length_bytes(),
                pr,
                sc,
            )
        };
        out.push(ParamCatalogMeta {
            parameter_id: (idx + 1) as i32,
            name: format!("@{}", p.name.trim_start_matches('@')),
            system_type_id: sys_id,
            max_length: max_len,
            precision: prec,
            scale,
            is_output: p.is_output,
            is_readonly: p.is_readonly,
            has_default_value: p.default.is_some(),
        });
    }
    out
}

fn table_type_to_synth_ddl(
    conn: &Connection,
    columns: &[ColumnDef],
    constraints: &[TableConstraint],
) -> Result<String, SqlError> {
    let mut parts = Vec::with_capacity(columns.len() + constraints.len());
    for c in columns {
        let (eff_ty, alias_null) = resolve_sql_type_alias(conn, &c.sql_type)?;
        let eff_nullable = c.nullable.or(alias_null);
        let mut s = format!("[{}] {}", c.name, eff_ty.serialize_spec());
        if let Some((seed, inc)) = c.identity {
            s.push_str(&format!(" IDENTITY({seed},{inc})"));
        }
        match eff_nullable {
            Some(false) => s.push_str(" NOT NULL"),
            Some(true) => s.push_str(" NULL"),
            None => {}
        }
        if c.is_primary_key {
            s.push_str(" PRIMARY KEY");
        }
        if c.is_unique {
            s.push_str(" UNIQUE");
        }
        parts.push(s);
    }
    for con in constraints {
        match con {
            TableConstraint::PrimaryKey { name, columns } => {
                let cs: Vec<String> = columns.iter().map(|n| format!("[{n}]")).collect();
                if let Some(cname) = name {
                    parts.push(format!("CONSTRAINT [{cname}] PRIMARY KEY ({})", cs.join(", ")));
                } else {
                    parts.push(format!("PRIMARY KEY ({})", cs.join(", ")));
                }
            }
            TableConstraint::Unique { name, columns } => {
                let cs: Vec<String> = columns.iter().map(|n| format!("[{n}]")).collect();
                if let Some(cname) = name {
                    parts.push(format!("CONSTRAINT [{cname}] UNIQUE ({})", cs.join(", ")));
                } else {
                    parts.push(format!("UNIQUE ({})", cs.join(", ")));
                }
            }
            _ => {}
        }
    }
    Ok(format!("CREATE TABLE __tt ({})", parts.join(", ")))
}

fn parse_waitfor_delay_ms(s: &str) -> u64 {
    let t = s.trim();
    let parts: Vec<&str> = t.split(':').collect();
    if parts.len() == 3 {
        let h: f64 = parts[0].parse().unwrap_or(0.0);
        let m: f64 = parts[1].parse().unwrap_or(0.0);
        let sec: f64 = parts[2].parse().unwrap_or(0.0);
        return ((h * 3600.0 + m * 60.0 + sec) * 1000.0).max(0.0) as u64;
    }
    t.parse::<u64>().unwrap_or(0)
}

fn compute_waitfor_time_ms(s: &str) -> Result<u64, SqlError> {
    let trimmed = s.trim();
    let time_part = trimmed.split_whitespace().last().unwrap_or(trimmed);
    let parts: Vec<&str> = time_part.split(':').collect();
    let (h, m, sec, ms) = match parts.len() {
        2 => (
            parts[0].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
            parts[1].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
            0u32,
            0u32,
        ),
        3 => {
            let sec_ms = parts[2]
                .parse::<f64>()
                .map_err(|_| SqlError::conversion_failed(s, "time"))?;
            (
                parts[0].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
                parts[1].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
                sec_ms.trunc() as u32,
                ((sec_ms - sec_ms.trunc()) * 1000.0).round() as u32,
            )
        }
        4 => (
            parts[0].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
            parts[1].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
            parts[2].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
            parts[3].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
        ),
        _ => return Err(SqlError::conversion_failed(s, "time")),
    };
    let target = chrono::NaiveTime::from_hms_milli_opt(h, m, sec.min(59), ms.min(999))
        .ok_or_else(|| SqlError::conversion_failed(s, "time"))?;
    let now = chrono::Utc::now().time();
    let delta = target.signed_duration_since(now).num_milliseconds();
    if delta >= 0 {
        Ok(delta as u64)
    } else if delta >= -1000 {
        Ok(0)
    } else {
        Ok((86_400_000 + delta) as u64)
    }
}

fn build_target_select(
    target: &ObjectName,
    alias: Option<&str>,
    from: &[pockettsql_parser::TableRef],
    where_clause: &Option<Expr>,
    top: Option<&pockettsql_parser::TopClause>,
    cols: &[ColumnCatalogMeta],
    assignments: Option<&[(String, Expr)]>,
) -> SelectStmt {
    let eff_from = if from.is_empty() {
        vec![pockettsql_parser::TableRef {
            factor: TableFactor::Table {
                name: target.clone(),
                system_time: None,
                tablesample: None,
                hints: Vec::new(),
                alias: alias.map(|s| s.to_string()),
            },
            joins: Vec::new(),
        }]
    } else {
        from.to_vec()
    };
    let projection: Vec<SelectItem> = cols
        .iter()
        .map(|c| {
            let expr = assignments
                .and_then(|asgs| {
                    asgs.iter()
                        .find(|(n, _)| n.eq_ignore_ascii_case(&c.name))
                        .map(|(_, e)| e.clone())
                })
                .unwrap_or_else(|| Expr::Ident(c.name.clone()));
            SelectItem::Expr {
                expr,
                alias: Some(c.name.clone()),
            }
        })
        .collect();
    SelectStmt {
        ctes: Vec::new(),
        xml_namespaces: Vec::new(),
        body: SetExpr::Query(QuerySpec {
            distinct: false,
            top: top.cloned(),
            projection,
            into: None,
            from: eff_from,
            where_clause: where_clause.clone(),
            group_by: Vec::new(),
            group_by_sets: None,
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
    }
}

fn split_top_level_csv(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut in_sq = false;
    let mut in_dq = false;
    let mut start = 0usize;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' && !in_dq {
            in_sq = !in_sq;
        } else if b == b'"' && !in_sq {
            in_dq = !in_dq;
        } else if !in_sq && !in_dq {
            match b {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    parts.push(s[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    if start <= s.len() {
        parts.push(s[start..].trim());
    }
    parts
}

fn resolve_expr_hint(expr_sql: &str, params: &[SqlValue]) -> Option<String> {
    let bytes = expr_sql.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'?' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1
                && let Ok(idx) = expr_sql[i + 1..j].parse::<usize>()
                && idx >= 1
                && let Some(val) = params.get(idx - 1)
            {
                return Some(if val.is_null() {
                    "NULL".to_string()
                } else {
                    val.to_display_string()
                });
            }
        }
    }
    let t = expr_sql.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.trim_matches('\'').to_string())
    }
}

fn extract_dup_key_hint(bound: &pockettsql_binder::BoundWrite, key_cols: &[String]) -> String {
    let sql = bound.sql.as_str();
    if let Some(val_pos) = sql.find(" VALUES ")
        && let Some(c_open) = sql[..val_pos].find('(')
        && let Some(c_close) = sql[..val_pos].rfind(')')
        && let Some(v_rel_open) = sql[val_pos..].find('(')
    {
        let col_slice = &sql[c_open + 1..c_close];
        let cols: Vec<String> = split_top_level_csv(col_slice)
            .into_iter()
            .map(|c| c.trim_matches('"').to_string())
            .collect();
        let after_v_open = &sql[val_pos + v_rel_open + 1..];
        let mut depth = 1usize;
        let mut end_idx = after_v_open.len();
        let mut in_sq = false;
        for (idx, b) in after_v_open.bytes().enumerate() {
            if b == b'\'' {
                in_sq = !in_sq;
            } else if !in_sq {
                if b == b'(' {
                    depth += 1;
                } else if b == b')' {
                    depth -= 1;
                    if depth == 0 {
                        end_idx = idx;
                        break;
                    }
                }
            }
        }
        let val_parts = split_top_level_csv(&after_v_open[..end_idx]);
        let mut hints = Vec::with_capacity(key_cols.len());
        for kc in key_cols {
            if let Some(pos) = cols.iter().position(|c| c.eq_ignore_ascii_case(kc))
                && let Some(vexpr) = val_parts.get(pos)
                && let Some(h) = resolve_expr_hint(vexpr, &bound.params)
            {
                hints.push(h);
            }
        }
        if !hints.is_empty() {
            return hints.join(", ");
        }
    }
    if let Some(set_pos) = sql.find(" SET ") {
        let end_set = sql[set_pos..].find(" WHERE ").map(|w| set_pos + w).unwrap_or(sql.len());
        let set_parts = split_top_level_csv(&sql[set_pos + 5..end_set]);
        let mut hints = Vec::with_capacity(key_cols.len());
        for kc in key_cols {
            for assign in &set_parts {
                if let Some((lhs, rhs)) = assign.split_once('=')
                    && lhs.trim().trim_matches('"').eq_ignore_ascii_case(kc)
                    && let Some(h) = resolve_expr_hint(rhs, &bound.params)
                {
                    hints.push(h);
                }
            }
        }
        if !hints.is_empty() {
            return hints.join(", ");
        }
    }
    String::new()
}

pub(crate) fn render_tsql_literal(val: &SqlValue) -> String {
    match val {
        SqlValue::Null => "NULL".into(),
        SqlValue::Bit(b) => if *b { "1" } else { "0" }.into(),
        SqlValue::TinyInt(v) => v.to_string(),
        SqlValue::SmallInt(v) => v.to_string(),
        SqlValue::Int(v) => v.to_string(),
        SqlValue::BigInt(v) => v.to_string(),
        SqlValue::Real(f) => {
            if f.is_finite() {
                format!("{f}")
            } else {
                "NULL".into()
            }
        }
        SqlValue::Float(f) => {
            if f.is_finite() {
                format!("{f}")
            } else {
                "NULL".into()
            }
        }
        SqlValue::Decimal(d) => d.to_string(),
        SqlValue::String(s) => format!("N'{}'", s.replace('\'', "''")),
        SqlValue::Binary(b) => {
            if b.is_empty() {
                "0x".into()
            } else {
                let mut out = String::with_capacity(2 + b.len() * 2);
                out.push_str("0x");
                for byte in b {
                    use std::fmt::Write;
                    let _ = write!(&mut out, "{byte:02X}");
                }
                out
            }
        }
        SqlValue::Guid(g) => format!("'{}'", pockettsql_types::format_guid_upper(g)),
        SqlValue::Date(d) => format!("'{}'", d.format("%Y-%m-%d")),
        SqlValue::DateTime2(dt) => format!("'{}'", dt.format("%Y-%m-%d %H:%M:%S%.6f")),
        SqlValue::DateTimeOffset { dt, offset_minutes } => {
            let sign = if *offset_minutes < 0 { '-' } else { '+' };
            let abs = offset_minutes.abs();
            format!(
                "'{} {}{:02}:{:02}'",
                dt.format("%Y-%m-%d %H:%M:%S%.6f"),
                sign,
                abs / 60,
                abs % 60
            )
        }
        SqlValue::Variant { value, .. } => render_tsql_literal(value),
    }
}

fn split_top_level_param_decls(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_sq = false;
    let mut start = 0usize;
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => in_sq = !in_sq,
            b'(' if !in_sq => depth += 1,
            b')' if !in_sq => depth = (depth - 1).max(0),
            b',' if !in_sq && depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < s.len() {
        out.push(s[start..].trim());
    }
    out
}

fn collect_crypto_tables_from_factor(
    sess: &Session,
    factor: &TableFactor,
    db_id: u32,
    out: &mut Vec<(Option<String>, TableMeta, HashMap<String, ColumnCryptoMeta>)>,
) {
    if let TableFactor::Table { name, alias, .. } = factor {
        let schema = name.schema_name().unwrap_or("dbo");
        let tname = name.table_name();
        if let Ok(Some(tm)) = find_table(&sess.conn, schema, tname)
            && let Ok(cmap) = pockettsql_catalog::tde::load_table_column_crypto_map(
                &sess.conn,
                db_id,
                tm.object_id,
            )
            && !cmap.is_empty()
        {
            let qual = alias.as_deref().unwrap_or(tname).to_ascii_lowercase();
            out.push((Some(qual), tm, cmap));
        }
    }
}

fn collect_crypto_tables_from_tref(
    sess: &Session,
    tr: &pockettsql_parser::TableRef,
    db_id: u32,
    out: &mut Vec<(Option<String>, TableMeta, HashMap<String, ColumnCryptoMeta>)>,
) {
    collect_crypto_tables_from_factor(sess, &tr.factor, db_id, out);
    for j in &tr.joins {
        collect_crypto_tables_from_factor(sess, &j.right, db_id, out);
    }
}

fn find_crypto_in_maps(
    maps: &[(Option<String>, TableMeta, HashMap<String, ColumnCryptoMeta>)],
    qual: Option<&str>,
    col_name: &str,
) -> Option<ColumnCryptoMeta> {
    let key = col_name.to_ascii_lowercase();
    for (qopt, tm, cmap) in maps {
        let qmatch = match qual {
            Some(q) => {
                qopt.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(q))
                    || tm.table_name.eq_ignore_ascii_case(q)
            }
            None => true,
        };
        if qmatch && let Some(cm) = cmap.get(&key) {
            return Some(cm.clone());
        }
    }
    None
}

fn extract_col_ref(expr: &Expr) -> Option<(Option<&str>, &str)> {
    match expr {
        Expr::Ident(id) => Some((None, id.as_str())),
        Expr::CompoundIdent(parts) if parts.len() >= 2 => {
            Some((Some(parts[parts.len() - 2].as_str()), parts[parts.len() - 1].as_str()))
        }
        _ => None,
    }
}

fn collect_param_crypto_from_expr(
    expr: &Expr,
    maps: &[(Option<String>, TableMeta, HashMap<String, ColumnCryptoMeta>)],
    out: &mut HashMap<String, ColumnCryptoMeta>,
) {
    match expr {
        Expr::BinaryOp { left, right, .. } => {
            if let (Some((q, cname)), Expr::Var(vname)) =
                (extract_col_ref(left), right.as_ref())
            {
                if let Some(cm) = find_crypto_in_maps(maps, q, cname) {
                    out.insert(vname.to_ascii_lowercase(), cm);
                }
            } else if let (Expr::Var(vname), Some((q, cname))) =
                (left.as_ref(), extract_col_ref(right))
                && let Some(cm) = find_crypto_in_maps(maps, q, cname)
            {
                out.insert(vname.to_ascii_lowercase(), cm);
            }
            collect_param_crypto_from_expr(left, maps, out);
            collect_param_crypto_from_expr(right, maps, out);
        }
        Expr::Unary { expr: inner, .. } => {
            collect_param_crypto_from_expr(inner, maps, out);
        }
        Expr::InList {
            expr: target, list, ..
        } => {
            if let Some((q, cname)) = extract_col_ref(target)
                && let Some(cm) = find_crypto_in_maps(maps, q, cname)
            {
                for item in list {
                    if let Expr::Var(vname) = item {
                        out.insert(vname.to_ascii_lowercase(), cm.clone());
                    }
                }
            }
        }
        _ => {}
    }
}

impl Session {
    fn attach_scalar_udf_hook(&self) {
        register_scalar_udf_hook(
            &self.conn,
            self.session_id,
            Arc::clone(&self.runtime),
            self.parse_cache.clone(),
        );
    }
}

thread_local! {
    static SCALAR_UDF_DEPTH: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

struct UdfDepthGuard;

impl UdfDepthGuard {
    fn enter() -> Result<Self, String> {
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

fn register_scalar_udf_hook(
    conn: &Connection,
    session_id: u64,
    runtime: Arc<RwLock<SessionRuntimeInfo>>,
    parse_cache: ParseCache,
) {
    let rt_scalar = Arc::clone(&runtime);
    let pc_scalar = parse_cache.clone();
    let _ = conn.create_scalar_function(
        "tsql_eval_scalar_udf",
        -1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8,
        move |ctx| {
            if ctx.len() < 2 {
                return Err(rusqlite::Error::UserFunctionError(
                    "tsql_eval_scalar_udf requires schema and function name".into(),
                ));
            }
            let _depth_guard = UdfDepthGuard::enter()
                .map_err(|msg| rusqlite::Error::UserFunctionError(msg.into()))?;
            let depth = SCALAR_UDF_DEPTH.with(|d| d.get()) as i32;
            let schema: String = ctx.get(0)?;
            let fn_name: String = ctx.get(1)?;
            let mut raw_args = Vec::with_capacity(ctx.len() - 2);
            for i in 2..ctx.len() {
                raw_args.push(rusqlite::types::Value::from(ctx.get_raw(i)));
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
                    format!("TSQL_ERR_{}_{}_{}:{}", e.number, e.severity, e.state, e.message).into(),
                )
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
            let _depth_guard = UdfDepthGuard::enter()
                .map_err(|msg| rusqlite::Error::UserFunctionError(msg.into()))?;
            let depth = SCALAR_UDF_DEPTH.with(|d| d.get()) as i32;
            let schema: String = ctx.get(0)?;
            let fn_name: String = ctx.get(1)?;
            let mut raw_args = Vec::with_capacity(ctx.len() - 2);
            for i in 2..ctx.len() {
                raw_args.push(rusqlite::types::Value::from(ctx.get_raw(i)));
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
                    format!("TSQL_ERR_{}_{}_{}:{}", e.number, e.severity, e.state, e.message).into(),
                )
            })
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn bind_and_run_udf<'c>(
    conn: &'c Connection,
    session_id: u64,
    runtime: &'c Arc<RwLock<SessionRuntimeInfo>>,
    params: &[ProcParam],
    raw_args: &[rusqlite::types::Value],
    return_type: SqlType,
    nestlevel: i32,
    init_table_vars: HashMap<String, (Vec<ColumnDef>, Vec<Vec<SqlValue>>)>,
    body: &[Stmt],
) -> Result<(FlowSignal, ScalarUdfVm<'c>), SqlError> {
    let mut vars: HashMap<String, (SqlType, SqlValue)> = HashMap::new();
    for (i, p) in params.iter().enumerate() {
        let (eff_ty, _) = resolve_sql_type_alias(conn, &p.sql_type)?;
        let coerced = match raw_args.get(i) {
            Some(v) => {
                let sql_val =
                    sqlite_value_to_sql_value(rusqlite::types::ValueRef::from(v), &eff_ty)?;
                coerce_value(sql_val, &eff_ty)?
            }
            None => SqlValue::Null,
        };
        vars.insert(p.name.to_ascii_lowercase(), (eff_ty, coerced));
    }
    let login_name = runtime.read().login_name.clone();
    let mut vm = ScalarUdfVm {
        conn,
        session_id,
        runtime,
        login_name,
        vars,
        table_vars: init_table_vars,
        cursors: HashMap::new(),
        fetch_status: -1,
        rowcount: 0,
        last_error: 0,
        last_catch_error: None,
        return_type,
        nestlevel,
    };
    vm.hoist_declares(body);
    let sig = vm.exec_stmt_list(body)?;
    Ok((sig, vm))
}

fn load_parsed_udf(
    conn: &Connection,
    parse_cache: &ParseCache,
    schema: &str,
    fn_name: &str,
    expected_kind: &str,
) -> Result<(i64, ParsedBatchEntry), SqlError> {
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
        return Ok((m.object_id, cached));
    }
    let entry = build_parsed_batch_entry(parse_batches(&m.definition)?);
    if m.definition.len() <= 8192 {
        parse_cache.insert(&m.definition, entry.clone());
    }
    Ok((m.object_id, entry))
}

#[allow(clippy::too_many_arguments)]
fn eval_scalar_udf_on_conn(
    conn: &Connection,
    session_id: u64,
    runtime: &Arc<RwLock<SessionRuntimeInfo>>,
    parse_cache: &ParseCache,
    schema: &str,
    fn_name: &str,
    raw_args: &[rusqlite::types::Value],
    nestlevel: i32,
) -> Result<rusqlite::types::Value, SqlError> {
    let (oid, parsed) = load_parsed_udf(conn, parse_cache, schema, fn_name, "FN").map_err(|_| {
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

    let prev_proc_id = {
        let mut rt = runtime.write();
        let prev = rt.proc_id;
        rt.proc_id = oid;
        prev
    };
    let run_res = bind_and_run_udf(
        conn,
        session_id,
        runtime,
        &cf.params,
        raw_args,
        return_type.clone(),
        nestlevel,
        HashMap::new(),
        body,
    );
    runtime.write().proc_id = prev_proc_id;
    let (sig, _) = run_res?;
    let (eff_ret_ty, _) = resolve_sql_type_alias(conn, return_type)?;
    match sig {
        FlowSignal::Return(Some(v)) => {
            let coerced = coerce_value(v, &eff_ret_ty)?;
            Ok(sql_value_to_sqlite_param(&coerced))
        }
        _ => Ok(rusqlite::types::Value::Null),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_mstvf_json_on_conn(
    conn: &Connection,
    session_id: u64,
    runtime: &Arc<RwLock<SessionRuntimeInfo>>,
    parse_cache: &ParseCache,
    schema: &str,
    fn_name: &str,
    raw_args: &[rusqlite::types::Value],
    nestlevel: i32,
) -> Result<String, SqlError> {
    let (oid, parsed) = load_parsed_udf(conn, parse_cache, schema, fn_name, "TF")?;
    let Some(Stmt::CreateFunction(cf)) = parsed.batches.first().and_then(|b| b.statements.first())
    else {
        return Err(SqlError::internal(format!(
            "Invalid definition for MSTVF '{schema}.{fn_name}'"
        )));
    };
    let FunctionKind::MultiStatementTable {
        return_var,
        columns,
        body,
        ..
    } = &cf.kind
    else {
        return Err(SqlError::internal(format!(
            "Function '{schema}.{fn_name}' is not a multi-statement table-valued function"
        )));
    };

    let ret_key = normalize_tv_name(return_var);
    let mut init_tvs = HashMap::new();
    init_tvs.insert(ret_key.clone(), (columns.clone(), Vec::new()));

    let prev_proc_id = {
        let mut rt = runtime.write();
        let prev = rt.proc_id;
        rt.proc_id = oid;
        prev
    };
    let run_res = bind_and_run_udf(
        conn,
        session_id,
        runtime,
        &cf.params,
        raw_args,
        SqlType::Int,
        nestlevel,
        init_tvs,
        body,
    );
    runtime.write().proc_id = prev_proc_id;
    let (_, mut vm) = run_res?;

    let (_, rows) = vm.table_vars.remove(&ret_key).unwrap_or_default();
    let json_rows: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|row| {
            serde_json::Value::Array(
                row.into_iter()
                    .map(sql_value_to_mstvf_json_cell)
                    .collect(),
            )
        })
        .collect();
    Ok(serde_json::Value::Array(json_rows).to_string())
}

fn normalize_tv_name(raw: &str) -> String {
    let t = raw.trim().trim_start_matches('@').to_ascii_lowercase();
    format!("@{t}")
}

fn resolve_tv_target_key(target: &ObjectName, from: &[TableRef]) -> String {
    if target.table_name().starts_with('@') {
        return normalize_tv_name(target.table_name());
    }
    let want = target.table_name();
    for tr in from {
        let factors = std::iter::once(&tr.factor).chain(tr.joins.iter().map(|j| &j.right));
        for f in factors {
            if let TableFactor::Table { name, alias, .. } = f
                && alias
                    .as_deref()
                    .is_some_and(|a| a.eq_ignore_ascii_case(want))
            {
                return normalize_tv_name(name.table_name());
            }
        }
    }
    normalize_tv_name(want)
}

fn sql_value_to_mstvf_json_cell(val: SqlValue) -> serde_json::Value {
    let hex_str = |bytes: &[u8]| -> String {
        use std::fmt::Write;
        let mut s = String::with_capacity(24 + bytes.len() * 2);
        s.push_str("__POCKETTSQL_BLOB_HEX_V1__:");
        for b in bytes {
            let _ = write!(s, "{b:02x}");
        }
        s
    };
    match val {
        SqlValue::Null => serde_json::Value::Null,
        SqlValue::Bit(b) => serde_json::Value::Number(i64::from(b).into()),
        SqlValue::TinyInt(v) => serde_json::Value::Number(v.into()),
        SqlValue::SmallInt(v) => serde_json::Value::Number(v.into()),
        SqlValue::Int(v) => serde_json::Value::Number(v.into()),
        SqlValue::BigInt(v) => serde_json::Value::Number(v.into()),
        SqlValue::Real(f) => serde_json::Number::from_f64(f as f64)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        SqlValue::Float(f) => serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        SqlValue::Guid(g) => serde_json::Value::String(hex_str(&g)),
        SqlValue::Binary(b) => serde_json::Value::String(hex_str(&b)),
        other => serde_json::Value::String(other.to_display_string()),
    }
}

type UdfCursorState = Option<(Vec<Vec<SqlValue>>, isize)>;

struct ScalarUdfVm<'c> {
    conn: &'c Connection,
    session_id: u64,
    runtime: &'c Arc<RwLock<SessionRuntimeInfo>>,
    login_name: String,
    vars: HashMap<String, (SqlType, SqlValue)>,
    table_vars: HashMap<String, (Vec<ColumnDef>, Vec<Vec<SqlValue>>)>,
    cursors: HashMap<String, (SelectStmt, UdfCursorState)>,
    fetch_status: i32,
    rowcount: i32,
    last_error: i32,
    last_catch_error: Option<SqlError>,
    return_type: SqlType,
    nestlevel: i32,
}

impl SessionVarsView for ScalarUdfVm<'_> {
    fn get_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
        self.vars.get(&name.to_ascii_lowercase()).cloned()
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
            "TRANCOUNT" => Some((SqlType::Int, SqlValue::Int(0))),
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
        &self.login_name
    }

    fn compat_level(&self) -> i32 {
        self.runtime.read().compat_level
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

fn map_sqlite_err_simple(err: rusqlite::Error) -> SqlError {
    let msg = err.to_string();
    if let Some(pos) = msg.find("TSQL_ERR_") {
        let after = &msg[pos + "TSQL_ERR_".len()..];
        if let Some((head, rest)) = after.split_once(':') {
            let parts: Vec<&str> = head.split('_').collect();
            if let Some(code) = parts.first().and_then(|s| s.parse::<i32>().ok()) {
                let sev = parts.get(1).and_then(|s| s.parse::<u8>().ok()).unwrap_or(16);
                let state = parts.get(2).and_then(|s| s.parse::<u8>().ok()).unwrap_or(1);
                return SqlError::new(code, sev, state, rest.trim());
            }
        }
    }
    SqlError::internal(msg)
}

impl ScalarUdfVm<'_> {
    fn hoist_declares(&mut self, stmts: &[Stmt]) {
        for s in stmts {
            match s {
                Stmt::Declare(decls) => {
                    for d in decls {
                        if let Some(tt_obj) = &d.table_type {
                            if let Some(cols) = resolve_table_type_cols(self.conn, tt_obj).ok().flatten() {
                                self.table_vars
                                    .entry(normalize_tv_name(&d.name))
                                    .or_insert_with(|| (cols, Vec::new()));
                            } else if let Some(base_ty) = resolve_alias_obj_on_conn(self.conn, tt_obj).ok().flatten() {
                                self.vars
                                    .entry(d.name.to_ascii_lowercase())
                                    .or_insert_with(|| (base_ty, SqlValue::Null));
                            }
                        } else {
                            let base_ty = resolve_sql_type_alias(self.conn, &d.sql_type)
                                .map(|(t, _)| t)
                                .unwrap_or_else(|_| d.sql_type.clone());
                            self.vars
                                .entry(d.name.to_ascii_lowercase())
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
                    self.hoist_declares(std::slice::from_ref(then_branch.as_ref()));
                    if let Some(eb) = else_branch {
                        self.hoist_declares(std::slice::from_ref(eb.as_ref()));
                    }
                }
                Stmt::While { body, .. } => {
                    self.hoist_declares(std::slice::from_ref(body.as_ref()));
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

    fn run_query(&self, sel: &SelectStmt) -> Result<ResultSet, SqlError> {
        let tv_sel = if self.table_vars.is_empty() {
            None
        } else {
            Some(rewrite_select_for_tv(sel, &self.table_vars, None))
        };
        self.run_query_raw(tv_sel.as_ref().unwrap_or(sel))
    }

    fn run_query_raw(&self, sel: &SelectStmt) -> Result<ResultSet, SqlError> {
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

    fn eval_expr(&self, expr: &Expr, expected: Option<&SqlType>) -> Result<SqlValue, SqlError> {
        let eff_expr = if self.table_vars.is_empty() {
            expr.clone()
        } else {
            rewrite_expr_for_tv(expr, &self.table_vars)
        };
        let sel = SelectStmt {
            ctes: Vec::new(),
            xml_namespaces: Vec::new(),
            body: SetExpr::Query(QuerySpec {
                distinct: false,
                top: None,
                projection: vec![SelectItem::Expr {
                    expr: eff_expr,
                    alias: None,
                }],
                into: None,
                from: Vec::new(),
                where_clause: None,
                group_by: Vec::new(),
                group_by_sets: None,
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
        let bound = bind_select(&sel, self.conn, self)?;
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

    fn eval_condition(&self, cond: &Expr) -> Result<bool, SqlError> {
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

    fn exec_stmt_list(&mut self, stmts: &[Stmt]) -> Result<FlowSignal, SqlError> {
        let mut pc = 0usize;
        while pc < stmts.len() {
            match self.exec_stmt(&stmts[pc])? {
                FlowSignal::None => {
                    pc += 1;
                }
                FlowSignal::Goto(target) => {
                    if let Some(pos) = stmts
                        .iter()
                        .position(|st| matches!(st, Stmt::Label(l) if l.eq_ignore_ascii_case(&target)))
                    {
                        pc = pos + 1;
                    } else {
                        return Ok(FlowSignal::Goto(target));
                    }
                }
                sig => return Ok(sig),
            }
        }
        Ok(FlowSignal::None)
    }

    fn exec_stmt(&mut self, stmt: &Stmt) -> Result<FlowSignal, SqlError> {
        match stmt {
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
                        if let Some(cols) = resolve_table_type_cols(self.conn, tt_obj)? {
                            self.table_vars
                                .entry(normalize_tv_name(&d.name))
                                .or_insert_with(|| (cols, Vec::new()));
                            continue;
                        }
                        if let Some(base_ty) = resolve_alias_obj_on_conn(self.conn, tt_obj)? {
                            let val = if let Some(expr) = &d.init {
                                self.eval_expr(expr, Some(&base_ty))?
                            } else {
                                SqlValue::Null
                            };
                            self.vars
                                .insert(d.name.to_ascii_lowercase(), (base_ty, val));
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
                        .insert(d.name.to_ascii_lowercase(), (eff_ty, val));
                }
                Ok(FlowSignal::None)
            }
            Stmt::SetVar { name, op, value } => {
                let key = name.to_ascii_lowercase();
                let Some((ty, cur)) = self.vars.get(&key).cloned() else {
                    return Err(SqlError::undeclared_variable(&format!("@{name}")));
                };
                let rhs = self.eval_expr(value, Some(&ty))?;
                let next = apply_assign_op(*op, cur, rhs, &ty)?;
                self.vars.insert(key, (ty, next));
                Ok(FlowSignal::None)
            }
            Stmt::SelectAssign(sa) => {
                let assigned_names: Vec<String> = sa
                    .assignments
                    .iter()
                    .map(|(n, _, _)| n.to_ascii_lowercase())
                    .collect();
                let is_self_ref = !sa.from.is_empty()
                    && sa
                        .assignments
                        .iter()
                        .any(|(_, _, e)| expr_references_any_var(e, &assigned_names));
                if is_self_ref {
                    for (var_name, _, _) in &sa.assignments {
                        if !self.vars.contains_key(&var_name.to_ascii_lowercase()) {
                            return Err(SqlError::undeclared_variable(&format!("@{var_name}")));
                        }
                    }
                    let mut col_proj: Vec<Expr> = Vec::new();
                    let rewritten_rhs: Vec<Expr> = sa
                        .assignments
                        .iter()
                        .map(|(_, _, e)| {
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
                            having: sa.having.clone(),
                            window_defs: Vec::new(),
                        }),
                        order_by: sa.order_by.clone(),
                        offset: sa.offset.clone(),
                        fetch: sa.fetch.clone(),
                        for_json: None,
                        for_xml: None,
                        max_recursion: None,
                        query_hints: Default::default(),
                    };
                    let rs = self.run_query(&sel)?;
                    self.rowcount = rs.rows.len() as i32;
                    let loop_res: Result<(), SqlError> = (|| {
                        for row in rs.rows {
                            for (idx, val) in row.into_iter().enumerate() {
                                let tk = format!("__sa_{idx}");
                                self.vars.insert(tk, (val.default_type(), val));
                            }
                            for ((var_name, op, _), rw_e) in
                                sa.assignments.iter().zip(rewritten_rhs.iter())
                            {
                                let key = var_name.to_ascii_lowercase();
                                let Some((ty, cur)) = self.vars.get(&key).cloned() else {
                                    return Err(SqlError::undeclared_variable(&format!(
                                        "@{var_name}"
                                    )));
                                };
                                let rhs = self.eval_expr(rw_e, Some(&ty))?;
                                let next = apply_assign_op(*op, cur, rhs, &ty)?;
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
                    .map(|(_, _, e)| SelectItem::Expr {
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
                        having: sa.having.clone(),
                        window_defs: Vec::new(),
                    }),
                    order_by: sa.order_by.clone(),
                    offset: sa.offset.clone(),
                    fetch: sa.fetch.clone(),
                    for_json: None,
                    for_xml: None,
                    max_recursion: None,
                    query_hints: Default::default(),
                };
                let rs = self.run_query(&sel)?;
                self.rowcount = rs.rows.len() as i32;
                for row in rs.rows {
                    for ((var_name, op, _), val) in sa.assignments.iter().zip(row.into_iter()) {
                        let key = var_name.to_ascii_lowercase();
                        let Some((ty, cur)) = self.vars.get(&key).cloned() else {
                            return Err(SqlError::undeclared_variable(&format!("@{var_name}")));
                        };
                        let coerced = coerce_value(val, &ty)?;
                        let next = apply_assign_op(*op, cur, coerced, &ty)?;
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
                if self.eval_condition(condition)? {
                    self.exec_stmt(then_branch)
                } else if let Some(el) = else_branch {
                    self.exec_stmt(el)
                } else {
                    Ok(FlowSignal::None)
                }
            }
            Stmt::While { condition, body } => {
                let mut iter_count = 0usize;
                while self.eval_condition(condition)? {
                    iter_count += 1;
                    if iter_count > 1_000_000 {
                        return Err(SqlError::internal("WHILE loop iteration limit exceeded."));
                    }
                    match self.exec_stmt(body)? {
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
                        let key = vname.to_ascii_lowercase();
                        if let Some((ty, _)) = self.vars.get(&key).cloned() {
                            let coerced = coerce_value(reg_val, &ty)?;
                            self.vars.insert(key, (ty, coerced));
                        }
                    }
                    if let Some(rv) = &exec_stmt.return_var {
                        let key = rv.to_ascii_lowercase();
                        let ty = self
                            .vars
                            .get(&key)
                            .map(|(t, _)| t.clone())
                            .unwrap_or(SqlType::Int);
                        self.vars.insert(key, (ty, SqlValue::Int(0)));
                    }
                    return Ok(FlowSignal::None);
                }
                Err(SqlError::internal(format!(
                    "EXEC '{pname}' is not permitted inside a scalar UDF."
                )))
            }
            Stmt::DeclareTable { name, columns, .. } => {
                self.table_vars
                    .insert(normalize_tv_name(name), (columns.clone(), Vec::new()));
                Ok(FlowSignal::None)
            }
            Stmt::Insert(ins) => {
                let tv_key = normalize_tv_name(ins.table.table_name());
                let cols_def = self
                    .table_vars
                    .get(&tv_key)
                    .map(|(c, _)| c.clone())
                    .ok_or_else(|| SqlError::invalid_object(&ins.table.display()))?;
                let col_indices: Vec<usize> = if ins.columns.is_empty() {
                    (0..cols_def.len()).collect()
                } else {
                    let mut idxs = Vec::with_capacity(ins.columns.len());
                    for cname in &ins.columns {
                        let pos = cols_def
                            .iter()
                            .position(|c| c.name.eq_ignore_ascii_case(cname))
                            .ok_or_else(|| SqlError::invalid_column(cname))?;
                        idxs.push(pos);
                    }
                    idxs
                };
                let mut appended = Vec::new();
                match &ins.source {
                    pockettsql_parser::InsertSource::Values(val_rows) => {
                        for vrow in val_rows {
                            let mut full = vec![SqlValue::Null; cols_def.len()];
                            for (&ci, expr) in col_indices.iter().zip(vrow.iter()) {
                                let v = self.eval_expr(expr, Some(&cols_def[ci].sql_type))?;
                                full[ci] = v;
                            }
                            appended.push(full);
                        }
                    }
                    pockettsql_parser::InsertSource::Select(sel) => {
                        let rs = self.run_query(sel)?;
                        for rrow in rs.rows {
                            let mut full = vec![SqlValue::Null; cols_def.len()];
                            for (&ci, val) in col_indices.iter().zip(rrow.into_iter()) {
                                full[ci] = coerce_value(val, &cols_def[ci].sql_type)?;
                            }
                            appended.push(full);
                        }
                    }
                    pockettsql_parser::InsertSource::DefaultValues => {
                        appended.push(vec![SqlValue::Null; cols_def.len()]);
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
                        ((appended.len() as f64) * (n as f64) / 100.0).ceil().max(0.0) as usize
                    } else {
                        n.max(0) as usize
                    };
                    appended.truncate(keep);
                }
                self.rowcount = appended.len() as i32;
                if let Some((_, rows_vec)) = self.table_vars.get_mut(&tv_key) {
                    rows_vec.extend(appended);
                }
                Ok(FlowSignal::None)
            }
            Stmt::Update(upd) => {
                let tv_key = resolve_tv_target_key(&upd.target, &upd.from);
                let Some((cols_def, _)) = self.table_vars.get(&tv_key).cloned() else {
                    return Err(SqlError::invalid_object(&upd.target.display()));
                };
                let mut target_col_indices = Vec::with_capacity(upd.assignments.len());
                let mut proj = vec![SelectItem::Expr {
                    expr: Expr::Ident("__tv_idx".into()),
                    alias: Some("__tv_idx".into()),
                }];
                for (cname, rhs_expr) in &upd.assignments {
                    let pos = cols_def
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(cname))
                        .ok_or_else(|| SqlError::invalid_column(cname))?;
                    target_col_indices.push(pos);
                    proj.push(SelectItem::Expr {
                        expr: rhs_expr.clone(),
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
                let rw = rewrite_select_for_tv(&sel, &self.table_vars, Some(&tv_key));
                let rs = self.run_query_raw(&rw)?;
                let mut updated = 0i32;
                if let Some((_, rows_vec)) = self.table_vars.get_mut(&tv_key) {
                    for row in rs.rows {
                        let Some(idx) = row
                            .first()
                            .and_then(|v| v.as_i64().ok().flatten())
                            .and_then(|i| usize::try_from(i).ok())
                        else {
                            continue;
                        };
                        if let Some(target_row) = rows_vec.get_mut(idx) {
                            for (&col_pos, val) in target_col_indices.iter().zip(row.iter().skip(1))
                            {
                                target_row[col_pos] =
                                    coerce_value(val.clone(), &cols_def[col_pos].sql_type)?;
                            }
                            updated += 1;
                        }
                    }
                }
                self.rowcount = updated;
                Ok(FlowSignal::None)
            }
            Stmt::Delete(del) => {
                let tv_key = resolve_tv_target_key(&del.target, &del.from);
                if !self.table_vars.contains_key(&tv_key) {
                    return Err(SqlError::invalid_object(&del.target.display()));
                }
                if del.where_clause.is_none() && del.from.is_empty() && del.top.is_none() {
                    if let Some((_, rows_vec)) = self.table_vars.get_mut(&tv_key) {
                        self.rowcount = rows_vec.len() as i32;
                        rows_vec.clear();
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
                            expr: Expr::Ident("__tv_idx".into()),
                            alias: Some("__tv_idx".into()),
                        }],
                        into: None,
                        from: eff_from,
                        where_clause: del.where_clause.clone(),
                        group_by: Vec::new(),
                        group_by_sets: None,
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
                if let Some((_, rows_vec)) = self.table_vars.get_mut(&tv_key) {
                    let mut idx = 0usize;
                    let mut removed = 0i32;
                    rows_vec.retain(|_| {
                        let keep = !to_del.contains(&idx);
                        idx += 1;
                        if !keep {
                            removed += 1;
                        }
                        keep
                    });
                    self.rowcount = removed;
                }
                Ok(FlowSignal::None)
            }
            Stmt::DeclareCursor { name, query, .. } => {
                self.cursors
                    .insert(name.to_ascii_lowercase(), (*query.clone(), None));
                Ok(FlowSignal::None)
            }
            Stmt::OpenCursor { name, .. } => {
                let key = name.to_ascii_lowercase();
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
                let key = name.to_ascii_lowercase();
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
                    for (vname, val) in into_vars.iter().zip(vals.into_iter()) {
                        let vkey = vname.to_ascii_lowercase();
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
                let key = name.to_ascii_lowercase();
                if let Some((_, st)) = self.cursors.get_mut(&key) {
                    *st = None;
                }
                Ok(FlowSignal::None)
            }
            Stmt::DeallocateCursor { name, .. } => {
                self.cursors.remove(&name.to_ascii_lowercase());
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

fn resolve_table_type_cols(
    conn: &Connection,
    tt_obj: &ObjectName,
) -> Result<Option<Vec<ColumnDef>>, SqlError> {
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
        Ok(Some(ct.columns.clone()))
    } else {
        Ok(None)
    }
}

fn sql_value_to_expr(v: &SqlValue) -> Expr {
    match v {
        SqlValue::Null => Expr::Null,
        SqlValue::Bit(b) => Expr::Int(if *b { "1" } else { "0" }.into()),
        SqlValue::TinyInt(n) => Expr::Int(n.to_string()),
        SqlValue::SmallInt(n) => Expr::Int(n.to_string()),
        SqlValue::Int(n) => Expr::Int(n.to_string()),
        SqlValue::BigInt(n) => Expr::Int(n.to_string()),
        SqlValue::Real(f) => Expr::Float(f.to_string()),
        SqlValue::Float(f) => Expr::Float(f.to_string()),
        SqlValue::Decimal(d) => Expr::Float(d.to_string()),
        SqlValue::Binary(b) => Expr::Binary(b.clone()),
        other => Expr::String {
            value: other.to_display_string(),
            is_unicode: true,
        },
    }
}

fn rewrite_select_for_tv(
    sel: &SelectStmt,
    tvs: &HashMap<String, (Vec<ColumnDef>, Vec<Vec<SqlValue>>)>,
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

fn rewrite_expr_for_tv(
    e: &Expr,
    tvs: &HashMap<String, (Vec<ColumnDef>, Vec<Vec<SqlValue>>)>,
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
        } => Expr::MethodCall {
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

fn rewrite_set_expr_for_tv(
    se: &SetExpr,
    tvs: &HashMap<String, (Vec<ColumnDef>, Vec<Vec<SqlValue>>)>,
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
                .map(|tr| pockettsql_parser::TableRef {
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
                })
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

fn rewrite_factor_for_tv(
    tf: &TableFactor,
    tvs: &HashMap<String, (Vec<ColumnDef>, Vec<Vec<SqlValue>>)>,
    inject_idx_for: Option<&str>,
) -> TableFactor {
    match tf {
        TableFactor::Table { name, alias, .. } if name.parts.len() == 1 => {
            let tv_key = normalize_tv_name(name.table_name());
            let Some((cols_def, rows_vec)) = tvs.get(&tv_key) else {
                return tf.clone();
            };
            let qual = alias
                .clone()
                .unwrap_or_else(|| name.table_name().to_string());
            let add_idx = inject_idx_for.is_some_and(|k| k == tv_key);
            if rows_vec.is_empty() {
                let mut proj = Vec::new();
                if add_idx {
                    proj.push(SelectItem::Expr {
                        expr: Expr::Cast {
                            expr: Box::new(Expr::Null),
                            sql_type: SqlType::Int,
                            is_try: false,
                        },
                        alias: Some("__tv_idx".into()),
                    });
                }
                for c in cols_def {
                    proj.push(SelectItem::Expr {
                        expr: Expr::Cast {
                            expr: Box::new(Expr::Null),
                            sql_type: c.sql_type.clone(),
                            is_try: false,
                        },
                        alias: Some(c.name.clone()),
                    });
                }
                return TableFactor::Derived {
                    query: Box::new(SelectStmt {
                        ctes: Vec::new(),
                        xml_namespaces: Vec::new(),
                        body: SetExpr::Query(QuerySpec {
                            distinct: false,
                            top: None,
                            projection: proj,
                            into: None,
                            from: Vec::new(),
                            where_clause: Some(Expr::BinaryOp {
                                op: pockettsql_parser::BinaryOp::Eq,
                                left: Box::new(Expr::Int("1".into())),
                                right: Box::new(Expr::Int("0".into())),
                            }),
                            group_by: Vec::new(),
                            group_by_sets: None,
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
                    }),
                    alias: qual,
                    columns: Vec::new(),
                };
            }
            let mut col_names = Vec::new();
            if add_idx {
                col_names.push("__tv_idx".to_string());
            }
            for c in cols_def {
                col_names.push(c.name.clone());
            }
            let val_rows: Vec<Vec<Expr>> = rows_vec
                .iter()
                .enumerate()
                .map(|(idx, r)| {
                    let mut erow = Vec::with_capacity(col_names.len());
                    if add_idx {
                        erow.push(Expr::Int(idx.to_string()));
                    }
                    for v in r {
                        erow.push(sql_value_to_expr(v));
                    }
                    erow
                })
                .collect();
            TableFactor::Values {
                rows: val_rows,
                alias: qual,
                columns: col_names,
            }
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

fn render_positional_placeholders(template: &str, args: &[SqlValue]) -> String {
    if args.is_empty() {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len() + 32);
    let mut chars = template.chars().peekable();
    let mut in_sq = false;
    let mut arg_idx = 0usize;
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            out.push(ch);
            if in_sq && chars.peek() == Some(&'\'') {
                out.push('\'');
                chars.next();
            } else {
                in_sq = !in_sq;
            }
        } else if ch == '?' && !in_sq && arg_idx < args.len() {
            let lit = match &args[arg_idx] {
                SqlValue::Null => "NULL".to_string(),
                SqlValue::Bit(b) => if *b { "1" } else { "0" }.to_string(),
                SqlValue::TinyInt(n) => n.to_string(),
                SqlValue::SmallInt(n) => n.to_string(),
                SqlValue::Int(n) => n.to_string(),
                SqlValue::BigInt(n) => n.to_string(),
                SqlValue::Real(f) => f.to_string(),
                SqlValue::Float(f) => f.to_string(),
                SqlValue::Decimal(d) => d.to_string(),
                other => format!("N'{}'", other.to_display_string().replace('\'', "''")),
            };
            out.push_str(&lit);
            arg_idx += 1;
        } else {
            out.push(ch);
        }
    }
    out
}

fn decode_nclob_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        let u16s: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn expr_references_any_var(expr: &Expr, names: &[String]) -> bool {
    match expr {
        Expr::Var(v) => names.iter().any(|n| n.eq_ignore_ascii_case(v)),
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => expr_references_any_var(expr, names),
        Expr::Convert { expr, style, .. } => {
            expr_references_any_var(expr, names)
                || style.as_deref().is_some_and(|s| expr_references_any_var(s, names))
        }
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom { left, right, .. }
        | Expr::AtTimeZone { expr: left, tz: right } => {
            expr_references_any_var(left, names) || expr_references_any_var(right, names)
        }
        Expr::InList { expr, list, .. } => {
            expr_references_any_var(expr, names)
                || list.iter().any(|x| expr_references_any_var(x, names))
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_references_any_var(expr, names)
                || expr_references_any_var(low, names)
                || expr_references_any_var(high, names)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_references_any_var(expr, names)
                || expr_references_any_var(pattern, names)
                || escape.as_deref().is_some_and(|e| expr_references_any_var(e, names))
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand.as_deref().is_some_and(|o| expr_references_any_var(o, names))
                || when_clauses.iter().any(|(w, t)| {
                    expr_references_any_var(w, names) || expr_references_any_var(t, names)
                })
                || else_clause
                    .as_deref()
                    .is_some_and(|e| expr_references_any_var(e, names))
        }
        Expr::FunctionCall { args, .. } => args.iter().any(|a| match a {
            pockettsql_parser::FunctionArg::Expr(e) => expr_references_any_var(e, names),
            pockettsql_parser::FunctionArg::Star => false,
        }),
        Expr::MethodCall { target, args, .. } => {
            expr_references_any_var(target, names)
                || args.iter().any(|a| expr_references_any_var(a, names))
        }
        Expr::StaticMethodCall { args, .. } => {
            args.iter().any(|a| expr_references_any_var(a, names))
        }
        Expr::JsonObject { pairs, .. } => pairs
            .iter()
            .any(|(k, v)| expr_references_any_var(k, names) || expr_references_any_var(v, names)),
        Expr::JsonArray { items, .. } => items.iter().any(|x| expr_references_any_var(x, names)),
        _ => false,
    }
}

fn expr_needs_from_scope(expr: &Expr) -> bool {
    match expr {
        Expr::Ident(_)
        | Expr::CompoundIdent(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::QuantifiedCompare { .. }
        | Expr::FunctionCall { .. }
        | Expr::MethodCall { .. } => true,
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => expr_needs_from_scope(expr),
        Expr::Convert { expr, style, .. } => {
            expr_needs_from_scope(expr) || style.as_deref().is_some_and(expr_needs_from_scope)
        }
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom { left, right, .. }
        | Expr::AtTimeZone { expr: left, tz: right } => {
            expr_needs_from_scope(left) || expr_needs_from_scope(right)
        }
        Expr::InList { expr, list, .. } => {
            expr_needs_from_scope(expr) || list.iter().any(expr_needs_from_scope)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_needs_from_scope(expr)
                || expr_needs_from_scope(low)
                || expr_needs_from_scope(high)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_needs_from_scope(expr)
                || expr_needs_from_scope(pattern)
                || escape.as_deref().is_some_and(expr_needs_from_scope)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand.as_deref().is_some_and(expr_needs_from_scope)
                || when_clauses
                    .iter()
                    .any(|(w, t)| expr_needs_from_scope(w) || expr_needs_from_scope(t))
                || else_clause.as_deref().is_some_and(expr_needs_from_scope)
        }
        _ => false,
    }
}

fn extract_col_exprs_for_select_assign(
    expr: &Expr,
    assigned: &[String],
    col_proj: &mut Vec<Expr>,
) -> Expr {
    if !expr_references_any_var(expr, assigned) {
        if expr_needs_from_scope(expr) {
            let idx = col_proj.len();
            col_proj.push(expr.clone());
            return Expr::Var(format!("__sa_{idx}"));
        }
        return expr.clone();
    }
    match expr {
        Expr::Unary { op, expr: inner } => Expr::Unary {
            op: *op,
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
        },
        Expr::BinaryOp { op, left, right } => Expr::BinaryOp {
            op: *op,
            left: Box::new(extract_col_exprs_for_select_assign(left, assigned, col_proj)),
            right: Box::new(extract_col_exprs_for_select_assign(right, assigned, col_proj)),
        },
        Expr::IsNull { expr: inner, negated } => Expr::IsNull {
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
            negated: *negated,
        },
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Expr::IsDistinctFrom {
            left: Box::new(extract_col_exprs_for_select_assign(left, assigned, col_proj)),
            right: Box::new(extract_col_exprs_for_select_assign(right, assigned, col_proj)),
            negated: *negated,
        },
        Expr::InList {
            expr: inner,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
            list: list
                .iter()
                .map(|x| extract_col_exprs_for_select_assign(x, assigned, col_proj))
                .collect(),
            negated: *negated,
        },
        Expr::Between {
            expr: inner,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
            low: Box::new(extract_col_exprs_for_select_assign(low, assigned, col_proj)),
            high: Box::new(extract_col_exprs_for_select_assign(high, assigned, col_proj)),
            negated: *negated,
        },
        Expr::Like {
            expr: inner,
            pattern,
            escape,
            negated,
        } => Expr::Like {
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
            pattern: Box::new(extract_col_exprs_for_select_assign(pattern, assigned, col_proj)),
            escape: escape
                .as_ref()
                .map(|e| Box::new(extract_col_exprs_for_select_assign(e, assigned, col_proj))),
            negated: *negated,
        },
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(extract_col_exprs_for_select_assign(o, assigned, col_proj))),
            when_clauses: when_clauses
                .iter()
                .map(|(w, t)| {
                    (
                        extract_col_exprs_for_select_assign(w, assigned, col_proj),
                        extract_col_exprs_for_select_assign(t, assigned, col_proj),
                    )
                })
                .collect(),
            else_clause: else_clause
                .as_ref()
                .map(|e| Box::new(extract_col_exprs_for_select_assign(e, assigned, col_proj))),
        },
        Expr::Cast {
            expr: inner,
            sql_type,
            is_try,
        } => Expr::Cast {
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
            sql_type: sql_type.clone(),
            is_try: *is_try,
        },
        Expr::Convert {
            sql_type,
            expr: inner,
            style,
            is_try,
        } => Expr::Convert {
            sql_type: sql_type.clone(),
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
            style: style
                .as_ref()
                .map(|s| Box::new(extract_col_exprs_for_select_assign(s, assigned, col_proj))),
            is_try: *is_try,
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
                    pockettsql_parser::FunctionArg::Star => pockettsql_parser::FunctionArg::Star,
                    pockettsql_parser::FunctionArg::Expr(e) => pockettsql_parser::FunctionArg::Expr(
                        extract_col_exprs_for_select_assign(e, assigned, col_proj),
                    ),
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
        } => Expr::MethodCall {
            target: Box::new(extract_col_exprs_for_select_assign(target, assigned, col_proj)),
            method: method.clone(),
            args: args
                .iter()
                .map(|a| extract_col_exprs_for_select_assign(a, assigned, col_proj))
                .collect(),
        },
        Expr::StaticMethodCall {
            type_name,
            method,
            args,
        } => Expr::StaticMethodCall {
            type_name: type_name.clone(),
            method: method.clone(),
            args: args
                .iter()
                .map(|a| extract_col_exprs_for_select_assign(a, assigned, col_proj))
                .collect(),
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(extract_col_exprs_for_select_assign(expr, assigned, col_proj)),
            collation: collation.clone(),
        },
        Expr::AtTimeZone { expr, tz } => Expr::AtTimeZone {
            expr: Box::new(extract_col_exprs_for_select_assign(expr, assigned, col_proj)),
            tz: Box::new(extract_col_exprs_for_select_assign(tz, assigned, col_proj)),
        },
        other => other.clone(),
    }
}

fn select_has_table_source(sel: &SelectStmt) -> bool {
    match &sel.body {
        SetExpr::Query(q) => {
            !q.from.is_empty()
                || q.into.is_some()
                || q.projection.iter().any(|item| match item {
                    SelectItem::Expr { expr, .. } => expr_has_subquery(expr),
                    _ => false,
                })
        }
        SetExpr::SetOp { .. } | SetExpr::Parenthesized(_) => true,
    }
}

fn expr_has_subquery(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            expr_has_subquery(expr)
        }
        Expr::Convert { expr, style, .. } => {
            expr_has_subquery(expr) || style.as_deref().is_some_and(expr_has_subquery)
        }
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            expr_has_subquery(left) || expr_has_subquery(right)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand.as_deref().is_some_and(expr_has_subquery)
                || when_clauses
                    .iter()
                    .any(|(w, t)| expr_has_subquery(w) || expr_has_subquery(t))
                || else_clause.as_deref().is_some_and(expr_has_subquery)
        }
        _ => false,
    }
}

fn is_object_ddl_stmt(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::CreateSchema { .. }
            | Stmt::DropSchema { .. }
            | Stmt::CreateTable(_)
            | Stmt::AlterTable(_)
            | Stmt::DropTable { .. }
            | Stmt::DropTables { .. }
            | Stmt::CreateIndex(_)
            | Stmt::DropIndex { .. }
            | Stmt::CreateView(_)
            | Stmt::DropView { .. }
            | Stmt::CreateProcedure(_)
            | Stmt::DropProcedure { .. }
            | Stmt::CreateFunction(_)
            | Stmt::DropFunction { .. }
            | Stmt::CreateTrigger(_)
            | Stmt::DropTrigger { .. }
            | Stmt::ToggleTrigger { .. }
            | Stmt::AlterSequence { .. }
            | Stmt::AlterSchemaTransfer { .. }
            | Stmt::AlterUser { .. }
            | Stmt::AlterIndex { .. }
            | Stmt::TruncateTable { .. }
            | Stmt::CreatePartitionFunction { .. }
            | Stmt::DropPartitionFunction { .. }
            | Stmt::AlterPartitionFunction { .. }
            | Stmt::CreatePartitionScheme { .. }
            | Stmt::DropPartitionScheme { .. }
            | Stmt::AlterPartitionScheme { .. }
            | Stmt::CreateMasterKey { .. }
            | Stmt::CreateCertificate { .. }
            | Stmt::CreateSymmetricKey { .. }
            | Stmt::DropSymmetricKey { .. }
            | Stmt::CreateAsymmetricKey { .. }
            | Stmt::DropAsymmetricKey { .. }
            | Stmt::CreateApplicationRole { .. }
            | Stmt::AlterApplicationRole { .. }
            | Stmt::DropApplicationRole { .. }
    )
}

fn finalize_outputs_or_error(outputs: Vec<ExecOutput>) -> Result<Vec<ExecOutput>, SqlError> {
    if let Some(first_err_idx) = outputs
        .iter()
        .position(|o| matches!(o, ExecOutput::Error(_)))
    {
        let has_rs_after = outputs[first_err_idx + 1..]
            .iter()
            .any(|o| matches!(o, ExecOutput::ResultSet(_)));
        if !has_rs_after && let ExecOutput::Error(err) = &outputs[first_err_idx] {
            return Err(err.clone());
        }
    }
    Ok(outputs)
}

fn is_statement_terminating_error(num: i32) -> bool {
    matches!(
        num,
        266 | 515 | 547 | 2601 | 2627 | 3701 | 8115 | 8134 | 8152 | 2628 | 245 | 241 | 242 | 296
            | 517 | 8114 | 8169 | 544 | 512 | 220
    )
}

fn stmt_starts_implicit_tx(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Insert(_)
        | Stmt::Update(_)
        | Stmt::Delete(_)
        | Stmt::Merge(_)
        | Stmt::TruncateTable { .. } => true,
        Stmt::Select(sel) => select_has_table_source(sel),
        _ => {
            stmt_is_ddl_like(stmt)
                && !matches!(
                    stmt,
                    Stmt::CreateDatabase { .. }
                        | Stmt::DropDatabase { .. }
                        | Stmt::AlterDatabase { .. }
                )
        }
    }
}

fn sql_value_as_i64(v: &SqlValue) -> Option<i64> {
    match v {
        SqlValue::Bit(b) => Some(i64::from(*b)),
        SqlValue::TinyInt(u) => Some(*u as i64),
        SqlValue::SmallInt(s) => Some(*s as i64),
        SqlValue::Int(i) => Some(*i as i64),
        SqlValue::BigInt(b) => Some(*b),
        SqlValue::Real(f) => Some(*f as i64),
        SqlValue::Float(f) => Some(*f as i64),
        SqlValue::Decimal(d) => Some((d.unscaled / 10i128.pow(d.scale as u32)) as i64),
        SqlValue::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn select_is_compiled_cacheable(sel: &SelectStmt) -> bool {
    if sel.for_json.is_some() || sel.for_xml.is_some() || !sel.xml_namespaces.is_empty() {
        return false;
    }
    set_expr_is_compiled_cacheable(&sel.body)
        && sel
            .ctes
            .iter()
            .all(|c| set_expr_is_compiled_cacheable(&c.query.body))
}

fn set_expr_is_compiled_cacheable(se: &SetExpr) -> bool {
    match se {
        SetExpr::Query(q) => {
            if q.into.is_some() {
                return false;
            }
            q.from.iter().all(table_ref_is_compiled_cacheable)
        }
        SetExpr::SetOp { left, right, .. } => {
            set_expr_is_compiled_cacheable(left) && set_expr_is_compiled_cacheable(right)
        }
        SetExpr::Parenthesized(s) => select_is_compiled_cacheable(s),
    }
}

fn table_ref_is_compiled_cacheable(tr: &pockettsql_parser::TableRef) -> bool {
    if !factor_is_compiled_cacheable(&tr.factor) {
        return false;
    }
    tr.joins
        .iter()
        .all(|j| factor_is_compiled_cacheable(&j.right))
}

fn factor_is_compiled_cacheable(f: &TableFactor) -> bool {
    match f {
        TableFactor::Table {
            name,
            system_time,
            tablesample,
            ..
        } => {
            if system_time.is_some()
                || tablesample.is_some()
                || name.parts.len() > 2
                || name.db_name().is_some()
            {
                return false;
            }
            let tbl = name.table_name();
            if tbl.starts_with('#') || tbl.starts_with('@') {
                return false;
            }
            if let Some(s) = name.schema_name()
                && (s.eq_ignore_ascii_case("sys") || s.eq_ignore_ascii_case("INFORMATION_SCHEMA"))
            {
                return false;
            }
            true
        }
        TableFactor::Derived { query, .. } => select_is_compiled_cacheable(query),
        TableFactor::Values { .. } => true,
        TableFactor::TableFunction { name, .. } => {
            !name.table_name().eq_ignore_ascii_case("OPENQUERY")
                && !name.table_name().eq_ignore_ascii_case("OPENROWSET")
                && !name.table_name().eq_ignore_ascii_case("OPENXML")
        }
        TableFactor::XmlNodes { .. }
        | TableFactor::Pivot { .. }
        | TableFactor::Unpivot { .. } => false,
    }
}

fn collect_table_names_from_set_expr<'a>(se: &'a SetExpr, out: &mut Vec<&'a ObjectName>) {
    match se {
        SetExpr::Query(q) => {
            for tr in &q.from {
                collect_table_names_from_factor(&tr.factor, out);
                for j in &tr.joins {
                    collect_table_names_from_factor(&j.right, out);
                }
            }
        }
        SetExpr::SetOp { left, right, .. } => {
            collect_table_names_from_set_expr(left, out);
            collect_table_names_from_set_expr(right, out);
        }
        SetExpr::Parenthesized(s) => collect_table_names_from_set_expr(&s.body, out),
    }
}

fn collect_table_names_from_factor<'a>(f: &'a TableFactor, out: &mut Vec<&'a ObjectName>) {
    match f {
        TableFactor::Table { name, .. } => out.push(name),
        TableFactor::Derived { query, .. } => collect_table_names_from_set_expr(&query.body, out),
        _ => {}
    }
}

#[inline]
fn find_fast_rpc_arg<'a>(
    args: &[(&str, FastRpcVal<'a>)],
    var_lower: &str,
    pos_opt: Option<usize>,
) -> FastRpcVal<'a> {
    if let Some((_, v)) = args.iter().find(|(n, _)| {
        !n.is_empty() && n.trim_start_matches('@').eq_ignore_ascii_case(var_lower)
    }) {
        return *v;
    }
    if let Some(pos) = pos_opt
        && let Some((n, v)) = args.get(pos)
        && n.is_empty()
    {
        return *v;
    }
    FastRpcVal::Null
}

fn fast_rpc_val_to_sql_value(fv: FastRpcVal<'_>, target: &SqlType) -> Result<SqlValue, SqlError> {
    let raw = match fv {
        FastRpcVal::Null => return Ok(SqlValue::Null),
        FastRpcVal::Bit(b) => SqlValue::Bit(b),
        FastRpcVal::Int(i) => {
            if let Ok(v) = i32::try_from(i) {
                SqlValue::Int(v)
            } else {
                SqlValue::BigInt(i)
            }
        }
        FastRpcVal::Float(f) => SqlValue::Float(f),
        FastRpcVal::Decimal(d) => SqlValue::Decimal(d),
        FastRpcVal::Guid(g) => SqlValue::Guid(g),
        FastRpcVal::Date(d) => SqlValue::Date(d),
        FastRpcVal::DateTime2(dt) => SqlValue::DateTime2(dt),
        FastRpcVal::Str(s) => SqlValue::String(s.to_string()),
        FastRpcVal::Bin(b) => SqlValue::Binary(b.to_vec()),
    };
    coerce_value(raw, target)
}

#[inline]
fn bind_raw_text(
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
    bind_idx: std::ffi::c_int,
    s: &str,
    transient: bool,
) -> std::ffi::c_int {
    let bytes = s.as_bytes();
    let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
    unsafe {
        if len == 0 {
            rusqlite::ffi::sqlite3_bind_text(
                stmt,
                bind_idx,
                "".as_ptr().cast::<std::ffi::c_char>(),
                0,
                rusqlite::ffi::SQLITE_STATIC(),
            )
        } else {
            rusqlite::ffi::sqlite3_bind_text(
                stmt,
                bind_idx,
                bytes.as_ptr().cast::<std::ffi::c_char>(),
                len,
                if transient {
                    rusqlite::ffi::SQLITE_TRANSIENT()
                } else {
                    rusqlite::ffi::SQLITE_STATIC()
                },
            )
        }
    }
}

#[inline]
fn bind_raw_blob(
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
    bind_idx: std::ffi::c_int,
    b: &[u8],
    transient: bool,
) -> std::ffi::c_int {
    let len = i32::try_from(b.len()).unwrap_or(i32::MAX);
    unsafe {
        if len == 0 {
            rusqlite::ffi::sqlite3_bind_zeroblob(stmt, bind_idx, 0)
        } else {
            rusqlite::ffi::sqlite3_bind_blob(
                stmt,
                bind_idx,
                b.as_ptr().cast::<std::ffi::c_void>(),
                len,
                if transient {
                    rusqlite::ffi::SQLITE_TRANSIENT()
                } else {
                    rusqlite::ffi::SQLITE_STATIC()
                },
            )
        }
    }
}

#[inline]
fn bind_raw_sqlite_value(
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
    bind_idx: std::ffi::c_int,
    val: &rusqlite::types::Value,
) -> std::ffi::c_int {
    match val {
        rusqlite::types::Value::Null => unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) },
        rusqlite::types::Value::Integer(i) => unsafe {
            rusqlite::ffi::sqlite3_bind_int64(stmt, bind_idx, *i)
        },
        rusqlite::types::Value::Real(f) => unsafe {
            rusqlite::ffi::sqlite3_bind_double(stmt, bind_idx, *f)
        },
        // SAFETY: `val` belongs to `Arc<CompiledSelectPlan>`, which outlives `FastStmtGuard`.
        rusqlite::types::Value::Text(s) => bind_raw_text(stmt, bind_idx, s, false),
        rusqlite::types::Value::Blob(b) => bind_raw_blob(stmt, bind_idx, b, false),
    }
}

#[inline]
fn bind_fast_rpc_param_raw(
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
    bind_idx: std::ffi::c_int,
    fv: FastRpcVal<'_>,
    sql_type: &SqlType,
) -> std::ffi::c_int {
    use std::io::Write;

    if matches!(fv, FastRpcVal::Null) {
        return unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) };
    }

    let mut stack_buf = [0u8; 64];
    match sql_type {
        SqlType::Bit => {
            let b = match fv {
                FastRpcVal::Bit(b) => b,
                FastRpcVal::Int(i) => i != 0,
                FastRpcVal::Float(f) => f != 0.0,
                FastRpcVal::Str(s) => {
                    let t = s.trim();
                    t == "1" || t.eq_ignore_ascii_case("true")
                }
                _ => false,
            };
            unsafe { rusqlite::ffi::sqlite3_bind_int64(stmt, bind_idx, i64::from(b)) }
        }
        SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::Null => {
            let n = match fv {
                FastRpcVal::Int(i) => i,
                FastRpcVal::Bit(b) => i64::from(b),
                FastRpcVal::Float(f) => f as i64,
                FastRpcVal::Decimal(d) => (d.unscaled / 10i128.pow(d.scale as u32)) as i64,
                FastRpcVal::Str(s) => s.trim().parse::<i64>().unwrap_or(0),
                _ => 0,
            };
            unsafe { rusqlite::ffi::sqlite3_bind_int64(stmt, bind_idx, n) }
        }
        SqlType::Real | SqlType::Float => {
            let f = match fv {
                FastRpcVal::Float(f) => f,
                FastRpcVal::Int(i) => i as f64,
                FastRpcVal::Bit(b) => {
                    if b {
                        1.0
                    } else {
                        0.0
                    }
                }
                FastRpcVal::Decimal(d) => d.to_f64(),
                FastRpcVal::Str(s) => s.trim().parse::<f64>().unwrap_or(0.0),
                _ => 0.0,
            };
            unsafe { rusqlite::ffi::sqlite3_bind_double(stmt, bind_idx, f) }
        }
        SqlType::Decimal { scale, .. } => {
            let sc = *scale;
            let d = match fv {
                FastRpcVal::Decimal(d) => d.rescale(sc).unwrap_or(d),
                FastRpcVal::Int(i) => SqlDecimal::from_i64(i)
                    .rescale(sc)
                    .unwrap_or(SqlDecimal::zero(sc)),
                FastRpcVal::Str(s) => SqlDecimal::parse(s)
                    .and_then(|x| x.rescale(sc))
                    .unwrap_or(SqlDecimal::zero(sc)),
                _ => SqlDecimal::zero(sc),
            };
            let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
            let _ = write!(cur, "{d}");
            let len = cur.position() as usize;
            let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("0");
            bind_raw_text(stmt, bind_idx, s, true)
        }
        SqlType::Money | SqlType::SmallMoney => {
            let d = match fv {
                FastRpcVal::Decimal(d) => d.rescale(4).unwrap_or(d),
                FastRpcVal::Int(i) => SqlDecimal::from_i64(i)
                    .rescale(4)
                    .unwrap_or(SqlDecimal::zero(4)),
                FastRpcVal::Str(s) => SqlDecimal::parse(s)
                    .and_then(|x| x.rescale(4))
                    .unwrap_or(SqlDecimal::zero(4)),
                _ => SqlDecimal::zero(4),
            };
            let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
            let _ = write!(cur, "{d}");
            let len = cur.position() as usize;
            let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("0");
            bind_raw_text(stmt, bind_idx, s, true)
        }
        SqlType::UniqueIdentifier => match fv {
            FastRpcVal::Guid(g) => bind_raw_blob(stmt, bind_idx, g.as_slice(), true),
            FastRpcVal::Bin(b) => bind_raw_blob(stmt, bind_idx, b, false),
            FastRpcVal::Str(s) => {
                if let Ok(g) = pockettsql_types::parse_guid_str(s) {
                    bind_raw_blob(stmt, bind_idx, g.as_slice(), true)
                } else {
                    bind_raw_text(stmt, bind_idx, s, false)
                }
            }
            _ => unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) },
        },
        SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::RowVersion => match fv {
            FastRpcVal::Bin(b) => bind_raw_blob(stmt, bind_idx, b, false),
            FastRpcVal::Str(s) => bind_raw_blob(stmt, bind_idx, s.as_bytes(), false),
            _ => unsafe { rusqlite::ffi::sqlite3_bind_zeroblob(stmt, bind_idx, 0) },
        },
        SqlType::Date => match fv {
            FastRpcVal::Date(d) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{}", d.format("%Y-%m-%d"));
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::DateTime2(dt) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{}", dt.date().format("%Y-%m-%d"));
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Str(s) => bind_raw_text(stmt, bind_idx, s, false),
            _ => unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) },
        },
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => match fv {
            FastRpcVal::DateTime2(dt) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{}", dt.format("%Y-%m-%d %H:%M:%S%.3f"));
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Date(d) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{} 00:00:00.000", d.format("%Y-%m-%d"));
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Str(s) => bind_raw_text(stmt, bind_idx, s, false),
            _ => unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) },
        },
        _ => match fv {
            FastRpcVal::Str(s) => bind_raw_text(stmt, bind_idx, s, false),
            FastRpcVal::Int(i) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{i}");
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Float(f) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{f}");
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Bit(b) => bind_raw_text(stmt, bind_idx, if b { "1" } else { "0" }, false),
            FastRpcVal::Decimal(d) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{d}");
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Guid(g) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{}", pockettsql_types::format_guid_upper(&g));
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Bin(b) => bind_raw_blob(stmt, bind_idx, b, false),
            _ => unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) },
        },
    }
}

#[inline]
fn sqlite_value_ref_to_fast_cell<'a>(
    val: rusqlite::types::ValueRef<'a>,
    expected: &SqlType,
) -> Result<FastCellRef<'a>, SqlError> {
    use rusqlite::types::ValueRef;

    if matches!(val, ValueRef::Null) {
        return Ok(FastCellRef::Null);
    }
    match expected {
        SqlType::Bit => match val {
            ValueRef::Integer(i) => Ok(FastCellRef::Bit(i != 0)),
            ValueRef::Real(f) => Ok(FastCellRef::Bit(f != 0.0)),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("");
                Ok(FastCellRef::Bit(s == "1" || s.eq_ignore_ascii_case("true")))
            }
            _ => Ok(FastCellRef::Bit(false)),
        },
        SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::Null => {
            match val {
                ValueRef::Integer(i) => Ok(FastCellRef::Int(i)),
                ValueRef::Real(f) => Ok(FastCellRef::Int(f as i64)),
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("0").trim();
                    Ok(FastCellRef::Int(s.parse().unwrap_or(0)))
                }
                _ => Ok(FastCellRef::Int(0)),
            }
        }
        SqlType::Real | SqlType::Float => match val {
            ValueRef::Real(f) => Ok(FastCellRef::Float(f)),
            ValueRef::Integer(i) => Ok(FastCellRef::Float(i as f64)),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("0").trim();
                Ok(FastCellRef::Float(s.parse().unwrap_or(0.0)))
            }
            _ => Ok(FastCellRef::Float(0.0)),
        },
        SqlType::Decimal { scale, .. } => {
            let dec = match val {
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("0");
                    SqlDecimal::parse(s)?
                }
                ValueRef::Integer(i) => SqlDecimal::from_i64(i),
                _ => return Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?)),
            };
            Ok(FastCellRef::Decimal(dec.rescale(*scale)?))
        }
        SqlType::Money | SqlType::SmallMoney => {
            let dec = match val {
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("0");
                    SqlDecimal::parse_money(s, false)?
                }
                ValueRef::Integer(i) => SqlDecimal::from_i64(i),
                _ => return Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?)),
            };
            Ok(FastCellRef::Decimal(dec.rescale(4)?))
        }
        SqlType::UniqueIdentifier => match val {
            ValueRef::Blob(b) if b.len() == 16 => {
                let arr: [u8; 16] = b.try_into().unwrap();
                Ok(FastCellRef::Guid(arr))
            }
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("");
                Ok(FastCellRef::Guid(pockettsql_types::parse_guid_str(s)?))
            }
            _ => Err(SqlError::conversion_failed("value", "uniqueidentifier")),
        },
        SqlType::Char(_)
        | SqlType::VarChar(_)
        | SqlType::NChar(_)
        | SqlType::NVarChar(_) => match val {
            ValueRef::Text(t) => Ok(FastCellRef::Str(std::str::from_utf8(t).unwrap_or(""))),
            ValueRef::Integer(i) => Ok(FastCellRef::Int(i)),
            ValueRef::Real(f) => Ok(FastCellRef::Float(f)),
            other => Ok(FastCellRef::Owned(sqlite_value_to_sql_value(other, expected)?)),
        },
        SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::RowVersion => match val {
            ValueRef::Blob(b) => Ok(FastCellRef::Bin(b)),
            ValueRef::Text(t) => Ok(FastCellRef::Bin(t)),
            other => Ok(FastCellRef::Owned(sqlite_value_to_sql_value(other, expected)?)),
        },
        SqlType::Date => {
            if let ValueRef::Text(t) = val
                && let Ok(s) = std::str::from_utf8(t)
                && let Some(dt) = pockettsql_catalog::parse_datetime_any(s)
            {
                return Ok(FastCellRef::Date(dt.date()));
            }
            Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?))
        }
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => {
            if let ValueRef::Text(t) = val
                && let Ok(s) = std::str::from_utf8(t)
                && let Some(dt) = pockettsql_catalog::parse_datetime_any(s)
            {
                return Ok(FastCellRef::DateTime2(dt));
            }
            Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?))
        }
        SqlType::DateTimeOffset(_) => {
            if let ValueRef::Text(t) = val
                && let Ok(s) = std::str::from_utf8(t)
                && let Some((dt, offset_minutes)) = pockettsql_catalog::tz::parse_datetimeoffset_any(s)
            {
                return Ok(FastCellRef::DateTimeOffset { dt, offset_minutes });
            }
            Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?))
        }
        _ => Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?)),
    }
}

fn builtin_static_sys_var(upper: &str) -> Option<(SqlType, SqlValue)> {
    match upper {
        "CONNECTIONS" => Some((SqlType::Int, SqlValue::Int(1))),
        "MAX_CONNECTIONS" => Some((SqlType::Int, SqlValue::Int(32767))),
        "LANGID" => Some((SqlType::SmallInt, SqlValue::SmallInt(0))),
        "CPU_BUSY" => Some((SqlType::Int, SqlValue::Int(0))),
        "IO_BUSY" => Some((SqlType::Int, SqlValue::Int(0))),
        "IDLE" => Some((SqlType::Int, SqlValue::Int(0))),
        "PACK_RECEIVED" => Some((SqlType::Int, SqlValue::Int(1))),
        "PACK_SENT" => Some((SqlType::Int, SqlValue::Int(1))),
        "PACKET_ERRORS" => Some((SqlType::Int, SqlValue::Int(0))),
        "REMSERVER" => Some((SqlType::NVarChar(Some(128)), SqlValue::Null)),
        "TIMETICKS" => Some((SqlType::Int, SqlValue::Int(31250))),
        "TOTAL_ERRORS" => Some((SqlType::Int, SqlValue::Int(0))),
        "TOTAL_READ" => Some((SqlType::Int, SqlValue::Int(0))),
        "TOTAL_WRITE" => Some((SqlType::Int, SqlValue::Int(0))),
        _ => None,
    }
}

impl Session {
    fn exec_dbcc(&mut self, stmt: &DbccStmt, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        match stmt {
            DbccStmt::FreeProcCache { no_infomsgs } => {
                self.parse_cache.clear();
                self.plan_cache.clear();
                self.pdef_cache.clear();
                self.fast_stmts.clear();
                self.local_plan_l1.clear();
                self.local_parse_cache.borrow_mut().1.clear();
                if !*no_infomsgs {
                    outputs.push(ExecOutput::Message(
                        "DBCC execution completed. If DBCC printed error messages, contact your system administrator.".into(),
                    ));
                }
                Ok(())
            }
            DbccStmt::DropCleanBuffers { no_infomsgs } => {
                self.fast_stmts.clear();
                self.conn.flush_prepared_statement_cache();
                if !*no_infomsgs {
                    outputs.push(ExecOutput::Message(
                        "DBCC execution completed. If DBCC printed error messages, contact your system administrator.".into(),
                    ));
                }
                Ok(())
            }
            DbccStmt::UserOptions => {
                let iso_str = match self.isolation_level {
                    IsolationLevel::ReadUncommitted => "read uncommitted",
                    IsolationLevel::ReadCommitted => "read committed",
                    IsolationLevel::ReadCommittedSnapshot => "read committed snapshot",
                    IsolationLevel::RepeatableRead => "repeatable read",
                    IsolationLevel::Serializable => "serializable",
                    IsolationLevel::Snapshot => "snapshot",
                };
                let on_off = |b: bool| if b { "SET" } else { "OFF" };
                let entries: Vec<(&str, String)> = vec![
                    ("textsize", self.textsize.to_string()),
                    ("language", self.language.clone()),
                    ("dateformat", self.dateformat.clone()),
                    ("datefirst", self.datefirst.to_string()),
                    ("lock_timeout", self.lock_timeout_ms.to_string()),
                    ("quoted_identifier", on_off(self.quoted_identifier).into()),
                    ("arithabort", on_off(self.arithabort).into()),
                    ("ansi_null_dflt_on", on_off(self.ansi_null_dflt_on).into()),
                    ("ansi_warnings", on_off(self.ansi_warnings).into()),
                    ("ansi_padding", on_off(self.ansi_padding).into()),
                    ("ansi_nulls", on_off(self.ansi_nulls).into()),
                    ("concat_null_yields_null", on_off(self.concat_null_yields_null).into()),
                    ("isolation level", iso_str.into()),
                    ("deadlock_priority", self.deadlock_priority.to_string()),
                ];
                let rows = entries
                    .into_iter()
                    .map(|(k, v)| vec![SqlValue::String(k.into()), SqlValue::String(v)])
                    .collect();
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: vec![
                        ColumnMeta::new("Set Option", SqlType::NVarChar(Some(64)), false, false),
                        ColumnMeta::new("Value", SqlType::NVarChar(Some(128)), false, false),
                    ],
                    rows,
                }));
                Ok(())
            }
            DbccStmt::ShowStatistics {
                table,
                target,
                option,
            } => {
                let tm = self.resolve_user_table(table)?;
                let (row_count, updated_at): (i64, String) = self
                    .conn
                    .query_row(
                        "SELECT row_count, updated_at FROM __sys_table_stats WHERE object_id = ?1 LIMIT 1",
                        params![tm.object_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?
                    .unwrap_or_else(|| {
                        let cnt: i64 = self
                            .conn
                            .query_row(
                                &format!("SELECT COUNT(*) FROM {}", sqlite_ident(&tm.physical_name)),
                                [],
                                |r| r.get(0),
                            )
                            .unwrap_or(0);
                        (cnt, "1900-01-01 00:00:00".into())
                    });
                let mut col_lookup = target.clone();
                if let Ok(Some(first_key_col)) = self.conn.query_row(
                    r#"
                    SELECT c.name
                    FROM __sys_indexes i
                    JOIN __sys_index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
                    JOIN __sys_columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
                    WHERE i.object_id = ?1 AND i.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                    ORDER BY ic.key_ordinal ASC LIMIT 1
                    "#,
                    params![tm.object_id, target],
                    |r| r.get::<_, String>(0),
                ).optional() {
                    col_lookup = first_key_col;
                }
                let stat_row: Option<(String, i64, Option<String>)> = self
                    .conn
                    .query_row(
                        "SELECT column_name, ndv, histogram_json FROM __sys_column_stats WHERE object_id = ?1 AND column_name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                        params![tm.object_id, col_lookup],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                let (stat_col, ndv, hist_json) = stat_row.unwrap_or_else(|| {
                    (
                        tm.columns
                            .first()
                            .map(|c| c.name.clone())
                            .unwrap_or_else(|| col_lookup.clone()),
                        row_count.max(1),
                        None,
                    )
                });
                let bounds: Vec<String> = hist_json
                    .as_deref()
                    .and_then(|j| serde_json::from_str::<Vec<serde_json::Value>>(j).ok())
                    .map(|arr| {
                        arr.into_iter()
                            .map(|v| match v {
                                serde_json::Value::String(s) => s,
                                other => other.to_string(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let density = if ndv > 0 { 1.0 / (ndv as f64) } else { 0.0 };
                let opt_up = option.as_deref().unwrap_or("");
                let show_header = opt_up.is_empty() || opt_up == "STAT_HEADER";
                let show_density = opt_up.is_empty() || opt_up == "DENSITY_VECTOR";
                let show_hist = opt_up.is_empty() || opt_up == "HISTOGRAM";

                if show_header {
                    outputs.push(ExecOutput::ResultSet(ResultSet {
                        columns: vec![
                            ColumnMeta::new("Name", SqlType::NVarChar(Some(128)), false, false),
                            ColumnMeta::new("Updated", SqlType::NVarChar(Some(64)), true, false),
                            ColumnMeta::new("Rows", SqlType::BigInt, false, false),
                            ColumnMeta::new("Rows Sampled", SqlType::BigInt, false, false),
                            ColumnMeta::new("Steps", SqlType::SmallInt, false, false),
                            ColumnMeta::new("Density", SqlType::Real, false, false),
                            ColumnMeta::new("Average key length", SqlType::Real, false, false),
                            ColumnMeta::new("String Index", SqlType::VarChar(Some(10)), false, false),
                            ColumnMeta::new("Filter Expression", SqlType::NVarChar(Some(4000)), true, false),
                            ColumnMeta::new("Unfiltered Rows", SqlType::BigInt, false, false),
                        ],
                        rows: vec![vec![
                            SqlValue::String(target.clone()),
                            SqlValue::String(updated_at),
                            SqlValue::BigInt(row_count),
                            SqlValue::BigInt(row_count),
                            SqlValue::SmallInt(bounds.len().max(1) as i16),
                            SqlValue::Real(density as f32),
                            SqlValue::Real(8.0),
                            SqlValue::String("NO".into()),
                            SqlValue::Null,
                            SqlValue::BigInt(row_count),
                        ]],
                    }));
                }
                if show_density {
                    outputs.push(ExecOutput::ResultSet(ResultSet {
                        columns: vec![
                            ColumnMeta::new("All density", SqlType::Real, false, false),
                            ColumnMeta::new("Average Length", SqlType::Real, false, false),
                            ColumnMeta::new("Columns", SqlType::NVarChar(Some(128)), false, false),
                        ],
                        rows: vec![vec![
                            SqlValue::Real(density as f32),
                            SqlValue::Real(8.0),
                            SqlValue::String(stat_col),
                        ]],
                    }));
                }
                if show_hist {
                    let steps = if bounds.is_empty() {
                        vec![vec![
                            SqlValue::String("0".into()),
                            SqlValue::Real(0.0),
                            SqlValue::Real(row_count.max(0) as f32),
                            SqlValue::BigInt(ndv.max(0)),
                            SqlValue::Real(1.0),
                        ]]
                    } else {
                        let per_step = (row_count as f32 / bounds.len() as f32).max(1.0);
                        bounds
                            .into_iter()
                            .map(|b| {
                                vec![
                                    SqlValue::String(b),
                                    SqlValue::Real(0.0),
                                    SqlValue::Real(per_step),
                                    SqlValue::BigInt(1),
                                    SqlValue::Real(per_step),
                                ]
                            })
                            .collect()
                    };
                    outputs.push(ExecOutput::ResultSet(ResultSet {
                        columns: vec![
                            ColumnMeta::new("RANGE_HI_KEY", SqlType::NVarChar(Some(256)), true, false),
                            ColumnMeta::new("RANGE_ROWS", SqlType::Real, false, false),
                            ColumnMeta::new("EQ_ROWS", SqlType::Real, false, false),
                            ColumnMeta::new("DISTINCT_RANGE_ROWS", SqlType::BigInt, false, false),
                            ColumnMeta::new("AVG_RANGE_ROWS", SqlType::Real, false, false),
                        ],
                        rows: steps,
                    }));
                }
                Ok(())
            }
            DbccStmt::OpenTran {
                database,
                table_results,
                no_infomsgs,
            } => {
                let db = database.clone().unwrap_or_else(|| self.current_db());
                if *table_results {
                    let rows = if self.trancount > 0 {
                        vec![vec![
                            SqlValue::String("OLDACT_SPID".into()),
                            SqlValue::String(self.session_id.to_string()),
                        ]]
                    } else {
                        Vec::new()
                    };
                    outputs.push(ExecOutput::ResultSet(ResultSet {
                        columns: vec![
                            ColumnMeta::new("TransactionDescriptor", SqlType::NVarChar(Some(64)), false, false),
                            ColumnMeta::new("TransactionInformation", SqlType::NVarChar(Some(128)), false, false),
                        ],
                        rows,
                    }));
                } else if !*no_infomsgs {
                    if self.trancount > 0 {
                        outputs.push(ExecOutput::Message(format!(
                            "Transaction information for database '{db}'.\nOldest active transaction:\n    SPID (server process ID): {}",
                            self.session_id
                        )));
                    } else {
                        outputs.push(ExecOutput::Message(format!(
                            "No active open transactions for database '{db}'."
                        )));
                    }
                }
                Ok(())
            }
            DbccStmt::InputBuffer { spid } => {
                let info = if *spid == self.session_id as i64 || *spid <= 0 {
                    self.last_input_sql.clone()
                } else {
                    String::new()
                };
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: vec![
                        ColumnMeta::new("EventType", SqlType::NVarChar(Some(30)), true, false),
                        ColumnMeta::new("Parameters", SqlType::SmallInt, true, false),
                        ColumnMeta::new("EventInfo", SqlType::NVarChar(Some(4000)), true, false),
                    ],
                    rows: vec![vec![
                        SqlValue::String("Language Event".into()),
                        SqlValue::SmallInt(0),
                        SqlValue::String(info),
                    ]],
                }));
                Ok(())
            }
            DbccStmt::ShrinkDatabase { database, .. } => {
                let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                let db_id: i32 = self
                    .instance
                    .list_databases()?
                    .into_iter()
                    .find(|(_, n, _, _)| n.eq_ignore_ascii_case(database))
                    .map(|(id, ..)| id as i32)
                    .unwrap_or(1);
                let page_count: i32 = self
                    .conn
                    .query_row("PRAGMA page_count", [], |r| r.get(0))
                    .unwrap_or(1);
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: vec![
                        ColumnMeta::new("DbId", SqlType::Int, true, false),
                        ColumnMeta::new("FileId", SqlType::Int, true, false),
                        ColumnMeta::new("CurrentSize", SqlType::Int, true, false),
                        ColumnMeta::new("MinimumSize", SqlType::Int, true, false),
                        ColumnMeta::new("UsedPages", SqlType::Int, true, false),
                        ColumnMeta::new("EstimatedPages", SqlType::Int, true, false),
                    ],
                    rows: vec![vec![
                        SqlValue::Int(db_id),
                        SqlValue::Int(1),
                        SqlValue::Int(page_count),
                        SqlValue::Int(1),
                        SqlValue::Int(page_count),
                        SqlValue::Int(page_count),
                    ]],
                }));
                Ok(())
            }
            DbccStmt::ShrinkFile { file, .. } => {
                let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                let page_count: i32 = self
                    .conn
                    .query_row("PRAGMA page_count", [], |r| r.get(0))
                    .unwrap_or(1);
                let file_id = file.trim().parse::<i32>().unwrap_or(1);
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: vec![
                        ColumnMeta::new("DbId", SqlType::Int, true, false),
                        ColumnMeta::new("FileId", SqlType::Int, true, false),
                        ColumnMeta::new("CurrentSize", SqlType::Int, true, false),
                        ColumnMeta::new("MinimumSize", SqlType::Int, true, false),
                        ColumnMeta::new("UsedPages", SqlType::Int, true, false),
                        ColumnMeta::new("EstimatedPages", SqlType::Int, true, false),
                    ],
                    rows: vec![vec![
                        SqlValue::Int(1),
                        SqlValue::Int(file_id),
                        SqlValue::Int(page_count),
                        SqlValue::Int(1),
                        SqlValue::Int(page_count),
                        SqlValue::Int(page_count),
                    ]],
                }));
                Ok(())
            }
        }
    }
}

fn is_fk_drop_error(err: &SqlError) -> bool {
    err.number == 3726 || err.message.to_ascii_uppercase().contains("FOREIGN KEY")
}
