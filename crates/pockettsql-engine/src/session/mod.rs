pub(crate) use pockettsql_types::collation::Name;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use pockettsql_binder::{
    BoundParamOrigin, SessionVarsView, bind_delete, bind_insert,
    bind_insert_with_identity, bind_select, bind_update, build_temp_table_ddl,
    DescribeFailure, describe_batch, description_rows, wire_type,
    describe_undeclared_parameters, describe_undeclared_parameters_with_conn, execute_alter_table_in_database,
    execute_create_index,
    execute_create_index_on_meta, execute_create_schema, execute_create_statistics,
    execute_create_table, execute_drop_index, execute_drop_index_on_meta, execute_drop_schema,
    execute_drop_statistics, execute_drop_table, sql_value_to_sqlite_param, sqlite_ident,
    sqlite_table_ref, sqlite_value_to_sql_value,
};
use pockettsql_catalog::schema::{PeriodEnd, Versioning};
use pockettsql_catalog::{
    ColumnCatalogMeta, DbCatalogCache, DbQueryStore, Instance, IsolationLevel, LockKey, LockMode,
    AppLockRegistry, ContextEntry, LockOwner, ModuleMeta, ParamCatalogMeta, RuntimeSlot,
    SecurityPolicyMeta, SequenceState, SessionRuntimeInfo,
    TableMeta, TemporalMeta, TriggerMeta, create_alias_type, create_fulltext_catalog,
    create_fulltext_index_meta, create_synonym, create_table_type, drop_alias_type,
    drop_fulltext_catalog, drop_fulltext_index_meta, drop_module, drop_synonym,
    drop_table_type, drop_trigger, find_active_rls_policies, find_alias_type,
    find_ddl_triggers, find_fulltext_index, find_module, find_synonym, find_table,
    find_table_type, find_temporal_meta, find_triggers_for_table, resolve_sql_type_alias,
    set_trigger_disabled, sync_configs_cache, sync_dm_hadr_replica_states_cache,
    sync_messages_cache, sync_server_role_members_cache,
    sync_syslogins_cache, upsert_module, upsert_module_parameters, upsert_trigger_with_scope,
};
use pockettsql_parser::{
    AlterIndexAction, ColumnDef, CreateTableStmt, DbccStmt, DeleteStmt, ExecStmt, Expr,
    FetchOrientation, ForJsonSpec, ForXmlSpec, FunctionKind, InsertStmt, ObjectName,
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
    EngineShared, FastColKind, ParseCache, ParsedBatchEntry, SharedParseCache, SharedPdefCache,
    SharedPlanCache, SharedWritePlanCache, build_parsed_batch_entry, hash_plan_key,
    stmt_is_ddl_like,
};
use crate::rpc::{CompiledRowSink, FastCellRef, FastRpcVal, RpcCall, RpcParam};

mod inline_budget;
mod shared_writer;
mod capture;
mod cascades;
mod catalog_scope;
mod database_options;
mod dml_triggers;
mod btree_scan;
mod fast_path;
mod foreign_key_errors;
mod format_mstvf;
mod froid;
mod helpers;
mod rpc_cursors_meta;
mod rpc_arguments;
mod rpc_dispatch;
mod security_ddl;
mod stmt_ddl_control;
mod stmt_dispatch;
mod partitions;
mod permissions;
mod rename;
mod table_scope;
mod temp_alter;
mod row_locks;
mod row_images;
mod row_writes;
mod schema_binding;
mod replay;
mod execution_context;
mod execution_mode;
pub mod mars;
mod compile_check;
mod object_names;
mod key_warnings;
pub use transaction::events as transaction_events;
mod table_access;
mod bulk_order;
mod transaction;
mod write_target;
mod write_outputs;
mod write_candidate;
mod insert_flow;
mod cursors;
mod udf_vm;
mod unique_order;
pub(crate) use unique_order::Parking;
pub(crate) use unique_order::is_repeated_key;
mod global_temp;
mod function_tables;

pub(crate) use stmt_dispatch::view_columns;
pub(crate) use format_mstvf::{coerce_value, find_param, split_two_part_name};
use cursors::CursorState;
use fast_path::builtin_static_sys_var;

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
    pub check_constraints: bool,
    pub keep_nulls: bool,
    pub fire_triggers: bool,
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

pub(super) struct LocalPlanL1Entry {
    pub owner: std::sync::Weak<Instance>,
    pub inst_ptr: *const Instance,
    pub hash: u64,
    pub schema_ver: u64,
    pub db_lower: Arc<str>,
    pub sql: Arc<str>,
    pub pdef: Arc<str>,
    pub plan: Arc<CompiledSelectPlan>,
    pub read_gate: Option<Arc<pockettsql_catalog::ReaderGate>>,
    pub stmt_gen: u64,
    pub raw_stmt: *mut rusqlite::ffi::sqlite3_stmt,
}

// SAFETY: Owned exclusively by single-threaded `!Sync` thread-local L1 cache alongside
// `FastStmtCache`, and `raw_stmt` is only dereferenced when `stmt_gen == fast_stmts.generation`.
unsafe impl Send for LocalPlanL1Entry {}

pub(super) struct LocalWriteL1Entry {
    pub owner: std::sync::Weak<Instance>,
    pub inst_ptr: *const Instance,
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

pub(super) struct ThreadParseL1 {
    pub owner: Option<std::sync::Weak<SharedParseCache>>,
    pub cache_ptr: *const SharedParseCache,
    pub epoch: u64,
    pub entries: Vec<(u64, Arc<str>, ParsedBatchEntry)>,
}

impl ThreadParseL1 {
    const fn new() -> Self {
        Self {
            owner: None,
            cache_ptr: std::ptr::null(),
            epoch: 0,
            entries: Vec::new(),
        }
    }
}

pub(super) struct ThreadPlanL1 {
    pub epoch: u64,
    pub entries: Vec<LocalPlanL1Entry>,
}

impl ThreadPlanL1 {
    const fn new() -> Self {
        Self {
            epoch: 0,
            entries: Vec::new(),
        }
    }
}

pub(super) struct ThreadWriteL1 {
    pub epoch: u64,
    pub entries: Vec<LocalWriteL1Entry>,
}

impl ThreadWriteL1 {
    const fn new() -> Self {
        Self {
            epoch: 0,
            entries: Vec::new(),
        }
    }
}

thread_local! {
    pub(super) static THREAD_PARSE_L1: RefCell<ThreadParseL1> = const { RefCell::new(ThreadParseL1::new()) };
    pub(super) static THREAD_PLAN_L1: RefCell<ThreadPlanL1> = const { RefCell::new(ThreadPlanL1::new()) };
    pub(super) static THREAD_WRITE_L1: RefCell<ThreadWriteL1> = const { RefCell::new(ThreadWriteL1::new()) };
    pub(super) static THREAD_FAST_SCRATCH: RefCell<(String, String)> = const { RefCell::new((String::new(), String::new())) };
}

pub(super) fn clear_thread_l1_caches() {
    THREAD_PARSE_L1.with(|c| {
        let mut l1 = c.borrow_mut();
        l1.entries.clear();
        l1.owner = None;
        l1.cache_ptr = std::ptr::null();
    });
    THREAD_PLAN_L1.with(|c| {
        let mut l1 = c.borrow_mut();
        l1.epoch = l1.epoch.wrapping_add(1);
        l1.entries.clear();
    });
    THREAD_WRITE_L1.with(|c| {
        let mut l1 = c.borrow_mut();
        l1.epoch = l1.epoch.wrapping_add(1);
        l1.entries.clear();
    });
}

pub(super) fn clear_thread_plan_l1_caches() {
    THREAD_PLAN_L1.with(|c| {
        let mut l1 = c.borrow_mut();
        l1.epoch = l1.epoch.wrapping_add(1);
        l1.entries.clear();
    });
    THREAD_WRITE_L1.with(|c| {
        let mut l1 = c.borrow_mut();
        l1.epoch = l1.epoch.wrapping_add(1);
        l1.entries.clear();
    });
}

pub enum CompiledDmlOutcome {
    Done {
        row_count: u64,
        cur_cmd: u16,
    },
    Pending {
        op: pockettsql_catalog::PendingWriteOp,
        single_input: Option<Arc<pockettsql_binder::binder::SingleInsertInput>>,
        cur_cmd: u16,
        identity_table: Option<Arc<TableMeta>>,
        qs_entry: Option<Arc<pockettsql_catalog::QueryStoreEntry>>,
        started: Option<std::time::Instant>,
    },
}

use transaction::cleanup;

struct AttachedConn {
    fast_stmts: FastStmtCache,
    cleanup: Option<cleanup::Cleanup>,
    budget: Option<inline_budget::BudgetHandle>,
    runtime_slot: RuntimeSlot,
    raw: Connection,
}

impl AttachedConn {
    fn detach_budget(&mut self) {
        if let Some(handle) = self.budget.take() {
            inline_budget::uninstall(&self.raw);
            // SAFETY: `uninstall(&self.raw)` has detached the progress handler above.
            unsafe { handle.free() };
        }
    }
}

impl Drop for AttachedConn {
    fn drop(&mut self) {
        self.detach_budget();
        self.fast_stmts.clear();
        self.cleanup = None;
    }
}

pub(crate) struct SessionConn {
    inner: Option<Box<AttachedConn>>,
}

impl SessionConn {
    #[inline]
    pub(crate) fn new(conn: Connection, runtime_slot: RuntimeSlot) -> Self {
        Self {
            inner: Some(Box::new(AttachedConn {
                fast_stmts: FastStmtCache::new(),
                cleanup: None,
                budget: None,
                runtime_slot,
                raw: conn,
            })),
        }
    }

    #[inline]
    pub(crate) fn detached() -> Self {
        Self { inner: None }
    }

    #[inline]
    pub(crate) fn is_attached(&self) -> bool {
        self.inner.is_some()
    }

    #[inline]
    pub(crate) fn replace(&mut self, conn: Connection, runtime_slot: RuntimeSlot) {
        self.inner = Some(Box::new(AttachedConn {
            fast_stmts: FastStmtCache::new(),
            cleanup: None,
            budget: None,
            runtime_slot,
            raw: conn,
        }));
    }

    #[inline]
    pub(crate) fn swap_runtime(&self, runtime: Arc<RwLock<SessionRuntimeInfo>>) {
        if let Some(c) = self.inner.as_deref() {
            c.runtime_slot.set(runtime);
        }
    }

    #[inline]
    pub(crate) fn runtime_slot(&self) -> Option<RuntimeSlot> {
        self.inner.as_deref().map(|c| c.runtime_slot.clone())
    }

    #[inline]
    pub(in crate::session) fn cleanup(&self) -> Option<&cleanup::Cleanup> {
        self.inner.as_deref().and_then(|c| c.cleanup.as_ref())
    }

    pub(in crate::session) fn prepare_cleanup(
        &mut self,
    ) -> rusqlite::Result<(&rusqlite::Connection, &cleanup::Cleanup)> {
        let c = self.inner.as_deref_mut().ok_or(rusqlite::Error::InvalidQuery)?;
        let conn = &c.raw;
        let programs = match &mut c.cleanup {
            Some(programs) => programs,
            slot => slot.insert(cleanup::Cleanup::new(conn)?),
        };
        programs.refresh(conn)?;
        Ok((conn, programs))
    }

    #[inline]
    pub(in crate::session) fn clear_cleanup(&mut self) {
        if let Some(c) = self.inner.as_deref_mut() {
            c.cleanup = None;
        }
    }

    #[inline]
    pub(in crate::session) fn budget(&self) -> Option<&inline_budget::BudgetHandle> {
        self.inner.as_deref().and_then(|c| c.budget.as_ref())
    }

