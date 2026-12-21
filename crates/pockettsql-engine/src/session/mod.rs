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
    CachedVarDecl, CompiledParamSlot, CompiledSelectPlan, CompiledWritePlan, EngineMetrics,
    FastColKind, ParseCache, ParsedBatchEntry, SharedParseCache, SharedPdefCache, SharedPlanCache,
    SharedWritePlanCache, build_parsed_batch_entry, hash_plan_key, stmt_is_ddl_like,
};
use crate::rpc::{CompiledRowSink, FastCellRef, FastRpcVal, RpcCall, RpcParam};

mod dml_triggers;
mod btree_scan;
mod fast_path;
mod format_mstvf;
mod helpers;
mod rpc_cursors_meta;
mod rpc_arguments;
mod rpc_dispatch;
mod security_ddl;
mod stmt_ddl_control;
mod stmt_dispatch;
mod replay;
mod tx_batch;
mod udf_vm;

pub(crate) use format_mstvf::{coerce_value, find_param, split_two_part_name};
use fast_path::{builtin_static_sys_var, collect_table_names_from_set_expr};
use format_mstvf::find_table_in_attached_schema;

#[derive(Debug, Clone)]
pub(super) struct CursorState {
    query: Box<SelectStmt>,
    columns: Vec<ColumnMeta>,
    rows: Vec<Vec<SqlValue>>,
    pos: isize,
    is_open: bool,
    scrollable: bool,
}

#[derive(Debug, Clone)]
pub(super) struct ApiCursorState {
    stmt_sql: String,
    columns: Vec<ColumnMeta>,
    rows: Vec<Vec<SqlValue>>,
    pos: usize,
    last_start: usize,
}

#[derive(Debug, Clone)]
pub struct PendingBulkInsert {
    pub source_types: Vec<SqlType>,
    pub database: String,
    pub target: TableMeta,
    pub table_schema: String,
    pub table_name: String,
    pub columns: Vec<String>,
    pub keep_identity: bool,
    pub is_temp: bool,
}

#[derive(Debug, Clone)]
pub(super) enum FlowSignal {
    None,
    Break,
    Continue,
    Goto(String),
    Return(#[allow(dead_code)] Option<SqlValue>),
}

pub(super) fn is_temp_or_var_obj(name: &ObjectName) -> bool {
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
pub(super) fn hash_str_fnv64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h = (h ^ (*b as u64)).wrapping_mul(0x1000_0000_01b3);
    }
    h
}

pub(super) type LocalParseCache = RefCell<(u64, Vec<(u64, Arc<str>, ParsedBatchEntry)>)>;
pub(super) struct LocalPlanL1Entry {
    pub hash: u64,
    pub schema_ver: u64,
    pub db_lower: Arc<str>,
    pub sql: Arc<str>,
    pub pdef: Arc<str>,
    pub plan: Arc<CompiledSelectPlan>,
    pub stmt_gen: u64,
    pub raw_stmt: *mut rusqlite::ffi::sqlite3_stmt,
}

// SAFETY: Owned exclusively by single-threaded `!Sync` `Session` alongside `FastStmtCache`,
// and `raw_stmt` is only dereferenced when `stmt_gen == fast_stmts.generation`.
unsafe impl Send for LocalPlanL1Entry {}

pub(super) struct LocalWriteL1Entry {
    pub hash: u64,
    pub schema_ver: u64,
    pub db_lower: Arc<str>,
    pub sql: Arc<str>,
    pub pdef: Arc<str>,
    pub plan: Arc<CompiledWritePlan>,
    pub stmt_gen: u64,
    pub raw_stmt: *mut rusqlite::ffi::sqlite3_stmt,
}

unsafe impl Send for LocalWriteL1Entry {}

pub enum CompiledDmlOutcome {
    Done {
        row_count: u64,
        cur_cmd: u16,
    },
    Pending {
        op: pockettsql_catalog::PendingWriteOp,
        cur_cmd: u16,
        track_identity: bool,
        qs_entry: Option<Arc<pockettsql_catalog::QueryStoreEntry>>,
        started: Option<std::time::Instant>,
    },
}

pub(crate) struct SessionConn(Option<Connection>);

impl SessionConn {
    #[inline]
    pub(crate) fn new(conn: Connection) -> Self {
        Self(Some(conn))
    }

    #[inline]
    pub(crate) fn detached() -> Self {
        Self(None)
    }

    #[inline]
    pub(crate) fn is_attached(&self) -> bool {
        self.0.is_some()
    }

    #[inline]
    pub(crate) fn take(&mut self) -> Option<Connection> {
        self.0.take()
    }

    #[inline]
    pub(crate) fn replace(&mut self, conn: Connection) {
        self.0 = Some(conn);
    }
}

impl std::ops::Deref for SessionConn {
    type Target = Connection;