    #[inline]
    pub(in crate::session) fn set_budget(&mut self, handle: inline_budget::BudgetHandle) {
        if let Some(c) = self.inner.as_deref_mut() {
            c.detach_budget();
            c.budget = Some(handle);
        }
    }

    #[inline]
    pub(in crate::session) fn fast_stmt_gen(&self) -> u64 {
        self.inner.as_deref().map_or(0, |c| c.fast_stmts.generation)
    }

    #[inline]
    pub(in crate::session) fn clear_fast_stmts(&mut self) {
        if let Some(c) = self.inner.as_deref_mut() {
            c.fast_stmts.clear();
        }
    }

    #[inline]
    pub(in crate::session) fn get_or_prepare_select(
        &mut self,
        plan: &Arc<CompiledSelectPlan>,
        schema_ver: u64,
    ) -> Result<(u64, *mut rusqlite::ffi::sqlite3_stmt), rusqlite::Error> {
        let c = self
            .inner
            .as_deref_mut()
            .expect("Session SQLite connection is detached");
        let stmt = c.fast_stmts.get_or_prepare(&c.raw, plan, schema_ver)?;
        Ok((c.fast_stmts.generation, stmt))
    }

    #[inline]
    pub(in crate::session) fn get_or_prepare_write(
        &mut self,
        plan: &Arc<CompiledWritePlan>,
        schema_ver: u64,
    ) -> Result<(u64, *mut rusqlite::ffi::sqlite3_stmt), rusqlite::Error> {
        let c = self
            .inner
            .as_deref_mut()
            .expect("Session SQLite connection is detached");
        let stmt = c.fast_stmts.get_or_prepare_write(&c.raw, plan, schema_ver)?;
        Ok((c.fast_stmts.generation, stmt))
    }

    #[inline]
    pub(in crate::session) fn release_sqlite_memory(&mut self) {
        if let Some(c) = self.inner.as_deref_mut() {
            c.fast_stmts.clear();
            c.raw.flush_prepared_statement_cache();
            unsafe {
                rusqlite::ffi::sqlite3_db_release_memory(c.raw.handle());
            }
        }
    }
}

impl std::ops::Deref for SessionConn {
    type Target = Connection;

    #[inline]
    fn deref(&self) -> &Connection {
        &self
            .inner
            .as_deref()
            .expect("Session SQLite connection is detached")
            .raw
    }
}

impl std::ops::DerefMut for SessionConn {
    #[inline]
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self
            .inner
            .as_deref_mut()
            .expect("Session SQLite connection is detached")
            .raw
    }
}

/// Shared placeholder runtime parked inside detached `SHARD_CONN_POOL`
/// connections so a pooled connection never keeps a disconnected session's
/// `SessionRuntimeInfo` alive or leaks state across sessions.
#[inline]
fn idle_runtime() -> Arc<RwLock<SessionRuntimeInfo>> {
    static IDLE: std::sync::OnceLock<Arc<RwLock<SessionRuntimeInfo>>> = std::sync::OnceLock::new();
    Arc::clone(IDLE.get_or_init(|| Arc::new(RwLock::new(SessionRuntimeInfo::default()))))
}

struct ShardPooledConn {
    owner: std::sync::Weak<Instance>,
    canonical_db: Arc<str>,
    db_lower: Arc<str>,
    db_collation: &'static pockettsql_types::CollationInfo,
    compat_level: i32,
    conn: SessionConn,
    read_snapshot_active: bool,
    read_snapshot_epoch: u64,
    read_snapshot_wal_epoch: u64,
    synced_db_catalog_ver: u64,
    last_used: std::time::Instant,
}

impl ShardPooledConn {
    fn release_idle_memory(&mut self) {
        if self.read_snapshot_active {
            let _ = self.conn.execute_batch("COMMIT;");
            self.read_snapshot_active = false;
        }
        self.conn.release_sqlite_memory();
    }
}

const MAX_SHARD_POOL_CONNS: usize = 4;
const SHARD_POOL_IDLE_EVICT: std::time::Duration = std::time::Duration::from_secs(30);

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

/// Drop all pooled SQLite connections and thread-local L1 caches owned by the current I/O shard
/// thread (called on shutdown).
pub fn clear_shard_conn_pool() {
    SHARD_CONN_POOL.with(|p| {
        let mut v = p.borrow_mut();
        for entry in v.iter_mut() {
            entry.release_idle_memory();
        }
        v.clear();
    });
    clear_thread_l1_caches();
}

/// Release memory (`sqlite3_db_release_memory()` + `FastStmtCache::clear()`) on any idle pooled
/// connections in the current shard that have not been used for `max_idle`, and drop dead-instance
/// entries.
pub fn shrink_shard_conn_pool_idle(max_idle: std::time::Duration) {
    let now = std::time::Instant::now();
    SHARD_CONN_POOL.with(|p| {
        let mut v = p.borrow_mut();
        v.retain_mut(|entry| {
            if entry.owner.strong_count() == 0 {
                entry.release_idle_memory();
                return false;
            }
            if now.duration_since(entry.last_used) >= max_idle {
                entry.release_idle_memory();
            }
            true
        });
    });
}

pub use transaction::snapshot::release_shard_read_snapshots;

#[inline]
fn is_shard_conn_pool_enabled() -> bool {
    SHARD_CONN_POOL_ENABLED.with(|c| c.get())
}

static NEXT_FAST_STMT_CONN_ID: AtomicU64 = AtomicU64::new(1);

/// What @@TRANCOUNT adds to the open transactions.
#[derive(Clone, Copy)]
enum TranCount {
    Depth,
    /// A statement that writes a table has its own transaction, and counts it
    /// even inside the transaction of the session.
    Write,
    /// The module of INSERT ... EXECUTE.
    Execute(i32),
}

/// Per-session client identity reported in LOGIN7, stored out-of-line so idle
/// sessions don't retain a dedicated 952 B `SessionRuntimeInfo` when pooling.
#[derive(Debug, Clone, Default)]
struct ClientEndpointInfo {
    host_name: Box<str>,
    app_name: Box<str>,
    local_ip: Box<str>,
    local_port: i32,
    client_ip: Box<str>,
}

/// Cold session state allocated lazily on first use of variables, temp tables,
/// cursors, prepared handles, XML docs, bulk loads, triggers, error/catch state,
/// or non-default language/dateformat. Stays `None` (0 heap bytes) on idle and
/// steady-state OLTP connections.
pub(crate) struct ColdSessionState {
    pub(crate) vars: HashMap<String, (SqlType, SqlValue)>,
    pub(in crate::session) replay_inputs: Option<replay::StatementInputs>,
    pub(in crate::session) checkpoint_at_commit: Option<replay::Checkpoint>,
    pub(in crate::session) last_identity: Option<i64>,
    pub(in crate::session) scope_identity: Option<i64>,
    pub(in crate::session) try_depth: usize,
    pub(in crate::session) last_catch_error: Option<SqlError>,
    pub(in crate::session) prepared: HashMap<i32, rpc_dispatch::PreparedStatement>,
    pub(in crate::session) next_prep_handle: i32,
    pub(crate) temp_tables: HashMap<String, TableMeta>,
    pub(in crate::session) temp_counter: u64,
    /// The value of `temp_counter` when the batch began.
    pub(in crate::session) batch_temp_mark: u64,
    pub(in crate::session) dropped_temps: HashMap<String, TableMeta>,
    /// Declarations by physical name. ALTER TABLE builds new storage from them.
    pub(in crate::session) temp_definitions: HashMap<String, temp_alter::TempDefinition>,
    /// This transaction has dropped a global temporary table.
    pub(in crate::session) drops_globals: bool,
    pub(in crate::session) retired_temp_storage: Vec<String>,
    pub(in crate::session) identity_insert_table: Option<String>,
    /// True while already inside a batch/procedure scope whose Froid scalar UDF
    /// inlining pre-pass has run.
    pub(in crate::session) froid_in_scope: bool,
    pub(in crate::session) trigger_depth: u8,
    /// An INSERT takes the rows of the procedure that runs.
    pub(in crate::session) feeds_insert: bool,
    /// Indices into the active INSERT EXEC output list that came from a cursor FETCH.
    pub(in crate::session) fetch_result_indices: Vec<usize>,
    /// Table functions give no rows, because only the columns are wanted.
    pub(in crate::session) skips_functions: bool,
    /// The module of INSERT … EXEC failed, before the INSERT had a row.
    pub(in crate::session) source_failed: bool,
    /// The label that GOTO looks for inside the next statement.
    pub(in crate::session) entering: Option<String>,
    /// An INSERT reads the OUTPUT rows of the current write.
    pub(crate) nested_write: bool,
    /// The rows of OUTPUT before the row that fails, for the client.
    pub(in crate::session) sent_rows: Option<ResultSet>,
    /// What MERGE reads from the rows of its target.
    pub(crate) merge_images: Vec<String>,
    /// A failed write runs again to find its first bad row.
    pub(in crate::session) finds_bad_row: bool,
    /// The error of the statement comes from one of its triggers.
    pub(in crate::session) failed_in_trigger: bool,
    /// Savepoints of statements that have not ended.
    pub(in crate::session) open_boundaries: u32,
    /// The current statement of a doomed transaction writes only to a table variable.
    pub(in crate::session) variable_write: bool,
    /// @@ERROR after a RAISERROR that fails: the number that it asked for.
    pub(in crate::session) raised_number: Option<i32>,
    /// The batch of the client has a definition that does not compile.
    pub(in crate::session) wrong_definition: bool,
    /// @@ERROR at the end of the last trigger.
    pub(in crate::session) trigger_error: i32,
    /// The status of the last module without a RETURN value: its highest severity.
    pub(in crate::session) ended_severity: u8,
    /// The highest severity of the errors of this procedure. It gives the
    /// status of a procedure without a RETURN value.
    pub(in crate::session) worst_severity: u8,
    /// The table functions whose bodies run now.
    pub(in crate::session) function_depth: u32,
    pub(in crate::session) nestlevel: i32,
    pub(in crate::session) trancount_shown: TranCount,
    /// INSERT ... EXECUTE has begun the open transaction itself.
    pub(in crate::session) own_execute: bool,
    pub(in crate::session) xml_docs: HashMap<i32, (String, String)>,
    pub(in crate::session) next_xml_doc: i32,
    pub(in crate::session) pending_bulk: Option<PendingBulkInsert>,
    /// The current statement has taken locks.
    pub(in crate::session) statement_locks: bool,
    /// The rows that the current statement writes outside of a transaction.
    pub(in crate::session) statement_rows: Vec<(i64, String)>,
    pub(in crate::session) cursors: HashMap<String, CursorState>,
    pub(in crate::session) global_cursors: HashMap<String, CursorState>,
    pub(in crate::session) cursor_vars: HashMap<String, Option<CursorState>>,
    pub(in crate::session) cursor_output_handoff: HashMap<String, CursorState>,
    /// The cursor variables that sp_executesql gets, with the position of the argument.
    pub(in crate::session) cursor_arguments: Vec<(usize, String)>,
    pub(in crate::session) last_cursor_rows: i32,
    pub(in crate::session) api_cursors: HashMap<i32, ApiCursorState>,
    pub(in crate::session) api_prepared_cursors: HashMap<i32, (String, String)>,
    pub(in crate::session) next_api_cursor_handle: i32,
    pub(in crate::session) fetch_status: i32,
    pub(in crate::session) proc_id_stack: Vec<i64>,
    pub(crate) user_stack: Vec<String>,
    pub(in crate::session) module_users: execution_context::ModuleUsers,
    pub(in crate::session) param_scratch: Vec<rusqlite::types::Value>,
    pub(in crate::session) current_dml_verb: &'static str,
    pub(in crate::session) current_dml_target_oid: Option<i64>,
    /// A dynamic batch runs. Its USE ends with it.
    pub(in crate::session) quiet_database_change: bool,
    pub(in crate::session) journal: replay::Journal,
    pub(in crate::session) replica_vote: Option<(Arc<dyn pockettsql_catalog::ReplicationHook>, u64)>,
    pub(in crate::session) replica_boundary: bool,
    pub(in crate::session) approved_prefix: bool,
    pub(in crate::session) language: String,
    /// The current statement runs in the database that it changes.
    pub(in crate::session) moved: bool,
    pub(in crate::session) dateformat: String,
    pub(in crate::session) context_info: Option<Vec<u8>>,
    pub(in crate::session) proc_stack: Vec<String>,
    /// The running procedure as the caller wrote it, or the trigger. A
    /// dynamic batch has none.
    pub(in crate::session) module_name: Option<Arc<str>>,
    /// The schema of the running module. Its queries look for names there first.
    pub(in crate::session) module_schema: Option<Arc<str>>,
    /// The default schema of the user, if it is not `dbo`, and whether it exists.
    pub(in crate::session) user_schema: Option<(Arc<str>, bool)>,
    pub(in crate::session) last_catch_procedure: Option<String>,
    pub(in crate::session) active_trigger_stack: Vec<(i64, bool)>,
    pub(in crate::session) ownership_chain_schema: Option<String>,
    pub(in crate::session) in_ddl_trigger: bool,
    pub(in crate::session) ddl_trigger_rolled_back: bool,
    pub(in crate::session) transaction_trace: Option<transaction_events::Trace>,
    pub(in crate::session) pending_mars_transaction: Option<[u8; 8]>,
    pub(crate) app_role_cookie: Option<(String, Vec<u8>)>,
}

impl Default for ColdSessionState {
    fn default() -> Self {
        Self {
            vars: HashMap::new(),
            replay_inputs: None,
            checkpoint_at_commit: None,
            last_identity: None,
            scope_identity: None,
            try_depth: 0,
            last_catch_error: None,
            prepared: HashMap::new(),
            next_prep_handle: 1,
            temp_tables: HashMap::new(),
            temp_counter: 0,
            batch_temp_mark: 0,
            dropped_temps: HashMap::new(),
            temp_definitions: HashMap::new(),
            drops_globals: false,
            retired_temp_storage: Vec::new(),
            identity_insert_table: None,
            froid_in_scope: false,
            trigger_depth: 0,
            feeds_insert: false,
            fetch_result_indices: Vec::new(),
            skips_functions: false,
            source_failed: false,
            entering: None,
            nested_write: false,
            sent_rows: None,
            merge_images: Vec::new(),
            finds_bad_row: false,
            failed_in_trigger: false,
            open_boundaries: 0,
            variable_write: false,
            raised_number: None,
            wrong_definition: false,
            trigger_error: 0,
            ended_severity: 0,
            worst_severity: 0,
            function_depth: 0,
            nestlevel: 0,
            trancount_shown: TranCount::Depth,
            own_execute: false,
            xml_docs: HashMap::new(),
            next_xml_doc: 1,
            pending_bulk: None,
            statement_locks: false,
            statement_rows: Vec::new(),
            cursors: HashMap::new(),
            global_cursors: HashMap::new(),
            cursor_vars: HashMap::new(),
            cursor_output_handoff: HashMap::new(),
            cursor_arguments: Vec::new(),
            last_cursor_rows: 0,
            api_cursors: HashMap::new(),
            api_prepared_cursors: HashMap::new(),
            next_api_cursor_handle: 180150001,
            fetch_status: 0,
            proc_id_stack: Vec::new(),
            user_stack: Vec::new(),
            module_users: Default::default(),
            param_scratch: Vec::new(),
            current_dml_verb: "INSERT",
            current_dml_target_oid: None,
            quiet_database_change: false,
            journal: replay::Journal::default(),
            replica_vote: None,
            replica_boundary: false,
            approved_prefix: false,
            language: "us_english".into(),
            moved: false,
            dateformat: "mdy".into(),
            context_info: None,
            proc_stack: Vec::new(),
            module_name: None,
            module_schema: None,
            user_schema: None,
            last_catch_procedure: None,
            active_trigger_stack: Vec::new(),
            ownership_chain_schema: None,
            in_ddl_trigger: false,
            ddl_trigger_rolled_back: false,
            transaction_trace: None,
            pending_mars_transaction: None,
            app_role_cookie: None,
        }
    }
}

static EMPTY_COLD: std::sync::LazyLock<ColdSessionState> =
    std::sync::LazyLock::new(ColdSessionState::default);

type AttachedDbMap = HashMap<String, (String, Arc<()>)>;

pub struct Session {
    pub session_id: u64,
    pub(crate) instance: Arc<Instance>,
    pub(crate) shared: Arc<EngineShared>,
    pub(crate) runtime: Arc<RwLock<SessionRuntimeInfo>>,
    pub(crate) db_collation: &'static pockettsql_types::CollationInfo,
    pub(crate) null_eliminated: Arc<AtomicBool>,
    pub(crate) clock: Arc<pockettsql_catalog::SessionClock>,
    pub(crate) activity: Arc<pockettsql_catalog::activity::SessionActivity>,
    pub(crate) cancel_flag: Arc<AtomicBool>,
    pub(crate) db_access_revoked: Arc<AtomicBool>,
    pub(crate) conn: SessionConn,
    db_pin: Option<Arc<()>>,
    db_schema_ver: Arc<AtomicU64>,
    db_write_epoch: Arc<AtomicU64>,
    catalog_cache: Arc<DbCatalogCache>,
    query_store: Arc<DbQueryStore>,
    current_db_cached: Arc<str>,
    current_db_lower: Arc<str>,
    initial_db: Arc<str>,
    pub(crate) rowcount: i32,
    last_error: i32,
    read_snap_ops: u32,
    datefirst: i32,
    fast_exec_seq: u64,
    pending_fast_queries: u64,
    synced_db_catalog_ver: u64,
    read_snap_epoch: u64,
    read_snap_wal_epoch: u64,
    lock_timeout_ms: i64,
    rowcount_limit: i64,
    textsize: i64,
    // Counts resolutions, including hits on already-attached databases.
    // A shared plan cannot depend on a connection-local ATTACH alias.
    attachment_epoch: std::cell::Cell<u64>,
    attached_dbs: RefCell<Option<Box<AttachedDbMap>>>,
    /// The batch that `compile_check` reads now.
    compiled: RefCell<Option<Box<compile_check::Compiled>>>,
    transaction: transaction::State,
    tx_resources: Option<Box<transaction::Resources>>,
    cold: Option<Box<ColdSessionState>>,
    client_info: Option<Box<ClientEndpointInfo>>,
    isolation_level: IsolationLevel,
    deadlock_priority: i8,
    /// The last write failed on a constant, before its first row.
    failed_at_start: std::cell::Cell<bool>,
    pub(crate) default_collation: bool,
    pub(crate) nocount: bool,
    xact_abort: bool,
    fmtonly: bool,
    noexec: bool,
    showplan_all: bool,
    is_sysadmin_login: bool,
    slow_threshold_enabled: bool,
    read_snap_allowed: bool,
    read_snap_active: bool,
    stats_io: bool,
    stats_time: bool,
    showplan_text: bool,
    showplan_xml: bool,
    archiving_suppressed: bool,
    replication_suppressed: bool,
    in_execute_batch: bool,
    implicit_transactions: bool,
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
    /// True when the session holds only default resettable state (no SET option changes,
    /// temp tables, cursors, variables, locks, transactions, or DB switches since creation
    /// or the last `reset_connection`). Compiled OLTP fast-path queries preserve this flag,
    /// making pooled-connection `TDS_STATUS_RESETCONNECTION` O(1) with zero locks/allocs.
    reset_clean: bool,
}

#[derive(Debug, Clone)]
pub(super) struct StagedWrite {
    target_oid: i64,
    bound: pockettsql_binder::BoundWrite,
    params: Vec<rusqlite::types::Value>,
}