    #[inline]
    fn deref(&self) -> &Connection {
        self.0.as_ref().expect("Session SQLite connection is detached")
    }
}

impl std::ops::DerefMut for SessionConn {
    #[inline]
    fn deref_mut(&mut self) -> &mut Connection {
        self.0.as_mut().expect("Session SQLite connection is detached")
    }
}

struct ShardPooledConn {
    instance_ptr: usize,
    canonical_db: Arc<str>,
    db_lower: Arc<str>,
    login_lower: Arc<str>,
    conn: Connection,
    fast_stmts: FastStmtCache,
    read_snapshot_active: bool,
    read_snapshot_epoch: u64,
    runtime: Arc<RwLock<SessionRuntimeInfo>>,
    synced_db_catalog_ver: u64,
}

const MAX_SHARD_POOL_CONNS: usize = 4;

thread_local! {
    static SHARD_CONN_POOL_ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SHARD_CONN_POOL: RefCell<Vec<ShardPooledConn>> = const { RefCell::new(Vec::new()) };
}

/// Enable or disable thread-local SQLite connection sharing on dedicated single-threaded
/// `LocalSet` I/O shard workers. When enabled, all clean pooled sessions on the same shard
/// share a single SQLite `Connection` (+ `FastStmtCache` + WAL read snapshot) with zero locks.
pub fn set_shard_conn_pool_enabled(enabled: bool) {
    SHARD_CONN_POOL_ENABLED.with(|c| c.set(enabled));
}

/// Drop all pooled SQLite connections owned by the current I/O shard thread (called on shutdown).
pub fn clear_shard_conn_pool() {
    SHARD_CONN_POOL.with(|p| p.borrow_mut().clear());
}