#[derive(Debug, Clone)]
pub(super) enum StagedTxOp {
    Write(StagedWrite),
    Savepoint(usize),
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
            let prefix = self.generation & !0xFFFF_FFFFu64;
            let low = (self.generation as u32).wrapping_add(1).max(1) as u64;
            self.generation = prefix | low;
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
    #[inline(always)]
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


/// A database that distinguishes `ID` from `id` keeps the answer for each.
fn object_key(name: &str) -> String {
    if pockettsql_types::collation::other_database_collation().is_some() { name.to_owned() } else { name.name_key() }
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

    #[inline]
    pub(crate) fn cold(&self) -> &ColdSessionState {
        match self.cold.as_deref() {
            Some(c) => c,
            None => &EMPTY_COLD,
        }
    }

    #[inline]
    pub(crate) fn cold_mut(&mut self) -> &mut ColdSessionState {
        self.cold
            .get_or_insert_with(|| Box::new(ColdSessionState::default()))
    }

    #[inline]
    pub(in crate::session) fn tx_res(&self) -> Option<&transaction::Resources> {
        self.tx_resources.as_deref()
    }

    #[inline]
    pub(in crate::session) fn tx_res_mut(&mut self) -> &mut transaction::Resources {
        self.tx_resources
            .get_or_insert_with(|| Box::new(transaction::Resources::default()))
    }

    #[inline]
    pub(in crate::session) fn has_attached_dbs(&self) -> bool {
        self.attached_dbs
            .borrow()
            .as_deref()
            .is_some_and(|m| !m.is_empty())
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
        let shared = Arc::new(EngineShared::new(
            metrics,
            parse_cache,
            pdef_cache,
            plan_cache,
            write_plan_cache,
        ));
        Self::new_with_engine_shared(instance, session_id, db_name, login_name, shared, false)
    }

    pub fn new_replay_session(
        instance: Arc<Instance>,
        db_name: &str,
        metrics: Arc<EngineMetrics>,
        parse_cache: ParseCache,
    ) -> Result<Self, SqlError> {
        let shared = Arc::new(EngineShared::new(
            metrics,
            parse_cache,
            Arc::new(SharedPdefCache::default()),
            Arc::new(SharedPlanCache::default()),
            Arc::new(SharedWritePlanCache::default()),
        ));
        let mut s = Self::new_with_engine_shared(instance, 0, db_name, "sa", shared, true)?;
        s.set_replay_mode(true);
        Ok(s)
    }

    pub(crate) fn new_with_engine_shared(
        instance: Arc<Instance>,
        session_id: u64,
        db_name: &str,
        login_name: &str,
        shared: Arc<EngineShared>,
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
        let is_sysadmin_login = login_trimmed.eq_ignore_ascii_case("sa");
        let inst_ptr = Arc::as_ptr(&instance);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let db_access_revoked = Arc::new(AtomicBool::new(false));
        // Validate restore, online, SINGLE_USER (924), and RESTRICTED_USER (916)
        // atomically BEFORE checking SHARD_CONN_POOL or opening a connection.
        let (canonical_initial, db_pin) = if bypass_restoring {
            (initial_db.to_string(), None)
        } else {
            let canon = instance
                .resolve_database_name(initial_db)?
                .ok_or_else(|| SqlError::database_not_found(initial_db))?;
            let pin = instance.acquire_db_access(
                &canon,
                session_id,
                login_trimmed,
                &db_access_revoked,
                &cancel_flag,
            )?;
            (canon, Some(pin))
        };
        let req_db_lower = canonical_initial.to_ascii_lowercase();
        let synced_db_catalog_ver = instance.db_catalog_version();
        let pooled_hit = if !bypass_restoring
            && is_shard_conn_pool_enabled()
            && instance.is_directory_mode()
        {
            SHARD_CONN_POOL.with(|pool| {
                pool.borrow()
                    .iter()
                    .find(|e| {
                        e.owner.as_ptr() == inst_ptr
                            && e.owner.strong_count() > 0
                            && e.synced_db_catalog_ver == synced_db_catalog_ver
                            && &*e.db_lower == req_db_lower.as_str()
                    })
                    .map(|e| {
                        (
                            Arc::clone(&e.canonical_db),
                            Arc::clone(&e.db_lower),
                            e.db_collation,
                            e.compat_level,
                        )
                    })
            })
        } else {
            None
        };

        let (current_db_cached, current_db_lower, runtime, conn, is_detached) =
            if let Some((canon_arc, lower_arc, pooled_collation, pooled_compat)) = pooled_hit {
                let mut rt_info = SessionRuntimeInfo::new(&*canon_arc, login_trimmed);
                rt_info.spid = session_id;
                rt_info.principals = instance.shared_principals();
                rt_info.app_locks = Some(Arc::clone(&instance.app_locks));
                rt_info.server = Some(Arc::clone(&instance.activity));
                rt_info.database_options = Arc::clone(&instance.database_options);
                rt_info.server_version = instance.sql_version();
                rt_info.compat_level = pooled_compat;
                rt_info.collation = pooled_collation;
                let runtime = Arc::new(RwLock::new(rt_info));
                (canon_arc, lower_arc, runtime, SessionConn::detached(), true)
            } else {
                let mut rt_info = SessionRuntimeInfo::new(&canonical_initial, login_trimmed);
                rt_info.spid = session_id;
                rt_info.principals = instance.shared_principals();
                rt_info.app_locks = Some(Arc::clone(&instance.app_locks));
                rt_info.server = Some(Arc::clone(&instance.activity));
                let runtime = Arc::new(RwLock::new(rt_info));
                let slot = RuntimeSlot::new(Arc::clone(&runtime));
                let (canon, raw_conn) = if bypass_restoring {
                    instance.open_database_connection_bypass_restoring_with_slot(
                        &canonical_initial,
                        slot.clone(),
                    )?
                } else {
                    instance.open_database_connection_with_slot(&canonical_initial, slot.clone())?
                };
                let db_compat = instance
                    .get_database_compat_level(&canon)
                    .unwrap_or_else(|_| instance.sql_version().default_compat_level());
                runtime.write().compat_level = db_compat;
                let canon_arc: Arc<str> = Arc::from(canon.as_str());
                let lower_arc: Arc<str> = Arc::from(canon.to_ascii_lowercase().as_str());
                (
                    canon_arc,
                    lower_arc,
                    runtime,
                    SessionConn::new(raw_conn, slot),
                    false,
                )
            };
        let (db_collation, null_eliminated, clock) = {
            let rt = runtime.read();
            (rt.collation, Arc::clone(&rt.null_eliminated), Arc::clone(&rt.clock))
        };
        let db_schema_ver = instance.db_schema_version_handle(&current_db_cached);
        let db_write_epoch = instance.db_write_epoch_handle(&current_db_cached);
        let read_snap_allowed = instance.is_directory_mode();
        // InlineBudget aborts any fast-path query at 50 ms and routes it to the
        // general path (which always times and records slow queries), so per-query
        // timing on the fast path is only needed when the threshold is <= 50 ms.
        let slow_threshold_enabled = {
            let t = shared.metrics.slow_query_threshold_ms.load(Ordering::Relaxed);
            t > 0 && t <= 50
        };
        let catalog_cache = instance.db_catalog_cache(&current_db_cached);
        let query_store = instance.query_store_handle(&current_db_cached);
        let initial_db_arc = Arc::clone(&current_db_cached);
        let activity = instance.activity.register(session_id, &runtime);
        let sess = Self {
            session_id,
            instance,
            shared,
            activity,
            runtime,
            db_collation,
            null_eliminated,
            clock,
            cancel_flag,
            db_access_revoked,
            conn,
            db_pin,
            db_schema_ver,
            db_write_epoch,
            catalog_cache,
            query_store,
            current_db_cached,
            current_db_lower,
            initial_db: initial_db_arc,
            rowcount: 0,
            last_error: 0,
            read_snap_ops: 0,
            datefirst: 7,
            fast_exec_seq: 0,
            pending_fast_queries: 0,
            synced_db_catalog_ver,
            read_snap_epoch: 0,
            read_snap_wal_epoch: 0,
            lock_timeout_ms: -1,
            rowcount_limit: 0,
            textsize: 2_147_483_647,
            attachment_epoch: std::cell::Cell::new(0),
            attached_dbs: RefCell::new(None),
            compiled: RefCell::new(None),
            transaction: transaction::State::default(),
            tx_resources: None,
            cold: None,
            client_info: None,
            isolation_level: IsolationLevel::ReadCommitted,
            deadlock_priority: 0,
            failed_at_start: std::cell::Cell::new(false),
            default_collation: db_collation.name == pockettsql_types::DEFAULT_COLLATION,
            nocount: false,
            xact_abort: false,
            fmtonly: false,
            noexec: false,
            showplan_all: false,
            is_sysadmin_login,
            slow_threshold_enabled,
            read_snap_allowed,
            read_snap_active: false,
            stats_io: false,
            stats_time: false,
            showplan_text: false,
            showplan_xml: false,
            archiving_suppressed: false,
            replication_suppressed: false,
            in_execute_batch: false,
            implicit_transactions: false,
            ansi_nulls: true,
            concat_null_yields_null: true,
            quoted_identifier: true,
            arithabort: false,
            arithignore: false,
            ansi_warnings: true,
            ansi_padding: true,
            ansi_null_dflt_on: true,
            cursor_close_on_commit: false,
            numeric_roundabort: false,
            parseonly: false,
            reset_clean: true,
        };
        if !is_detached {
            sess.attach_scalar_udf_hook();
            sess.sync_runtime_set_options();
        }
        Ok(sess)
    }

    /// Ensure this session has an attached SQLite `Connection`, borrowing one from the
    /// thread-local I/O shard pool in O(1) (zero locks, zero allocations) when available,
    /// and swapping this session's private `SessionRuntimeInfo` into the connection's
    /// `RuntimeSlot` so all UDFs/clocks/hooks see this session's isolated state.
    #[inline]
    pub fn attach_shard_conn(&mut self) -> Result<(), SqlError> {
        if self.conn.is_attached() {
            return Ok(());
        }
        let inst_ptr = Arc::as_ptr(&self.instance);
        let pooled = SHARD_CONN_POOL.with(|pool| {
            let mut v = pool.borrow_mut();
            let pos = v.iter().position(|e| {
                e.owner.as_ptr() == inst_ptr
                    && e.owner.strong_count() > 0
                    && *e.db_lower == *self.current_db_lower
            })?;
            Some(v.swap_remove(pos))
        });
        if let Some(p) = pooled
            && p.synced_db_catalog_ver == self.instance.db_catalog_version()
        {
            p.conn.swap_runtime(Arc::clone(&self.runtime));
            self.conn = p.conn;
            self.read_snap_active = p.read_snapshot_active;
            self.read_snap_epoch = p.read_snapshot_epoch;
            self.read_snap_wal_epoch = p.read_snapshot_wal_epoch;
            let cur_wal_epoch = self.instance.wal_reset_epoch();
            if self.read_snap_active && self.read_snap_wal_epoch != cur_wal_epoch {
                self.release_read_snapshot();
                release_shard_read_snapshots();
            }
            self.db_collation = p.db_collation;
            self.default_collation = p.db_collation.name == pockettsql_types::DEFAULT_COLLATION;
            self.synced_db_catalog_ver = p.synced_db_catalog_ver;
            self.current_db_cached = p.canonical_db;
            self.current_db_lower = p.db_lower;
            return Ok(());
        }
        let slot = RuntimeSlot::new(Arc::clone(&self.runtime));
        let (_canon, raw_conn) = self
            .instance
            .open_database_connection_with_slot(&self.current_db_cached, slot.clone())?;
        self.db_collation = self.runtime.read().collation;
        self.default_collation = self.db_collation.name == pockettsql_types::DEFAULT_COLLATION;
        self.conn.replace(raw_conn, slot);
        self.read_snap_active = false;
        self.read_snap_epoch = 0;
        self.read_snap_wal_epoch = 0;
        self.synced_db_catalog_ver = self.instance.db_catalog_version();
        self.attach_scalar_udf_hook();
        self.sync_runtime_set_options();
        Ok(())
    }

    /// Return this session's SQLite `Connection` (+ `FastStmtCache`) to the thread-local I/O
    /// shard pool while the session is idle or awaiting I/O / group-commit.
    ///
    /// Because all SQLite UDFs, clocks, sequences, and hooks read through `RuntimeSlot`,
    /// sessions can detach cleanly regardless of `SET` options, `LANGUAGE`, `DATEFIRST`,
    /// `CONTEXT_INFO`, `SESSION_CONTEXT`, `USE`, or `EXECUTE AS` state — only genuine
    /// connection-level SQLite pins (open TX, `#temp` tables, `ATTACH DATABASE`, or
    /// in-progress bulk loads) hold a dedicated connection.
    #[inline]
    pub fn detach_shard_conn_if_clean(&mut self) {
        if !self.conn.is_attached()
            || !self.read_snap_allowed
            || self.transaction.depth() != 0
            || self.transaction.storage_active()
            || self.has_attached_dbs()
        {
            return;
        }
        if self.tx_resources.as_deref().is_some_and(|r| {
            !r.enlisted_dbs.is_empty()
                || !r.staged_ops.is_empty()
                || r.committed_reader.is_some()
        }) {
            return;
        }
        if self.cold.as_deref().is_some_and(|c| {
            !c.temp_tables.is_empty()
                || !c.dropped_temps.is_empty()
                || !c.retired_temp_storage.is_empty()
                || c.pending_bulk.is_some()
        }) {
            return;
        }
        let cur_wal_epoch = self.instance.wal_reset_epoch();
        if self.read_snap_active {
            let wal_changed = self.read_snap_wal_epoch != cur_wal_epoch;
            if wal_changed
                || self.read_snap_epoch != self.db_write_epoch.load(Ordering::Acquire)
            {
                self.release_read_snapshot();
                if wal_changed {
                    release_shard_read_snapshots();
                }
            }
        }
        // Never pool an untracked storage transaction.
        if !self.read_snap_active && !self.conn.is_autocommit() {
            return;
        }
        self.conn.clear_cleanup();
        self.conn.swap_runtime(idle_runtime());
        let conn = std::mem::replace(&mut self.conn, SessionConn::detached());
        let read_snapshot_active = self.read_snap_active;
        let read_snapshot_epoch = self.read_snap_epoch;
        let read_snapshot_wal_epoch = self.read_snap_wal_epoch;
        self.read_snap_active = false;
        self.read_snap_epoch = 0;
        self.read_snap_wal_epoch = 0;
        let compat_level = self.runtime.read().compat_level;
        let now = std::time::Instant::now();
        let entry = ShardPooledConn {
            owner: Arc::downgrade(&self.instance),
            canonical_db: Arc::clone(&self.current_db_cached),
            db_lower: Arc::clone(&self.current_db_lower),
            db_collation: self.db_collation,
            compat_level,
            conn,
            read_snapshot_active,
            read_snapshot_epoch,
            read_snapshot_wal_epoch,
            synced_db_catalog_ver: self.synced_db_catalog_ver,
            last_used: now,
        };
        SHARD_CONN_POOL.with(|pool| {
            let mut v = pool.borrow_mut();
            // Evict entries belonging to dropped instances or idle beyond SHARD_POOL_IDLE_EVICT.
            v.retain_mut(|e| {
                if e.owner.strong_count() == 0
                    || now.duration_since(e.last_used) >= SHARD_POOL_IDLE_EVICT
                {
                    e.release_idle_memory();
                    return false;
                }
                true
            });
            // Cap total shard pool entries to MAX_SHARD_POOL_CONNS so memory stays strictly
            // bounded while allowing concurrent `spawn_blocking` fallbacks (e.g. large LOB rows)
            // without forcing open/close churn on sibling connections.
            if v.len() >= MAX_SHARD_POOL_CONNS {
                let mut evicted = v.remove(0);
                evicted.release_idle_memory();
            }
            v.push(entry);
        });
    }

    /// Release any held WAL read snapshot before parking across an idle TCP wait, then
    /// detach the SQLite connection to the shard pool when clean.
    #[inline]
    pub fn park_for_idle_wait(&mut self, is_io_shard: bool) {
        if self.conn.is_attached() {
            if self.read_snap_active {
                self.release_read_snapshot();
            }
            if is_io_shard {
                self.detach_shard_conn_if_clean();
            }
        }
    }

    /// HOST_NAME() and APP_NAME() as the client has sent them.
    pub fn set_client_names(&mut self, host: &str, app: &str) {
        if !host.is_empty() || !app.is_empty() {
            let ci = self
                .client_info
                .get_or_insert_with(|| Box::new(ClientEndpointInfo::default()));
            ci.host_name = Box::from(host);
            ci.app_name = Box::from(app);
        }
        let mut rt = self.runtime.write();
        rt.host_name = host.to_owned();
        rt.app_name = app.to_owned();
    }

    pub fn set_network_endpoints(&mut self, local_ip: String, local_port: i32, client_ip: String) {
        let ci = self
            .client_info
            .get_or_insert_with(|| Box::new(ClientEndpointInfo::default()));
        ci.local_ip = local_ip.clone().into_boxed_str();
        ci.local_port = local_port;
        ci.client_ip = client_ip.clone().into_boxed_str();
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

    /// True only when the session's server login is `sa` or a member of `sysadmin`.
    /// Never inspects `user_stack` or treats a login named `dbo` as sysadmin.
    pub(crate) fn is_server_sysadmin(&self) -> bool {
        let rt = self.runtime.read();
        let login = rt.login_name.to_ascii_lowercase();
        login == "sa"
            || rt
                .principals
                .read()
                .memberships
                .iter()
                .any(|(r, m)| r == "sysadmin" && m == &login)
    }

    /// True when no database-scoped impersonation (`EXECUTE AS USER`, application role,
    /// or `WITH EXECUTE AS` module) is active.
    pub(crate) fn has_server_admin_context(&self) -> bool {
        self.cold().user_stack.is_empty() && self.cold().app_role_cookie.is_none()
    }

    /// Whether the session holds `perm_upper` at server scope under its active context.
    /// Always returns `false` while database-scoped impersonation is active.
    pub(crate) fn has_server_permission(&self, perm_upper: &str) -> bool {
        if !self.has_server_admin_context() {
            return false;
        }
        if self.is_server_sysadmin() {
            return true;
        }
        let rt = self.runtime.read();
        let login = rt.login_name.to_ascii_lowercase();
        rt.principals
            .read()
            .has_server_permission(&login, perm_upper)
    }

    /// Whether `login_name` owns the current database or maps to a `db_owner` member in `self.conn`.
    pub(crate) fn is_login_db_owner_in_current_db(&self, login_name: &str) -> bool {
        if self
            .instance
            .database_owner(&self.current_db_cached)
            .is_some_and(|owner| owner.eq_ignore_ascii_case(login_name))
        {
            return true;
        }
        self.conn
            .query_row(
                "WITH RECURSIVE roles(pid) AS (
                    SELECT u.principal_id
                    FROM __sys_principals u
                    WHERE u.type = 'S'
                      AND (
                          u.login_name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                          OR (u.login_name IS NULL AND u.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS)
                      )
                    UNION
                    SELECT rm.role_principal_id
                    FROM __sys_role_members rm
                    JOIN roles ON roles.pid = rm.member_principal_id
                )
                SELECT EXISTS(
                    SELECT 1
                    FROM roles
                    JOIN __sys_principals r ON r.principal_id = roles.pid
                    WHERE r.name = 'db_owner' COLLATE SQL_Latin1_General_CP1_CI_AS
                )",
                params![login_name],
                |r| r.get::<_, bool>(0),
            )
            .unwrap_or(false)
    }

    /// Whether database principal `principal_name` is a member of `db_owner` in `self.conn`.
    pub(crate) fn is_principal_db_owner_in_current_db(&self, principal_name: &str) -> bool {
        self.conn
            .query_row(
                "WITH RECURSIVE roles(pid) AS (
                    SELECT u.principal_id
                    FROM __sys_principals u
                    WHERE u.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                    UNION
                    SELECT rm.role_principal_id
                    FROM __sys_role_members rm
                    JOIN roles ON roles.pid = rm.member_principal_id
                )
                SELECT EXISTS(
                    SELECT 1
                    FROM roles
                    JOIN __sys_principals r ON r.principal_id = roles.pid
                    WHERE r.name = 'db_owner' COLLATE SQL_Latin1_General_CP1_CI_AS
                )",
                params![principal_name],
                |r| r.get::<_, bool>(0),
            )
            .unwrap_or(false)
    }