/// Release any open `BEGIN DEFERRED` WAL read snapshots held by idle connections in this
/// I/O shard's thread-local pool so background `PRAGMA wal_checkpoint(PASSIVE)` is never
/// pinned behind a stale reader snapshot from an earlier read workload.
#[inline]
pub fn release_shard_read_snapshots() {
    SHARD_CONN_POOL.with(|p| {
        let mut v = p.borrow_mut();
        for e in v.iter_mut() {
            if e.read_snapshot_active {
                e.read_snapshot_active = false;
                let _ = unsafe {
                    rusqlite::ffi::sqlite3_exec(
                        e.conn.handle(),
                        c"COMMIT;".as_ptr(),
                        None,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
            }
        }
    });
}

#[inline]
fn is_shard_conn_pool_enabled() -> bool {
    SHARD_CONN_POOL_ENABLED.with(|c| c.get())
}

static NEXT_FAST_STMT_CONN_ID: AtomicU64 = AtomicU64::new(1);

pub struct Session {
    pub session_id: u64,
    pub(crate) instance: Arc<Instance>,
    pub(crate) runtime: Arc<RwLock<SessionRuntimeInfo>>,
    fast_stmts: FastStmtCache,
    pub(crate) conn: SessionConn,
    db_pin: Option<Arc<()>>,
    login_lower: Arc<str>,
    pooled_db_keys: Option<(Arc<str>, Arc<str>)>,
    pub(crate) vars: HashMap<String, (SqlType, SqlValue)>,
    pub(crate) rowcount: i32,
    trancount: i32,
    last_identity: Option<i64>,
    scope_identity: Option<i64>,
    last_error: i32,
    last_error_was_raiserror: bool,
    try_depth: usize,
    pub(crate) nocount: bool,
    last_catch_error: Option<SqlError>,
    prepared: HashMap<i32, (String, String)>,
    next_prep_handle: i32,
    temp_tables: HashMap<String, TableMeta>,
    temp_counter: u64,
    dropped_temps: HashMap<String, TableMeta>,
    retired_temp_storage: Vec<String>,
    initial_db: String,
    xact_abort: bool,
    xact_uncommittable: bool,
    identity_insert_table: Option<String>,
    attached_dbs: RefCell<HashMap<String, (String, Arc<()>)>>,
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
    is_sysadmin_login: bool,
    metrics: Arc<EngineMetrics>,
    parse_cache: ParseCache,
    local_parse_cache: LocalParseCache,
    pdef_cache: Arc<SharedPdefCache>,
    plan_cache: Arc<SharedPlanCache>,
    local_plan_l1: Vec<LocalPlanL1Entry>,
    write_plan_cache: Arc<SharedWritePlanCache>,
    local_write_l1: Vec<LocalWriteL1Entry>,
    fast_norm_sql: String,
    fast_norm_pdef: String,
    fast_exec_seq: u64,
    pending_fast_queries: u64,
    slow_threshold_enabled: bool,
    db_schema_ver: Arc<AtomicU64>,
    db_write_epoch: Arc<AtomicU64>,
    read_snap_allowed: bool,
    read_snap_active: bool,
    read_snap_epoch: u64,
    read_snap_ops: u32,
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
    tx_snapshot_ver: Option<pockettsql_catalog::locks::SnapshotPin>,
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
    journal: replay::Journal,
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
    /// True when the session holds only default resettable state (no SET option changes,
    /// temp tables, cursors, variables, locks, transactions, or DB switches since creation
    /// or the last `reset_connection`). Compiled OLTP fast-path queries preserve this flag,
    /// making pooled-connection `TDS_STATUS_RESETCONNECTION` O(1) with zero locks/allocs.
    reset_clean: bool,
}

pub(super) type TableVarSnapshot = (String, String, Vec<String>, Vec<Vec<rusqlite::types::Value>>);

#[derive(Debug, Clone)]
pub(super) struct StagedWrite {
    target_oid: i64,
    bound: pockettsql_binder::BoundWrite,
    params: Vec<rusqlite::types::Value>,
}

#[derive(Debug, Clone)]
pub(super) enum StagedTxOp {
    Write(StagedWrite),
    Savepoint(String),
}

pub(super) const MAX_FAST_STMTS: usize = 32;

pub(super) enum FastStmtPlan {
    Select(Arc<CompiledSelectPlan>),
    Write(Arc<CompiledWritePlan>),
}

impl FastStmtPlan {
    #[inline]
    fn sqlite_sql(&self) -> &str {
        match self {
            Self::Select(p) => &p.sqlite_sql,
            Self::Write(p) => &p.sqlite_sql,
        }
    }
}

pub(super) struct FastStmtEntry {
    plan: FastStmtPlan,
    schema_ver: u64,
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
}

pub(super) struct FastStmtCache {
    entries: Vec<FastStmtEntry>,
    pub(super) generation: u64,
}

// SAFETY: Owned exclusively by a single `!Sync` `Session` (same guarantee as `rusqlite::StatementCache`).
unsafe impl Send for FastStmtCache {}

impl FastStmtCache {
    fn new() -> Self {
        let uid = NEXT_FAST_STMT_CONN_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            entries: Vec::with_capacity(8),
            generation: (uid << 32) | 1,
        }
    }

    fn new_empty() -> Self {
        Self {
            entries: Vec::new(),
            generation: 0,
        }
    }

    fn clear(&mut self) {
        let prefix = self.generation & !0xFFFF_FFFFu64;
        let low = (self.generation as u32).wrapping_add(1).max(1) as u64;
        self.generation = prefix | low;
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
            if entry.schema_ver == schema_ver
                && match &entry.plan {
                    FastStmtPlan::Select(p) => Arc::ptr_eq(p, plan) || p.sqlite_sql == plan.sqlite_sql,
                    FastStmtPlan::Write(_) => false,
                }
            {
                return Ok(entry.stmt);
            }
        }
        self.prepare_and_insert(conn, FastStmtPlan::Select(Arc::clone(plan)), schema_ver)
    }

    fn get_or_prepare_write(
        &mut self,
        conn: &Connection,
        plan: &Arc<CompiledWritePlan>,
        schema_ver: u64,
    ) -> Result<*mut rusqlite::ffi::sqlite3_stmt, rusqlite::Error> {
        for entry in &self.entries {
            if entry.schema_ver == schema_ver
                && match &entry.plan {
                    FastStmtPlan::Write(p) => Arc::ptr_eq(p, plan) || p.sqlite_sql == plan.sqlite_sql,
                    FastStmtPlan::Select(_) => false,
                }
            {
                return Ok(entry.stmt);
            }
        }
        self.prepare_and_insert(conn, FastStmtPlan::Write(Arc::clone(plan)), schema_ver)
    }

    fn prepare_and_insert(
        &mut self,
        conn: &Connection,
        plan: FastStmtPlan,
        schema_ver: u64,
    ) -> Result<*mut rusqlite::ffi::sqlite3_stmt, rusqlite::Error> {
        // Evict stale-schema entries first if schema version bumped, else FIFO at capacity.
        let mut evicted_any = false;
        let mut idx = 0;
        while idx < self.entries.len() {
            if self.entries[idx].schema_ver != schema_ver {
                let old = self.entries.swap_remove(idx);
                evicted_any = true;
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
            evicted_any = true;
            if !evicted.stmt.is_null() {
                unsafe {
                    rusqlite::ffi::sqlite3_finalize(evicted.stmt);
                }
            }
        }
        if evicted_any {
            self.generation = self.generation.wrapping_add(1);
        }
        let sql = plan.sqlite_sql();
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
            plan,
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

pub(super) struct FastStmtGuard(pub(super) *mut rusqlite::ffi::sqlite3_stmt, pub(super) bool);

impl Drop for FastStmtGuard {
    #[inline]
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                rusqlite::ffi::sqlite3_reset(self.0);
                if self.1 {
                    rusqlite::ffi::sqlite3_clear_bindings(self.0);
                }
            }
        }
    }
}