    /// Return the database user mapped to `login_name` in `self.conn`, if any.
    pub(crate) fn mapped_db_user_for_login(&self, login_name: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT name FROM __sys_principals
                 WHERE type = 'S'
                   AND (
                       login_name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                       OR (login_name IS NULL AND name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS)
                   )
                 ORDER BY CASE WHEN login_name IS NOT NULL THEN 0 ELSE 1 END
                 LIMIT 1",
                params![login_name],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Handle any pending `WITH ROLLBACK IMMEDIATE` database eviction targeting this session.
    pub(crate) fn handle_db_eviction(&mut self) -> Result<(), SqlError> {
        if !self.db_access_revoked.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        let evicted = self.instance.take_evicted_dbs(self.session_id);
        if evicted.is_empty() {
            return Ok(());
        }
        let current_evicted = evicted
            .iter()
            .find(|(db, _)| db.same_name(&self.current_db_cached))
            .cloned();
        let enlisted_evicted = self.tx_res().and_then(|r| {
            evicted
                .iter()
                .find(|(db, _)| r.enlisted_dbs.contains_key(&db.to_ascii_lowercase()))
                .cloned()
        });
        let primary_eviction = current_evicted.clone().or(enlisted_evicted);

        if primary_eviction.is_none() && self.transaction.depth() == 0 && !self.transaction.storage_active() {
            // Only an idle autocommit attached DB cache entry was evicted; detach it quietly.
            let _ = self.detach_databases();
            self.cancel_flag.store(false, Ordering::Release);
            return Ok(());
        }

        self.disconnect_transaction();
        self.cancel_flag.store(false, Ordering::Release);
        let _ = self.detach_databases();

        if current_evicted.is_some() && !self.current_db_cached.same_name("master") {
            self.force_switch_to_master_after_eviction();
        }

        let (evicted_db, err_code) = primary_eviction.unwrap_or_else(|| evicted[0].clone());
        let login = self.runtime.read().login_name.clone();
        Err(match err_code {
            924 => SqlError::new(
                924,
                14,
                1,
                format!(
                    "Database '{evicted_db}' is already open and can only have one user at a time."
                ),
            ),
            916 => SqlError::new(
                916,
                14,
                1,
                format!(
                    "The server principal \"{login}\" is not able to access the database \"{evicted_db}\" under the current security context."
                ),
            ),
            942 => SqlError::new(
                942,
                14,
                4,
                format!("Database '{evicted_db}' cannot be opened because it is offline."),
            ),
            _ => SqlError::new(
                596,
                21,
                1,
                "Cannot continue the execution because the session is in the kill state.",
            ),
        })
    }

    fn force_switch_to_master_after_eviction(&mut self) {
        let login = self.runtime.read().login_name.clone();
        let Ok(pin) = self.instance.acquire_db_access(
            "master",
            self.session_id,
            &login,
            &self.db_access_revoked,
            &self.cancel_flag,
        ) else {
            self.db_pin = None;
            return;
        };
        let slot = RuntimeSlot::new(Arc::clone(&self.runtime));
        if let Ok((canonical, conn)) = self.instance.open_database_connection_with_slot("master", slot.clone()) {
            self.conn.clear_fast_stmts();
            self.conn.replace(conn, slot);
            self.db_pin = Some(pin);
            self.attach_scalar_udf_hook();
            *self.attached_dbs.borrow_mut() = None;
            if let Some(c) = self.cold.as_deref_mut() {
                c.user_stack.clear();
                c.app_role_cookie = None;
                c.user_schema = None;
            }
            {
                let mut rt = self.runtime.write();
                rt.open_symmetric_keys.clear();
                rt.current_user_name = "dbo".into();
                rt.impersonating_db_user = false;
                self.db_collation = rt.collation;
                self.default_collation = rt.collation.name == pockettsql_types::DEFAULT_COLLATION;
                pockettsql_types::collation::DatabaseCollation::change(rt.collation);
            }
            self.refresh_db_schema_handle(&canonical);
        } else {
            self.db_pin = None;
        }
    }

    pub(crate) fn is_current_principal_sysadmin(&self) -> bool {
        if let Some(impersonated) = self.cold().user_stack.last() {
            let who = impersonated.name_key();
            return who == "dbo" || who == "sa";
        }
        self.is_server_sysadmin()
    }

    pub fn set_replay_mode(&mut self, enabled: bool) {
        self.archiving_suppressed = enabled;
        self.replication_suppressed = enabled;
    }

    pub(super) fn parse_cached(&self, sql: &str) -> Result<ParsedBatchEntry, SqlError> {
        let _types = pockettsql_types::version::ServerTypes::enter(self.instance.sql_version());
        if !self.quoted_identifier {
            let parsed = parse_batches_with_options(sql, false)?;
            return Ok(build_parsed_batch_entry(parsed));
        }
        if sql.len() <= 8192 {
            let epoch = self.shared.parse_cache.epoch();
            let cache_ptr = Arc::as_ptr(&self.shared.parse_cache);
            let h = hash_str_fnv64(sql);
            let l1_hit = THREAD_PARSE_L1.with(|cell| {
                let mut l1 = cell.borrow_mut();
                let same_cache = l1.cache_ptr == cache_ptr
                    && l1.owner.as_ref().is_some_and(|w| w.strong_count() > 0);
                if !same_cache || l1.epoch != epoch {
                    l1.owner = Some(Arc::downgrade(&self.shared.parse_cache));
                    l1.cache_ptr = cache_ptr;
                    l1.epoch = epoch;
                    l1.entries.clear();
                    return None;
                }
                l1.entries
                    .iter()
                    .find(|(eh, ek, _)| *eh == h && &**ek == sql)
                    .map(|(_, _, cached)| cached.clone())
            });
            if let Some(cached) = l1_hit {
                return Ok(cached);
            }
            if let Some((k_arc, cached)) = self.shared.parse_cache.get_keyed(sql) {
                THREAD_PARSE_L1.with(|cell| {
                    let mut l1 = cell.borrow_mut();
                    if l1.cache_ptr == cache_ptr && l1.epoch == epoch {
                        if l1.entries.len() >= 16 {
                            l1.entries.remove(0);
                        }
                        l1.entries.push((h, k_arc, cached.clone()));
                    }
                });
                return Ok(cached);
            }
        }
        let parsed = parse_batches(sql)?;
        let entry = build_parsed_batch_entry(parsed);
        if sql.len() <= 8192 {
            let epoch = self.shared.parse_cache.epoch();
            let cache_ptr = Arc::as_ptr(&self.shared.parse_cache);
            let h = hash_str_fnv64(sql);
            let k_arc = self.shared.parse_cache.insert(sql, entry.clone());
            THREAD_PARSE_L1.with(|cell| {
                let mut l1 = cell.borrow_mut();
                let same_cache = l1.cache_ptr == cache_ptr
                    && l1.owner.as_ref().is_some_and(|w| w.strong_count() > 0);
                if !same_cache || l1.epoch != epoch {
                    l1.owner = Some(Arc::downgrade(&self.shared.parse_cache));
                    l1.cache_ptr = cache_ptr;
                    l1.epoch = epoch;
                    l1.entries.clear();
                }
                if l1.entries.len() >= 16 {
                    l1.entries.remove(0);
                }
                l1.entries.push((h, k_arc, entry.clone()));
            });
        }
        Ok(entry)
    }

    /// Parse a batch of the client and resolve its variables.
    pub(super) fn parse_client_text(&self, sql: &str) -> Result<ParsedBatchEntry, SqlError> {
        let parsed = self.parse_dynamic_text(sql, [])?;
        if let [batch] = parsed.batches.as_slice() {
            batch.variables.check([])?;
            self.check_batch(batch)?;
            self.check_text(sql, &batch.statements, [])?;
        }
        Ok(parsed)
    }

    /// Parse a text whose parameters come from a separate signature. An
    /// undeclared variable comes before the syntax error that follows it.
    pub(super) fn parse_dynamic_text<'a>(
        &self, sql: &str, parameters: impl IntoIterator<Item = (&'a str, bool)>,
    ) -> Result<ParsedBatchEntry, SqlError> {
        self.parse_cached(sql).map_err(|error| {
            pockettsql_parser::batch_errors(sql, self.quoted_identifier, parameters).unwrap_or(error)
        })
    }

    /// Plans of this session can use a temporary table that has changed.
    pub(crate) fn forget_plans(&mut self) {
        self.conn.clear_fast_stmts();
        if self.conn.is_attached() {
            self.conn.flush_prepared_statement_cache();
        }
        self.shared.pdef_cache.clear();
        clear_thread_l1_caches();
    }

    pub(crate) fn invalidate_db_schema(&mut self) {
        self.forget_plans();
        if self.transaction.depth() == 0 {
            let cur_db = self.current_db_cached.to_string();
            self.instance.bump_db_schema_version(&cur_db);
            let new_ver = self.db_schema_ver.load(Ordering::Acquire);
            self.catalog_cache.clear(new_ver);
        } else {
            self.transaction.mark_ddl();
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
        let Some(oid) = self.cold().current_dml_target_oid else {
            return self.with_write_scope(multi_step, outputs, execute);
        };
        // Fewer rows cannot repeat a key of a view.
        if self.cold().current_dml_verb != "DELETE" && oid > 0 && self.has_unique_view_index(oid)? {
            let start = outputs.len();
            let result = self.with_statement_boundary(self.transaction.depth() == 0, |session| {
                session.with_selected_constraints(oid, target, multi_step, outputs, execute)?;
                session.check_view_indexes(oid)
            });
            if result.is_err() {
                outputs.truncate(start);
            }
            return result;
        }
        self.with_selected_constraints(oid, target, multi_step, outputs, execute)
    }

    fn with_selected_constraints(
        &mut self,
        oid: i64,
        target: Option<&TableMeta>,
        multi_step: bool,
        outputs: &mut Vec<ExecOutput>,
        execute: impl FnOnce(&mut Self, &mut Vec<ExecOutput>) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        let delete = self.cold().current_dml_verb == "DELETE";
        let update = matches!(self.cold().current_dml_verb, "UPDATE" | "MERGE");
        let (disable_check, disable_fk): (bool, bool) = self.conn.query_row(
            "SELECT NOT ?2 AND EXISTS(SELECT 1 FROM __sys_check_constraints WHERE parent_object_id=?1 AND is_disabled=1),
                EXISTS(SELECT 1 FROM __sys_fks WHERE is_disabled=1 AND
                ((NOT ?2 AND parent_object_id=?1) OR ((?2 OR ?3) AND referenced_object_id=?1)))",
            params![oid, delete, update], |r| Ok((r.get(0)?, r.get(1)?))
        ).map_err(|e| self.map_sqlite_err(e))?;
        // Only files of older versions still store what is disabled.
        let stored = if disable_check || disable_fk { pockettsql_binder::ddl::stored_while_disabled(&self.conn, oid)? } else { (false, false) };
        let (disable_check, disable_fk) = (disable_check && stored.0, disable_fk && stored.1);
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
            || (disable_fk && (self.transaction.depth() != 0 || !self.conn.is_autocommit()))
            || ((delete || update) && incoming)
        {
            return Err(SqlError::internal("Cannot safely suspend selected constraints for this write."));
        }
        if self.transaction.depth() != 0 && !self.transaction.storage_active() {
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
            self.with_statement_boundary(false, |session| {
                session.with_write_scope(multi_step, outputs, execute)?;
                if verify {
                    let meta = target.ok_or_else(|| SqlError::internal("Missing constraint target."))?;
                    pockettsql_binder::validate_table_constraints_in_conn(&session.conn, &session.current_db(), meta, None, true)?;
                }
                Ok(())
            })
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
        self.transaction.catalog_refreshed();
        self.current_db_cached = Arc::from(db_name);
        pockettsql_types::hierarchy::enter_database(db_name);
        self.current_db_lower = Arc::from(db_name.to_ascii_lowercase().as_str());
        self.catalog_cache = self.instance.db_catalog_cache(db_name);
        self.catalog_cache.sync_ver(ver);
        self.query_store = self.instance.query_store_handle(db_name);
        self.synced_db_catalog_ver = self.instance.db_catalog_version();
    }

    pub fn shrink_idle_memory(&mut self) {
        self.release_read_snapshot();
        self.conn.release_sqlite_memory();
        if let Some(c) = self.cold.as_deref_mut()
            && c.param_scratch.capacity() > 64
        {
            c.param_scratch = Vec::new();
        }
    }

    #[inline(always)]
    pub(super) fn maybe_sync_db_cache(&mut self) {
        let cur = self.instance.db_catalog_version_relaxed();
        if self.synced_db_catalog_ver != cur {
            self.sync_db_cache_slow();
        }
    }

    #[cold]
    #[inline(never)]
    fn sync_db_cache_slow(&mut self) {
        if self.transaction.depth() == 0 && !self.transaction.storage_active() {
            let db = self.current_db_cached.to_string();
            if let Ok(ver) = self.instance.sync_db_cache_if_stale(&db, &self.conn) {
                self.synced_db_catalog_ver = ver;
            }
        }
    }

    /// The fast paths do not install the collation of the database or the
    /// language of the session, so they serve only the defaults.
    #[inline]
    pub(super) fn has_own_text_rules(&self) -> bool {
        !self.default_collation
            || self
                .cold
                .as_deref()
                .is_some_and(|c| c.language != "us_english")
    }

    /// The default collation of literals, variables and new columns while
    /// this session runs on the current thread.
    pub fn enter_database_collation(&self) -> (pockettsql_types::collation::DatabaseCollation, pockettsql_types::version::ServerTypes) {
        let outer = pockettsql_types::collation::DatabaseCollation::enter(self.database_collation());
        pockettsql_types::language::Language::change(&self.cold().language);
        pockettsql_types::hierarchy::enter_database(&self.current_db_cached);
        inline_budget::watch(&self.cancel_flag);
        (outer, pockettsql_types::version::ServerTypes::enter(self.instance.sql_version()))
    }

    #[inline]
    pub fn database_collation(&self) -> &'static pockettsql_types::CollationInfo {
        self.db_collation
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
        if let Ok((pdef, sql)) = self.prepared_sql(handle) {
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
        self.cold.as_deref().is_none_or(|c| c.temp_tables.is_empty())
            && (skip_tran || self.current_db_cached.same_name(&self.initial_db))
    }

    #[inline]
    pub fn is_reset_clean(&self) -> bool {
        self.reset_clean
    }

    pub(super) fn lock_wait(&self) -> pockettsql_catalog::locks::LockWait<'_> {
        pockettsql_catalog::locks::LockWait::interruptible(self.lock_timeout_ms, &self.cancel_flag)
    }

    #[inline]
    pub fn is_fast_inline_sql(&self, sql: &str) -> bool {
        if self.instance.lock_manager.has_holders() || self.lock_timeout_ms >= 0
            || contains_ascii_ignore_case(sql, "query_store") {
            return false;
        }
        self.parse_cached(sql)
            .map(|entry| entry.is_fast_inline)
            .unwrap_or(false)
    }


    pub(super) fn requires_catalog_execution(&self, tables: &[&ObjectName]) -> Result<bool, SqlError> {
        for &name in tables {
            // Admit only resolved local tables with known metadata. An absent
            // cache result can mean a catalog error, not an empty policy list.
            if name.db_name().is_some() || is_temp_or_var_obj(name) {
                return Ok(true);
            }
            let schema = name.schema_name().unwrap_or("dbo");
            let Some(tm) = self.find_table_cached(schema, name.table_name())? else {
                return Ok(true);
            };
            if tm.columns.iter().any(|c| c.masking_function.is_some())
                || self.cached_rls_policies(tm.object_id).is_none_or(|p| !p.is_empty())
                || self.cached_table_crypto_map(tm.object_id).is_none_or(|m| !m.is_empty())
                || !matches!(self.cached_temporal_meta(tm.object_id), Some(None))
                || (self.has_any_disabled_clustered_cached()
                    && self.has_disabled_clustered_index(tm.object_id))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn find_table_cached(&self, schema: &str, name: &str) -> Result<Option<TableMeta>, SqlError> {
        if self.transaction.schema_changed() {
            return find_table(&self.conn, schema, name);
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        let key = (schema.name_key(), object_key(name));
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
        if self.transaction.schema_changed() {
            return find_module(&self.conn, schema, name, obj_type);
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        let key = (
            schema.name_key(),
            name.name_key(),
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
        if self.transaction.schema_changed() {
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
        let c = self.cold_mut();
        c.last_identity = Some(id);
        c.scope_identity = Some(id);
    }

    pub(crate) fn run_bound_query_pub(
        &mut self,
        bound: &pockettsql_binder::BoundQuery,
    ) -> Result<ResultSet, SqlError> {
        self.run_bound_query(bound)
    }

    /// An INSERT into a table without an identity column forgets the last
    /// value, but not in a trigger: the caller still reads its own.
    pub(crate) fn clear_insert_identity(&mut self) {
        if let Some(c) = self.cold.as_deref_mut() {
            if c.trigger_depth > 0 {
                return;
            }
            c.scope_identity = None;
            c.last_identity = None;
        }
    }

    pub(crate) fn insert_output_rows(
        &self,
        target: &pockettsql_binder::binder::BoundOutputInto,
        rows: &[Vec<SqlValue>],
    ) -> Result<Option<i64>, SqlError> {
        let generated = self.insert_bound_rows(target, rows, None, &mut 0)?;
        Ok((target.generates_identity && !rows.is_empty())
            .then(|| generated.unwrap_or_else(|| self.conn.last_insert_rowid())))
    }

    fn insert_bound_rows(
        &self,
        target: &pockettsql_binder::binder::BoundOutputInto,
        rows: &[Vec<SqlValue>],
        explicit_id: Option<&ColumnCatalogMeta>,
        attempts: &mut i64,
    ) -> Result<Option<i64>, SqlError> {
        if rows.is_empty() {
            return Ok(None);
        }
        let mut writer = insert_flow::RowWriter::new(self, target)?;
        let mut last = None;
        for (index, row) in rows.iter().enumerate() {
            self.check_attention()?;
            // One call issues exactly one physical INSERT. Count the
            // conflicting attempt as well as the successful prefix.
            *attempts = i64::try_from(index + 1)
                .map_err(|_| SqlError::arithmetic_overflow("Bulk identity allocation count"))?;
            last = writer.push(self, row, explicit_id.filter(|_| index + 1 == rows.len()))?;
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
            self.check_attention()?;
            let params: Vec<rusqlite::types::Value> =
                row.iter().take(into_cols.len()).map(sql_value_to_sqlite_param).collect();
            stmt.execute(rusqlite::params_from_iter(params.iter()))
                .map_err(|e| self.map_sqlite_err(e))?;
        }
        Ok(())
    }

    pub(crate) fn insert_rows_into_physical_capturing(
        &self,
        meta: &TableMeta,
        into_cols: &[String],
        rows: &[Vec<SqlValue>],
    ) -> Result<Vec<Vec<SqlValue>>, SqlError> {
        if rows.is_empty() || into_cols.is_empty() {
            return Ok(Vec::new());
        }
        let images = dml_triggers::InsertImages::for_table(self, meta)?;
        let target_sql = if meta.physical_name.starts_with('"') {
            meta.physical_name.clone()
        } else {
            sqlite_ident(&meta.physical_name)
        };
        let cols_sql: Vec<String> = into_cols.iter().map(|c| sqlite_ident(c)).collect();
        let placeholders: Vec<String> = (1..=into_cols.len()).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "INSERT INTO {} ({}) VALUES ({}) RETURNING {}",
            target_sql,
            cols_sql.join(", "),
            placeholders.join(", "),
            images.returning
        );
        let mut stmt = self.conn.prepare(&sql).map_err(|e| self.map_sqlite_err(e))?;
        let mut captured = Vec::with_capacity(rows.len());
        for row in rows {
            self.check_attention()?;
            let params: Vec<rusqlite::types::Value> =
                row.iter().take(into_cols.len()).map(sql_value_to_sqlite_param).collect();
            let mut res = stmt
                .query(rusqlite::params_from_iter(params.iter()))
                .map_err(|e| self.map_sqlite_err(e))?;
            if let Some(returned) = res.next().map_err(|e| self.map_sqlite_err(e))? {
                captured.push(images.read(self, meta, returned)?);
            }
        }
        Ok(captured)
    }

    pub(crate) fn resolve_synonym_obj(&self, obj: &ObjectName) -> Result<Option<ObjectName>, SqlError> {
        pockettsql_binder::BindContext::new(&self.conn, self).resolve_synonym_target(obj)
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
        self.require_current_catalog(obj)?;
        let tbl = obj.table_name();
        if obj.parts.len() == 1
            && (tbl.starts_with('#') || tbl.starts_with('@'))
            && let Some(tm) = self.cold().temp_tables.get(&tbl.name_key())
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
        self.current_db_cached.to_string()
    }

    /// @@TRANCOUNT in the statement that runs.
    fn shown_trancount(&self) -> i32 {
        let depth = self.transaction.depth();
        match self.cold().trancount_shown {
            TranCount::Depth => depth,
            TranCount::Write => depth.max(1) + 1,
            TranCount::Execute(more) => depth + more,
        }
    }

    fn with_trancount<T>(&mut self, shown: TranCount, run: impl FnOnce(&mut Self) -> T) -> T {
        let previous = std::mem::replace(&mut self.cold_mut().trancount_shown, shown);
        self.share_trancount();
        let result = run(self);
        self.cold_mut().trancount_shown = previous;
        result
    }

    /// Functions read the count from the runtime.
    fn share_trancount(&self) {
        let count = self.shown_trancount();
        if self.runtime.read().trancount != count {
            self.runtime.write().trancount = count;
        }
    }

    pub fn trancount(&self) -> i32 {
        self.transaction.depth()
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
            self.current_user_name(), object_id, "SELECT", self.cold().ownership_chain_schema.as_deref())
    }

    fn check_output_destination(&self, name: &ObjectName, target: &TableMeta, names: &[String]) -> Result<(), SqlError> {
        if (!name.table_name().starts_with("##") || self.is_own_temp(name.table_name()))
            && (name.parts.len() == 1 || name.db_name().is_some_and(|db| db.eq_ignore_ascii_case("tempdb")))
            && self.cold().temp_tables.get(&name.table_name().name_key())
                .is_some_and(|local| local.physical_name == target.physical_name && local.object_id == target.object_id)
        {
            return self.validate_output_identity(target, names);
        }
        if name.db_name().is_some_and(|db| !db.same_name(&self.current_db_cached))
            || name.table_name().starts_with("##")
        {
            return Err(SqlError::internal("OUTPUT INTO across database catalogs is unsupported."));
        }
        let oid = target.object_id;
        let display = name.display();
        self.validate_output_identity(target, names)?;
        self.check_table_clustered_index_enabled(oid, &display)?;
        if !self.is_current_principal_sysadmin() {
            crate::security::check_object_permission_with_chain(&self.conn, &self.current_db_cached,
                self.current_user_name(), oid, "INSERT", self.cold().ownership_chain_schema.as_deref())?;
        }
        if self.triggers_for_table_cached(oid)?.iter().any(|t| !t.is_disabled) {
            return Err(SqlError::new(331, 16, 1, format!(
                "The target table '{display}' of the OUTPUT INTO clause cannot have any enabled triggers.")));
        }
        let (key, check): (Option<String>, Option<String>) = self.conn.query_row(
            "SELECT (SELECT name FROM __sys_fks WHERE ?1 IN (parent_object_id, referenced_object_id) AND is_disabled=0 LIMIT 1),
                    (SELECT name FROM __sys_check_constraints WHERE parent_object_id=?1 AND is_disabled=0 LIMIT 1)",
            [oid], |r| Ok((r.get(0)?, r.get(1)?)),
        ).map_err(|e| self.map_sqlite_err(e))?;
        if let Some(key) = key {
            return Err(SqlError::new(332, 16, 1, format!(
                "The target table '{display}' of the OUTPUT INTO clause cannot be on either side of a (primary key, foreign key) relationship. Found reference constraint '{key}'.")));
        }
        if let Some(check) = check {
            return Err(SqlError::new(333, 16, 1, format!(
                "The target table '{display}' of the OUTPUT INTO clause cannot have any enabled check constraints or any enabled rules. Found check constraint or rule '{check}'.")));
        }
        Ok(())
    }

    fn get_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
        let name = name.name_key();
        self.compiled_variable(&name).unwrap_or_else(|| self.cold().vars.get(&name).cloned())
    }

    fn get_sys_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
        let cold = self.cold();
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
            "TRANCOUNT" => Some((SqlType::Int, SqlValue::Int(self.shown_trancount()))),
            "IDENTITY" => Some((
                SqlType::Decimal {
                    precision: 38,
                    scale: 0,
                },
                match cold.last_identity {
                    Some(id) => SqlValue::Decimal(SqlDecimal::from_i64(id)),
                    None => SqlValue::Null,
                },
            )),
            "ERROR" => Some((SqlType::Int, SqlValue::Int(self.last_error))),
            "FETCH_STATUS" => Some((SqlType::Int, SqlValue::Int(cold.fetch_status))),
            "CURSOR_ROWS" => Some((SqlType::Int, SqlValue::Int(cold.last_cursor_rows))),
            "PROCID" => Some((
                SqlType::Int,
                SqlValue::Int(*cold.proc_id_stack.last().unwrap_or(&0) as i32),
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
                Some((SqlType::VarBinary(Some(8)), SqlValue::Binary(rv.to_be_bytes().to_vec())))
            }
            "NESTLEVEL" => Some((SqlType::Int, SqlValue::Int(cold.nestlevel))),
            "LANGUAGE" => Some((
                SqlType::NVarChar(Some(128)),
                SqlValue::String(cold.language.clone()),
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
                SqlValue::SmallInt(self.transaction.xact_state()),
            )),
            other => builtin_static_sys_var(other),
        }
    }

    #[allow(clippy::misnamed_getters)]
    fn last_identity(&self) -> Option<i64> {
        // Used by binder's SCOPE_IDENTITY(); @@IDENTITY reads self.last_identity directly.
        self.cold().scope_identity
    }

    fn last_catch_error(&self) -> Option<&SqlError> {
        self.cold().last_catch_error.as_ref()
    }

    fn last_catch_procedure(&self) -> Option<&str> {
        self.cold().last_catch_procedure.as_deref()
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
        self.cold()
            .active_trigger_stack
            .iter()
            .filter(|(oid, is_io)| {
                obj_id.is_none_or(|f| *oid == f) && type_filter.is_none_or(|io| *is_io == io)
            })
            .count() as i32
    }

    fn temp_index_rows(&self) -> Vec<serde_json::Value> {
        self.cold().temp_tables.iter().filter(|(name, _)| name.starts_with('#')).flat_map(|(_, table)| self.index_rows(table)).collect()
    }

    fn is_dropped_global(&self, name: &str) -> bool {
        Session::is_dropped_global(self, name)
    }

    fn find_temp_table(&self, name: &str) -> Option<TableMeta> {
        self.cold().temp_tables.get(&name.name_key()).cloned()
    }

    fn temp_indexes(&self, table: &TableMeta) -> Result<Option<std::collections::BTreeMap<i64, pockettsql_binder::ScanIndex>>, SqlError> {
        self.temp_scan_indexes(table)
    }

    fn temp_tables(&self) -> Vec<TableMeta> {
        self.cold().temp_tables.iter().filter(|(name, _)| name.starts_with('#')).map(|(_, table)| table.clone()).collect()
    }

    fn get_xml_doc(&self, handle: i32) -> Option<(String, String)> {
        self.cold().xml_docs.get(&handle).cloned()
    }

    fn current_user(&self) -> &str {
        self.current_user_name()
    }

    fn user_schema(&self) -> (&str, bool) {
        self.cold().user_schema.as_ref().map_or(("dbo", true), |(schema, exists)| (schema, *exists))
    }

    fn has_unmask(&self) -> bool {
        crate::security::has_unmask_permission(&self.conn, self.current_user_name())
    }

    fn compat_level(&self) -> i32 {
        self.runtime.read().compat_level
    }

    fn note_null_eliminated(&self) {
        self.runtime.read().null_eliminated.store(true, Ordering::Relaxed);
    }

    fn server_level(&self) -> i32 {
        self.runtime.read().server_version.default_compat_level()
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
        &self.cold().dateformat
    }

    fn rowcount_limit(&self) -> i64 {
        self.rowcount_limit
    }

    fn current_database(&self) -> String {
        self.current_db()
    }

    fn cached_database_id(&self) -> Option<u32> {
        if self.transaction.schema_changed() {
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
        if self.transaction.schema_changed() {
            return find_synonym(&self.conn, schema, name).ok();
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        let key = (schema.name_key(), object_key(name));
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
        if self.transaction.schema_changed() {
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
        if self.transaction.schema_changed() {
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
        if self.transaction.schema_changed() {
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

    fn attach_external_db(&self, db: &str) -> Result<Option<String>, SqlError> {
        if db.same_name(&self.current_db_cached) {
            return Ok(Some("main".to_string()));
        }
        let canonical = self
            .instance
            .resolve_database_name(db)?
            .ok_or_else(|| SqlError::database_not_found(db))?;
        self.instance.require_online(&canonical)?;
        self.attachment_epoch.set(self.attachment_epoch.get().wrapping_add(1));
        let db_key = canonical.to_ascii_lowercase();
        if !self.db_access_revoked.load(Ordering::Acquire)
            && let Some((a, _)) = self.attached_dbs.borrow().as_deref().and_then(|m| m.get(&db_key))
        {
            return Ok(Some(a.clone()));
        }
        let login = self.runtime.read().login_name.clone();
        let pin = self.instance.acquire_db_access(
            &canonical,
            self.session_id,
            &login,
            &self.db_access_revoked,
            &self.cancel_flag,
        )?;
        if let Some((a, _)) = self.attached_dbs.borrow().as_deref().and_then(|m| m.get(&db_key)) {
            return Ok(Some(a.clone()));
        }
        let (canonical, dsn) = self.instance.db_attach_spec(&canonical)?;
        let alias = format!(
            "__ext_{}",
            canonical
                .name_key()
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect::<String>()
        );
        self.conn
            .execute(
                &format!("ATTACH DATABASE ?1 AS {}", sqlite_ident(&alias)),
                rusqlite::params![dsn],
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        self.attached_dbs
            .borrow_mut()
            .get_or_insert_with(|| Box::new(HashMap::new()))
            .insert(db_key, (alias.clone(), pin));
        Ok(Some(alias))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.pending_fast_queries > 0 {
            self.shared
                .metrics
                .inc_queries_by_for_session(self.session_id, self.pending_fast_queries);
            self.pending_fast_queries = 0;
        }
        if self.conn.is_attached() {
            if is_shard_conn_pool_enabled()
                && self.transaction.depth() == 0
                && !self.transaction.storage_active()
                && self.tx_resources.as_deref().is_none_or(|r| r.enlisted_dbs.is_empty())
            {
                self.release_read_snapshot();
                self.detach_shard_conn_if_clean();
            }
            if self.conn.is_attached() {
                self.release_read_snapshot();
                // Disconnect is an implicit rollback. Preserve allocated identities
                // and release transaction locks in the same order as ROLLBACK.
                self.disconnect_transaction();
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
        self.instance.clear_session_evictions(self.session_id);
    }
}

#[cfg(test)]
mod layout_and_pool_tests {
    use super::*;

    #[test]
    fn session_hot_size_is_compact_and_cold_stays_lazy() {
        let sz = std::mem::size_of::<Session>();
        eprintln!("[session_layout] size_of::<Session>() = {sz} bytes");
        assert!(
            sz <= 512,
            "Expected Session hot struct <= 512 B, got {sz} B"
        );
        let engine = crate::Engine::new(Instance::in_memory().unwrap());
        let session = engine.open_session("master", "sa").unwrap();
        assert!(
            session.cold.is_none(),
            "Fresh session must not eagerly allocate ColdSessionState"
        );
        assert!(
            session.tx_resources.is_none(),
            "Fresh session must not eagerly allocate tx_resources"
        );
    }

    #[test]
    fn detach_shard_conn_allows_clean_non_fast_path_select() {
        let dir = std::env::temp_dir().join(format!(
            "pockettsql_pool_detach_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        set_shard_conn_pool_enabled(true);
        {
            let instance = Arc::new(Instance::open_dir(&dir).unwrap());
            let engine = crate::Engine::new(Arc::clone(&instance));
            let mut s1 = engine.open_session("master", "sa").unwrap();
            // General-path batch flips `reset_clean = false`, but leaves no TX/#temp/ATTACH/SET changes.
            let _ = s1.execute_batch("SELECT 1 AS x").unwrap();
            assert!(!s1.is_reset_clean());
            s1.detach_shard_conn_if_clean();
            assert!(
                !s1.conn.is_attached(),
                "Clean non-fast-path session must detach back to SHARD_CONN_POOL"
            );
            // A second session opening on the same shard should hit SHARD_CONN_POOL directly!
            let mut s2 = engine.open_session("master", "sa").unwrap();
            assert!(
                !s2.conn.is_attached(),
                "Second session on shard must reuse pooled connection lazily"
            );
            s2.attach_shard_conn().unwrap();
            assert!(s2.conn.is_attached());
            s2.detach_shard_conn_if_clean();
        }
        clear_shard_conn_pool();
        set_shard_conn_pool_enabled(false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_slot_isolates_pooled_sessions_across_set_options_and_security_context() {
        let dir = std::env::temp_dir().join(format!(
            "pockettsql_runtime_slot_iso_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        set_shard_conn_pool_enabled(true);
        {
            let instance = Arc::new(Instance::open_dir(&dir).unwrap());
            let engine = crate::Engine::new(Arc::clone(&instance));
            let mut s1 = engine.open_session("master", "sa").unwrap();
            s1.execute_batch("CREATE DATABASE IsoDb").unwrap();
            s1.execute_batch(
                "SET DATEFIRST 1; \
                 SET LANGUAGE German; \
                 SET CONTEXT_INFO 0xDEADBEEF; \
                 EXEC sp_set_session_context N'tenant', N'alpha'; \
                 EXECUTE AS USER = 'guest';",
            )
            .unwrap();
            // Even with custom SET/LANGUAGE/CONTEXT_INFO/SESSION_CONTEXT/EXECUTE AS, RuntimeSlot
            // allows clean detach back to SHARD_CONN_POOL.
            s1.detach_shard_conn_if_clean();
            assert!(
                !s1.conn.is_attached(),
                "Session with SET/runtime state must still detach via RuntimeSlot"
            );

            // Second session on the same shard borrows the SAME underlying SQLite Connection.
            let mut s2 = engine.open_session("master", "sa").unwrap();
            assert!(!s2.conn.is_attached(), "s2 must reuse pooled slot lazily");
            s2.attach_shard_conn().unwrap();
            let res2 = s2
                .execute_batch(
                    "SELECT @@DATEFIRST, @@LANGUAGE, CONTEXT_INFO(), USER_NAME(), @@SPID, DB_NAME(), SESSION_CONTEXT(N'tenant')",
                )
                .unwrap();
            let ExecOutput::ResultSet(rs2) = &res2[0] else {
                panic!("expected ResultSet for s2");
            };
            assert_eq!(rs2.rows[0][0], SqlValue::TinyInt(7));
            assert_eq!(rs2.rows[0][1], SqlValue::String("us_english".into()));
            assert_eq!(rs2.rows[0][2], SqlValue::Null);
            assert_eq!(rs2.rows[0][3], SqlValue::String("dbo".into()));
            assert_eq!(rs2.rows[0][4], SqlValue::SmallInt(s2.session_id as i16));
            assert_eq!(rs2.rows[0][5], SqlValue::String("master".into()));
            assert_eq!(rs2.rows[0][6], SqlValue::Null);
            // Switch s2 to IsoDb, detach, and verify s1 remains on master with all its own state.
            s2.execute_batch("USE IsoDb").unwrap();
            let db2 = s2.execute_batch("SELECT DB_NAME()").unwrap();
            let ExecOutput::ResultSet(rs2_db) = &db2[0] else {
                panic!("expected ResultSet");
            };
            assert_eq!(rs2_db.rows[0][0], SqlValue::String("IsoDb".into()));
            s2.detach_shard_conn_if_clean();
            assert!(!s2.conn.is_attached());

            // Re-attach s1 and confirm 100% of s1's state survived intact.
            s1.attach_shard_conn().unwrap();
            let res1 = s1
                .execute_batch(
                    "SELECT @@DATEFIRST, @@LANGUAGE, CONTEXT_INFO(), USER_NAME(), @@SPID, DB_NAME(), SESSION_CONTEXT(N'tenant')",
                )
                .unwrap();
            let ExecOutput::ResultSet(rs1) = &res1[0] else {
                panic!("expected ResultSet for s1");
            };
            assert_eq!(rs1.rows[0][0], SqlValue::TinyInt(1));
            assert_eq!(rs1.rows[0][1], SqlValue::String("Deutsch".into()));
            let mut expected_ctx = vec![0u8; 128];
            expected_ctx[..4].copy_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
            assert_eq!(rs1.rows[0][2], SqlValue::Binary(expected_ctx));
            assert_eq!(rs1.rows[0][3], SqlValue::String("guest".into()));
            assert_eq!(rs1.rows[0][4], SqlValue::SmallInt(s1.session_id as i16));
            assert_eq!(rs1.rows[0][5], SqlValue::String("master".into()));
            assert!(
                matches!(
                    &rs1.rows[0][6],
                    SqlValue::Variant { value, .. } if **value == SqlValue::String("alpha".into())
                ),
                "expected Variant(alpha), got {:?}",
                rs1.rows[0][6]
            );
            assert_ne!(s1.session_id, s2.session_id);
            s1.detach_shard_conn_if_clean();

            // Also verify scalar UDF hook (`tsql_eval_scalar_udf`) follows RuntimeSlot across pooled sessions.
            s1.attach_shard_conn().unwrap();
            s1.execute_batch("REVERT;").unwrap();
            s1.execute_batch("CREATE FUNCTION dbo.f_who() RETURNS INT AS BEGIN RETURN @@SPID END;")
                .unwrap();
            let udf1 = s1.execute_batch("SELECT dbo.f_who()").unwrap();
            let ExecOutput::ResultSet(rs_u1) = &udf1[0] else {
                panic!("expected ResultSet for udf1");
            };
            assert_eq!(rs_u1.rows[0][0], SqlValue::Int(s1.session_id as i32));
            s1.detach_shard_conn_if_clean();

            let mut s3 = engine.open_session("master", "sa").unwrap();
            assert!(!s3.conn.is_attached());
            s3.attach_shard_conn().unwrap();
            let udf3 = s3.execute_batch("SELECT dbo.f_who()").unwrap();
            let ExecOutput::ResultSet(rs_u3) = &udf3[0] else {
                panic!("expected ResultSet for udf3");
            };
            assert_eq!(rs_u3.rows[0][0], SqlValue::Int(s3.session_id as i32));
            assert_ne!(s3.session_id, s1.session_id);
            s3.detach_shard_conn_if_clean();
        }
        clear_shard_conn_pool();
        set_shard_conn_pool_enabled(false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wal_reset_epoch_releases_held_read_snapshots() {
        let dir = std::env::temp_dir().join(format!(
            "pockettsql_wal_reset_snap_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        set_shard_conn_pool_enabled(true);
        {
            let instance = Arc::new(Instance::open_dir(&dir).unwrap());
            let engine = crate::Engine::new(Arc::clone(&instance));
            let mut s = engine.open_session("master", "sa").unwrap();
            s.prepare_read_snapshot().unwrap();
            assert!(s.has_read_snapshot());
            assert!(!s.conn.is_autocommit());
            // Simulate WriteCoordinator bumping wal_reset_epoch on WAL soft cap.
            instance
                .wal_reset_epoch_handle()
                .fetch_add(1, Ordering::Release);
            s.retire_stale_snapshot();
            assert!(!s.has_read_snapshot());
            assert!(s.conn.is_autocommit());
            // Re-acquire snapshot, detach into shard pool, bump wal_reset_epoch again,
            // and verify attach drops the stale pooled snapshot immediately.
            s.prepare_read_snapshot().unwrap();
            assert!(s.has_read_snapshot());
            s.detach_shard_conn_if_clean();
            instance
                .wal_reset_epoch_handle()
                .fetch_add(1, Ordering::Release);
            s.attach_shard_conn().unwrap();
            assert!(!s.has_read_snapshot());
            assert!(s.conn.is_autocommit());
        }
        clear_shard_conn_pool();
        set_shard_conn_pool_enabled(false);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