pub(super) fn raw_sqlite_error(conn: &Connection, rc: std::ffi::c_int) -> rusqlite::Error {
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
            Arc::new(SharedWritePlanCache::default()),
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
        write_plan_cache: Arc<SharedWritePlanCache>,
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
            write_plan_cache,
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
            Arc::new(SharedWritePlanCache::default()),
            true,
        )?;
        s.set_replay_mode(true);
        Ok(s)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_with_shared_inner(
        instance: Arc<Instance>,
        session_id: u64,
        db_name: &str,
        login_name: &str,
        metrics: Arc<EngineMetrics>,
        parse_cache: ParseCache,
        pdef_cache: Arc<SharedPdefCache>,
        plan_cache: Arc<SharedPlanCache>,
        write_plan_cache: Arc<SharedWritePlanCache>,
        bypass_restoring: bool,
    ) -> Result<Self, SqlError> {
        let initial_db = if db_name.trim().is_empty() {
            "master"
        } else {
            db_name.trim()
        };
        let login_trimmed = if login_name.trim().is_empty() {
            "sa"
        } else {
            login_name.trim()
        };
        let is_sysadmin_login = login_trimmed.eq_ignore_ascii_case("sa")
            || login_trimmed.eq_ignore_ascii_case("dbo");
        let mut rt_info = SessionRuntimeInfo::new(initial_db, login_trimmed);
        rt_info.spid = session_id;
        rt_info.principals = instance.shared_principals();
        rt_info.app_locks = Some(Arc::clone(&instance.app_locks));
        let runtime = Arc::new(RwLock::new(rt_info));
        let login_lower: Arc<str> = Arc::from(login_trimmed.to_ascii_lowercase());
        let inst_ptr = Arc::as_ptr(&instance) as usize;
        let req_db_lower = initial_db.to_ascii_lowercase();
        // Logical sessions retain their pin across thread-local pool detaches.
        let db_pin = if bypass_restoring { None } else { Some(instance.pin_database(initial_db)?) };
        let pooled_hit_canonical = if !bypass_restoring
            && is_shard_conn_pool_enabled()
            && instance.is_directory_mode()
        {
            SHARD_CONN_POOL.with(|pool| {
                pool.borrow()
                    .iter()
                    .find(|e| {
                        e.instance_ptr == inst_ptr
                            && &*e.db_lower == req_db_lower.as_str()
                            && e.login_lower == login_lower
                    })
                    .map(|e| (Arc::clone(&e.canonical_db), Arc::clone(&e.db_lower)))
            })
        } else {
            None
        };

        let (canonical, conn, fast_stmts, is_detached, pooled_db_keys) =
            if let Some((canon_arc, lower_arc)) = pooled_hit_canonical {
                (
                    canon_arc.to_string(),
                    SessionConn::detached(),
                    FastStmtCache::new_empty(),
                    true,
                    Some((canon_arc, lower_arc)),
                )
            } else {
                let (canon, raw_conn) = if bypass_restoring {
                    instance.open_database_connection_bypass_restoring(
                        initial_db,
                        Arc::clone(&runtime),
                    )?
                } else {
                    instance.open_database_connection(initial_db, Arc::clone(&runtime))?
                };
                let keys = (Arc::from(canon.as_str()), Arc::from(canon.to_ascii_lowercase()));
                (canon, SessionConn::new(raw_conn), FastStmtCache::new(), false, Some(keys))
            };
        let db_compat = instance
            .get_database_compat_level(&canonical)
            .unwrap_or_else(|_| instance.sql_version().default_compat_level());
        runtime.write().compat_level = db_compat;
        let db_schema_ver = instance.db_schema_version_handle(&canonical);
        let db_write_epoch = instance.db_write_epoch_handle(&canonical);
        let read_snap_allowed = instance.is_directory_mode();
        let slow_threshold_enabled = metrics.slow_query_threshold_ms.load(Ordering::Relaxed) > 0;
        let catalog_cache = instance.db_catalog_cache(&canonical);
        let query_store = instance.query_store_handle(&canonical);
        let current_db_cached = canonical.clone();
        let current_db_lower = canonical.to_ascii_lowercase();
        let synced_db_catalog_ver = instance.db_catalog_version();
        let sess = Self {
            session_id,
            instance,
            runtime,
            fast_stmts,
            conn,
            db_pin,
            login_lower,
            pooled_db_keys,
            vars: HashMap::new(),
            rowcount: 0,
            trancount: 0,
            last_identity: None,
            scope_identity: None,
            last_error: 0,
            last_error_was_raiserror: false,
            try_depth: 0,
            nocount: false,
            last_catch_error: None,
            prepared: HashMap::new(),
            next_prep_handle: 1,
            temp_tables: HashMap::new(),
            temp_counter: 0,
            dropped_temps: HashMap::new(),
            retired_temp_storage: Vec::new(),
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
            is_sysadmin_login,
            metrics,
            parse_cache,
            local_parse_cache: RefCell::new((0, Vec::with_capacity(16))),
            pdef_cache,
            plan_cache,
            local_plan_l1: Vec::with_capacity(16),
            write_plan_cache,
            local_write_l1: Vec::with_capacity(16),
            fast_norm_sql: String::new(),
            fast_norm_pdef: String::new(),
            fast_exec_seq: 0,
            pending_fast_queries: 0,
            slow_threshold_enabled,
            db_schema_ver,
            db_write_epoch,
            read_snap_allowed,
            read_snap_active: false,
            read_snap_epoch: 0,
            read_snap_ops: 0,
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
            journal: replay::Journal::default(),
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
            reset_clean: true,
        };
        if !is_detached {
            sess.attach_scalar_udf_hook();
            sess.sync_runtime_set_options();
        }
        Ok(sess)
    }

    /// Ensure this session has an attached SQLite `Connection`, borrowing one from the
    /// thread-local I/O shard pool in O(1) (zero locks, zero allocations) when available.
    #[inline]
    pub fn attach_shard_conn(&mut self) -> Result<(), SqlError> {
        if self.conn.is_attached() {
            return Ok(());
        }
        let inst_ptr = Arc::as_ptr(&self.instance) as usize;
        let pooled = SHARD_CONN_POOL.with(|pool| {
            let mut v = pool.borrow_mut();
            let pos = v.iter().position(|e| {
                e.instance_ptr == inst_ptr
                    && &*e.db_lower == self.current_db_lower.as_str()
                    && e.login_lower == self.login_lower
            })?;
            Some(v.swap_remove(pos))
        });
        if let Some(p) = pooled
            && p.synced_db_catalog_ver == self.instance.db_catalog_version()
        {
            self.conn.replace(p.conn);
            self.fast_stmts = p.fast_stmts;
            self.read_snap_active = p.read_snapshot_active;
            self.read_snap_epoch = p.read_snapshot_epoch;
            self.runtime = p.runtime;
            self.synced_db_catalog_ver = p.synced_db_catalog_ver;
            self.pooled_db_keys = Some((p.canonical_db, p.db_lower));
            return Ok(());
        }
        let (_canon, raw_conn) = self
            .instance
            .open_database_connection(&self.current_db_cached, Arc::clone(&self.runtime))?;
        self.conn.replace(raw_conn);
        self.fast_stmts = FastStmtCache::new();
        self.read_snap_active = false;
        self.read_snap_epoch = 0;
        self.synced_db_catalog_ver = self.instance.db_catalog_version();
        self.attach_scalar_udf_hook();
        self.sync_runtime_set_options();
        Ok(())
    }

    /// Return this session's SQLite `Connection` (+ `FastStmtCache` + WAL read snapshot) to the
    /// thread-local I/O shard pool while the session is idle or awaiting I/O / group-commit.
    /// Sessions holding open transactions, temp tables, attached DBs, or dirty state keep their
    /// dedicated connection until reset.
    #[inline]
    pub fn detach_shard_conn_if_clean(&mut self) {
        if !self.conn.is_attached()
            || !self.reset_clean
            || !self.read_snap_allowed
            || self.trancount != 0
            || self.tx_sqlite_active
            || !self.temp_tables.is_empty()
            || !self.attached_dbs.borrow().is_empty()
        {
            return;
        }
        if self.read_snap_active
            && self.read_snap_epoch != self.db_write_epoch.load(Ordering::Acquire)
        {
            self.release_read_snapshot();
        }
        let Some(raw_conn) = self.conn.take() else {
            return;
        };
        let fast_stmts = std::mem::replace(&mut self.fast_stmts, FastStmtCache::new_empty());
        let read_snapshot_active = self.read_snap_active;
        let read_snapshot_epoch = self.read_snap_epoch;
        self.read_snap_active = false;
        self.read_snap_epoch = 0;
        let inst_ptr = Arc::as_ptr(&self.instance) as usize;
        let (canonical_db, db_lower) = match self.pooled_db_keys.take() {
            Some((c, l)) if &*l == self.current_db_lower.as_str() => (c, l),
            _ => (
                Arc::from(self.current_db_cached.as_str()),
                Arc::from(self.current_db_lower.as_str()),
            ),
        };
        let entry = ShardPooledConn {
            instance_ptr: inst_ptr,
            canonical_db,
            db_lower,
            login_lower: Arc::clone(&self.login_lower),
            conn: raw_conn,
            fast_stmts,
            read_snapshot_active,
            read_snapshot_epoch,
            runtime: Arc::clone(&self.runtime),
            synced_db_catalog_ver: self.synced_db_catalog_ver,
        };
        SHARD_CONN_POOL.with(|pool| {
            let mut v = pool.borrow_mut();
            // Keep at most 1 idle pooled connection per (instance, db, login) and cap total
            // shard pool entries to MAX_SHARD_POOL_CONNS so memory stays strictly bounded.
            let already_has = v.iter().any(|e| {
                e.instance_ptr == entry.instance_ptr
                    && e.db_lower == entry.db_lower
                    && e.login_lower == entry.login_lower
            });
            if !already_has {
                if v.len() >= MAX_SHARD_POOL_CONNS {
                    v.remove(0);
                }
                v.push(entry);
            }
        });
    }

    pub fn set_network_endpoints(&self, local_ip: String, local_port: i32, client_ip: String) {
        let mut rt = self.runtime.write();
        rt.local_net_address = local_ip;
        rt.local_tcp_port = local_port;
        rt.client_net_address = client_ip;
    }

    pub(super) fn sync_server_principals_runtime(&self) {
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

    pub(super) fn parse_cached(&self, sql: &str) -> Result<ParsedBatchEntry, SqlError> {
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
        self.local_write_l1.clear();
        if self.trancount == 0 {
            let cur_db = self.current_db_cached.clone();
            self.instance.bump_db_schema_version(&cur_db);
            let new_ver = self.db_schema_ver.load(Ordering::Acquire);
            self.catalog_cache.clear(new_ver);
        } else {
            self.tx_had_ddl = true;
        }
    }

    // SQLite switches FK and CHECK enforcement per connection. Only suspend
    // enforcement for a single isolated target and restore it before returning.
    pub(super) fn with_constraint_guard(
        &mut self,
        target: Option<&TableMeta>,
        multi_step: bool,
        outputs: &mut Vec<ExecOutput>,
        execute: impl FnOnce(&mut Self, &mut Vec<ExecOutput>) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        let Some(oid) = self.current_dml_target_oid else {
            return self.with_write_scope(multi_step, outputs, execute);
        };
        let delete = self.current_dml_verb == "DELETE";
        let update = matches!(self.current_dml_verb, "UPDATE" | "MERGE");
        let (disable_check, disable_fk): (bool, bool) = self.conn.query_row(
            "SELECT NOT ?2 AND EXISTS(SELECT 1 FROM __sys_check_constraints WHERE parent_object_id=?1 AND is_disabled=1),
                EXISTS(SELECT 1 FROM __sys_fks WHERE is_disabled=1 AND
                ((NOT ?2 AND parent_object_id=?1) OR ((?2 OR ?3) AND referenced_object_id=?1)))",
            params![oid, delete, update], |r| Ok((r.get(0)?, r.get(1)?))
        ).map_err(|e| self.map_sqlite_err(e))?;
        if !disable_check && !disable_fk {
            return self.with_write_scope(multi_step, outputs, execute);
        }
        let (enabled_check, enabled_fk, incoming): (bool, bool, bool) = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM __sys_check_constraints WHERE parent_object_id=?1 AND is_disabled=0),
             EXISTS(SELECT 1 FROM __sys_fks WHERE parent_object_id=?1 AND is_disabled=0),
             EXISTS(SELECT 1 FROM __sys_fks WHERE referenced_object_id=?1 AND is_disabled=0)",
            [oid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        ).map_err(|e| self.map_sqlite_err(e))?;
        if multi_step || !self.triggers_for_table_cached(oid)?.is_empty()
            || (disable_fk && (self.trancount != 0 || !self.conn.is_autocommit()))
            || ((delete || update) && incoming)
        {
            return Err(SqlError::internal("Cannot safely suspend selected constraints for this write."));
        }
        if self.trancount != 0 && !self.tx_sqlite_active {
            self.materialize_tx_to_sqlite()?;
        }
        let verify = !delete && ((disable_check && enabled_check) || (disable_fk && enabled_fk));
        let start = outputs.len();
        let result = (|| {
            if disable_fk {
                self.conn.pragma_update(None, "foreign_keys", false).map_err(|e| self.map_sqlite_err(e))?;
            }
            if disable_check {
                self.conn.pragma_update(None, "ignore_check_constraints", true).map_err(|e| self.map_sqlite_err(e))?;
            }
            self.conn.execute_batch("SAVEPOINT __pockettsql_ck").map_err(|e| self.map_sqlite_err(e))?;
            let result = self.with_write_scope(multi_step, outputs, execute)
                .and_then(|()| {
                    if verify {
                        let meta = target.ok_or_else(|| SqlError::internal("Missing constraint target."))?;
                        pockettsql_binder::validate_table_constraints_in_conn(&self.conn, meta, None, true)?;
                    }
                    self.conn.execute_batch("RELEASE __pockettsql_ck").map_err(|e| self.map_sqlite_err(e))
                });
            if result.is_err() && !self.conn.is_autocommit() {
                self.conn.execute_batch("ROLLBACK TO __pockettsql_ck; RELEASE __pockettsql_ck")
                    .map_err(|e| self.map_sqlite_err(e))?;
            }
            result
        })();
        if result.is_err() {
            outputs.truncate(start);
        }
        let restore_fk = disable_fk.then(|| self.conn.pragma_update(None, "foreign_keys", true)).transpose();
        let restore_check = disable_check.then(|| self.conn.pragma_update(None, "ignore_check_constraints", false)).transpose();
        restore_fk.and(restore_check).map_err(|e| self.map_sqlite_err(e))?;
        result
    }

    pub(super) fn refresh_db_schema_handle(&mut self, db_name: &str) {
        self.release_read_snapshot();
        let handle = self.instance.db_schema_version_handle(db_name);
        let ver = handle.load(Ordering::Acquire);
        self.db_schema_ver = handle;
        self.db_write_epoch = self.instance.db_write_epoch_handle(db_name);
        self.tx_had_ddl = false;
        self.current_db_cached = db_name.to_string();
        self.current_db_lower = db_name.to_ascii_lowercase();
        self.catalog_cache = self.instance.db_catalog_cache(db_name);
        self.catalog_cache.sync_ver(ver);
        self.query_store = self.instance.query_store_handle(db_name);
        self.local_plan_l1.clear();
        self.local_write_l1.clear();
        self.synced_db_catalog_ver = self.instance.db_catalog_version();
    }

    #[inline]
    pub fn has_read_snapshot(&self) -> bool {
        self.read_snap_active
    }

    #[inline]
    pub fn release_read_snapshot(&mut self) {
        if self.read_snap_active {
            self.read_snap_active = false;
            self.read_snap_ops = 0;
            unsafe {
                rusqlite::ffi::sqlite3_exec(
                    self.conn.handle(),
                    c"COMMIT;".as_ptr(),
                    None,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
            }
        }
    }

    pub fn shrink_idle_memory(&mut self) {
        self.release_read_snapshot();
        self.fast_stmts.clear();
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
        if self.param_scratch.capacity() > 64 {
            self.param_scratch = Vec::with_capacity(16);
        }
    }

    pub(super) fn maybe_sync_db_cache(&mut self) {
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
    pub fn lookup_prepared_into(
        &self,
        handle: i32,
        stmt_out: &mut String,
        pdef_out: &mut String,
    ) -> bool {
        if let Some((pdef, sql)) = self.prepared.get(&handle) {
            stmt_out.clear();
            stmt_out.push_str(sql);
            pdef_out.clear();
            pdef_out.push_str(pdef);
            true
        } else {
            false
        }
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


    pub(super) fn select_has_rls_ddm_crypto_or_temporal(&self, sel: &SelectStmt) -> Result<bool, SqlError> {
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

    pub(super) fn find_table_cached(&self, schema: &str, name: &str) -> Result<Option<TableMeta>, SqlError> {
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

    pub(super) fn find_module_cached(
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

    pub(super) fn triggers_for_table_cached(&self, parent_object_id: i64) -> Result<Vec<TriggerMeta>, SqlError> {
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
        self.scope_identity = Some(id);
    }

    pub(crate) fn run_bound_query_pub(
        &mut self,
        bound: &pockettsql_binder::BoundQuery,
    ) -> Result<ResultSet, SqlError> {
        self.run_bound_query(bound)
    }

    pub(crate) fn insert_output_rows(
        &self,
        target: &pockettsql_binder::binder::BoundOutputInto,
        rows: &[Vec<SqlValue>],
    ) -> Result<(), SqlError> {
        self.insert_bound_rows(target, rows, None).map(|_| ())
    }

    fn insert_bound_rows(
        &self,
        target: &pockettsql_binder::binder::BoundOutputInto,
        rows: &[Vec<SqlValue>],
        explicit_id: Option<&ColumnCatalogMeta>,
    ) -> Result<Option<i64>, SqlError> {
        if rows.is_empty() {
            return Ok(None);
        }
        let range = target.generated_identity.as_ref()
            .map(|(oid, id)| self.identity_range(*oid, id)).transpose()?;
        let mut stmt = self.conn.prepare(&target.sql).map_err(|e| self.map_sqlite_err(e))?;
        let mut last = None;
        for (offset, (index, row)) in (0_i64..).zip(rows.iter().enumerate()) {
            if row.len() != target.width {
                return Err(SqlError::internal("Unexpected OUTPUT row width."));
            }
            last = range.as_ref().map(|r| r.at(offset)).transpose()?;
            let generated = last.map(SqlValue::BigInt);
            let values = row.iter().chain(&target.diagnostics).chain(&generated).map(sql_value_to_sqlite_param);
            if index + 1 == rows.len() && let Some(id) = explicit_id {
                // The SQLite rowid is unrelated to a custom identity. Read
                // the converted value, including when the input is textual.
                let sql = format!("{} RETURNING {}", target.sql, sqlite_ident(&id.name));
                let mut returning = self.conn.prepare(&sql).map_err(|e| self.map_sqlite_err(e))?;
                let mut result = returning.query(rusqlite::params_from_iter(values)).map_err(|e| self.map_sqlite_err(e))?;
                let returned = result.next().map_err(|e| self.map_sqlite_err(e))?
                    .ok_or_else(|| SqlError::internal("Bulk identity row missing."))?;
                let cell = returned.get_ref(0).map_err(|e| self.map_sqlite_err(e))?;
                last = sqlite_value_to_sql_value(cell, &id.sql_type)?.as_i64()?;
                if result.next().map_err(|e| self.map_sqlite_err(e))?.is_some() {
                    return Err(SqlError::internal("Unexpected additional bulk identity row."));
                }
            } else {
                stmt.execute(rusqlite::params_from_iter(values)).map_err(|e| self.map_sqlite_err(e))?;
            }
        }
        Ok(last)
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


}

impl SessionVarsView for Session {
    fn check_output_read(&self, object_id: i64) -> Result<(), SqlError> {
        if object_id < 0 || self.is_current_principal_sysadmin() {
            return Ok(());
        }
        crate::security::check_object_permission_with_chain(&self.conn, &self.current_db_cached,
            self.current_user_name(), object_id, "SELECT", self.ownership_chain_schema.as_deref())
    }

    fn check_output_destination(&self, name: &ObjectName, target: &TableMeta, names: &[String]) -> Result<(), SqlError> {
        if !name.table_name().starts_with("##")
            && (name.parts.len() == 1 || name.db_name().is_some_and(|db| db.eq_ignore_ascii_case("tempdb")))
            && self.temp_tables.get(&name.table_name().to_ascii_lowercase())
                .is_some_and(|local| local.physical_name == target.physical_name && local.object_id == target.object_id)
        {
            return self.validate_identity_insert(target, names);
        }
        if name.db_name().is_some_and(|db| !db.eq_ignore_ascii_case(&self.current_db_cached))
            || name.table_name().starts_with("##")
        {
            return Err(SqlError::internal("OUTPUT INTO across database catalogs is unsupported."));
        }
        let oid = target.object_id;
        let display = name.display();
        self.validate_identity_insert(target, names)?;
        self.check_table_clustered_index_enabled(oid, &display)?;
        if !self.is_current_principal_sysadmin() {
            crate::security::check_object_permission_with_chain(&self.conn, &self.current_db_cached,
                self.current_user_name(), oid, "INSERT", self.ownership_chain_schema.as_deref())?;
        }
        if self.triggers_for_table_cached(oid)?.iter().any(|t| !t.is_disabled) {
            return Err(SqlError::new(331, 15, 1, format!("OUTPUT INTO target '{display}' has enabled triggers.")));
        }
        let (fk, check): (bool, bool) = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM __sys_fks WHERE parent_object_id=?1 OR referenced_object_id=?1),
                    EXISTS(SELECT 1 FROM __sys_check_constraints WHERE parent_object_id=?1 AND is_disabled=0)",
            [oid], |r| Ok((r.get(0)?, r.get(1)?)),
        ).map_err(|e| self.map_sqlite_err(e))?;
        if fk {
            return Err(SqlError::new(332, 15, 1, format!("OUTPUT INTO target '{display}' participates in a foreign key relationship.")));
        }
        if check {
            return Err(SqlError::new(333, 15, 1, format!("OUTPUT INTO target '{display}' has an enabled check constraint.")));
        }
        Ok(())
    }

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

    #[allow(clippy::misnamed_getters)]
    fn last_identity(&self) -> Option<i64> {
        // Used by binder's SCOPE_IDENTITY(); @@IDENTITY reads self.last_identity directly.
        self.scope_identity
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
        if let Some((a, _)) = self.attached_dbs.borrow().get(&db_key) {
            return Some(a.clone());
        }
        let pin = self.instance.pin_database(db).ok()?;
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
        self.attached_dbs.borrow_mut().insert(db_key, (alias.clone(), pin));
        Some(alias)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.pending_fast_queries > 0 {
            self.metrics
                .inc_queries_by_for_session(self.session_id, self.pending_fast_queries);
            self.pending_fast_queries = 0;
        }
        if self.conn.is_attached() {
            if is_shard_conn_pool_enabled()
                && self.reset_clean
                && self.trancount == 0
                && !self.tx_sqlite_active
            {
                self.detach_shard_conn_if_clean();
            } else {
                self.release_read_snapshot();
                // Disconnect is an implicit rollback. Preserve allocated identities
                // and release transaction locks in the same order as ROLLBACK.
                if self.trancount > 0 {
                    let _ = self.rollback_tx(None);
                }
                if self.tx_sqlite_active || !self.conn.is_autocommit() {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    self.tx_sqlite_active = false;
                }
            }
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
