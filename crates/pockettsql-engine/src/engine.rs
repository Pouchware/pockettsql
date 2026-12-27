use ahash::AHashMap as HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use pockettsql_catalog::{Instance, QueryStoreEntry, SessionRuntimeInfo};
use pockettsql_parser::{Batch, Expr, SelectItem, SetExpr, Stmt, parse_batches};
use pockettsql_types::{ColumnMeta, SqlError, SqlType};
use parking_lot::{Mutex, RwLock};
use rusqlite::OptionalExtension;

use crate::broker_agent::run_msdb_job_by_id;
use crate::session::Session;

#[repr(align(128))]
#[derive(Debug, Default)]
pub struct QueryMetricsShard {
    pub total_queries: AtomicU64,
    pub total_query_duration_us: AtomicU64,
    pub latency_buckets: [AtomicU64; 7],
}

#[derive(Debug)]
pub struct EngineMetrics {
    pub active_connections: AtomicU64,
    pub total_connections: AtomicU64,
    pub rejected_connections: AtomicU64,
    pub auth_failures: AtomicU64,
    pub rate_limited_logins: AtomicU64,
    pub total_queries: AtomicU64,
    pub total_errors: AtomicU64,
    pub query_timeouts: AtomicU64,
    pub slow_queries: AtomicU64,
    pub slow_query_threshold_ms: AtomicU64,
    pub work_mem_bytes: AtomicUsize,
    pub total_query_duration_us: AtomicU64,
    pub busy_retries: AtomicU64,
    pub bulk_rows_inserted: AtomicU64,
    pub wal_checkpoints: AtomicU64,
    pub group_commit_batches: AtomicU64,
    pub group_commit_ops: AtomicU64,
    write_coordinator: std::sync::OnceLock<Arc<pockettsql_catalog::WriteCoordinator>>,
    /// Cumulative Prometheus histogram buckets (le = 1ms, 5ms, 25ms, 100ms, 500ms, 2s, +Inf).
    pub latency_buckets_ms: [AtomicU64; 7],
    shards: [QueryMetricsShard; 16],
    pub error_counts: Mutex<HashMap<i32, u64>>,
    pub started_at: Instant,
}

impl Default for EngineMetrics {
    fn default() -> Self {
        Self {
            active_connections: AtomicU64::new(0),
            total_connections: AtomicU64::new(0),
            rejected_connections: AtomicU64::new(0),
            auth_failures: AtomicU64::new(0),
            rate_limited_logins: AtomicU64::new(0),
            total_queries: AtomicU64::new(0),
            total_errors: AtomicU64::new(0),
            query_timeouts: AtomicU64::new(0),
            slow_queries: AtomicU64::new(0),
            slow_query_threshold_ms: AtomicU64::new(500),
            work_mem_bytes: AtomicUsize::new(64 * 1024 * 1024),
            total_query_duration_us: AtomicU64::new(0),
            busy_retries: AtomicU64::new(0),
            bulk_rows_inserted: AtomicU64::new(0),
            wal_checkpoints: AtomicU64::new(0),
            group_commit_batches: AtomicU64::new(0),
            group_commit_ops: AtomicU64::new(0),
            write_coordinator: std::sync::OnceLock::new(),
            latency_buckets_ms: std::array::from_fn(|_| AtomicU64::new(0)),
            shards: std::array::from_fn(|_| QueryMetricsShard::default()),
            error_counts: Mutex::new(HashMap::new()),
            started_at: Instant::now(),
        }
    }
}

impl EngineMetrics {
    const LATENCY_BOUNDS_US: [u64; 6] = [1_000, 5_000, 25_000, 100_000, 500_000, 2_000_000];
    const LATENCY_LABELS: [&'static str; 7] = ["0.001", "0.005", "0.025", "0.1", "0.5", "2.0", "+Inf"];

    #[inline]
    pub fn inc_queries_for_session(&self, session_id: u64) {
        self.shards[(session_id as usize) & 15]
            .total_queries
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn inc_queries_by_for_session(&self, session_id: u64, delta: u64) {
        self.shards[(session_id as usize) & 15]
            .total_queries
            .fetch_add(delta, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_query_duration_for_session(&self, session_id: u64, us: u64) -> bool {
        let shard = &self.shards[(session_id as usize) & 15];
        shard.total_query_duration_us.fetch_add(us, Ordering::Relaxed);
        let bucket_idx = Self::LATENCY_BOUNDS_US
            .iter()
            .position(|&b| us <= b)
            .unwrap_or(6);
        shard.latency_buckets[bucket_idx].fetch_add(1, Ordering::Relaxed);
        let threshold_ms = self.slow_query_threshold_ms.load(Ordering::Relaxed);
        if threshold_ms > 0 && us >= threshold_ms.saturating_mul(1_000) {
            self.slow_queries.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    pub fn record_query_duration_us(&self, us: u64) -> bool {
        self.record_query_duration_for_session(0, us)
    }

    pub fn total_queries_count(&self) -> u64 {
        let mut total = self.total_queries.load(Ordering::Relaxed);
        for s in &self.shards {
            total += s.total_queries.load(Ordering::Relaxed);
        }
        total
    }

    pub fn record_error(&self, code: i32) {
        self.total_errors.fetch_add(1, Ordering::Relaxed);
        let mut map = self.error_counts.lock();
        *map.entry(code).or_insert(0) += 1;
    }

    pub fn render_prometheus(&self, db_count: usize, total_disk_bytes: u64) -> String {
        let active = self.active_connections.load(Ordering::Relaxed);
        let conns = self.total_connections.load(Ordering::Relaxed);
        let rejected = self.rejected_connections.load(Ordering::Relaxed);
        let auth_fail = self.auth_failures.load(Ordering::Relaxed);
        let rate_limited = self.rate_limited_logins.load(Ordering::Relaxed);
        let queries = self.total_queries_count();
        let errors = self.total_errors.load(Ordering::Relaxed);
        let timeouts = self.query_timeouts.load(Ordering::Relaxed);
        let slow = self.slow_queries.load(Ordering::Relaxed);
        let mut dur_us = self.total_query_duration_us.load(Ordering::Relaxed);
        let mut exact_buckets = [0u64; 7];
        for s in &self.shards {
            dur_us += s.total_query_duration_us.load(Ordering::Relaxed);
            for (idx, b) in s.latency_buckets.iter().enumerate() {
                exact_buckets[idx] += b.load(Ordering::Relaxed);
            }
        }
        let mut cum_buckets = [0u64; 7];
        let mut running = 0u64;
        for idx in 0..7 {
            running += exact_buckets[idx];
            cum_buckets[idx] = self.latency_buckets_ms[idx].load(Ordering::Relaxed) + running;
        }
        let retries = self.busy_retries.load(Ordering::Relaxed);
        let bulk = self.bulk_rows_inserted.load(Ordering::Relaxed);
        let checkpoints = self.wal_checkpoints.load(Ordering::Relaxed);
        let (wc_batches, wc_ops) = self
            .write_coordinator
            .get()
            .map(|wc| {
                (
                    wc.batches_committed.load(Ordering::Acquire),
                    wc.ops_committed.load(Ordering::Acquire),
                )
            })
            .unwrap_or((0, 0));
        let gc_batches = self.group_commit_batches.load(Ordering::Relaxed).max(wc_batches);
        let gc_ops = self.group_commit_ops.load(Ordering::Relaxed).max(wc_ops);
        let dur_secs = (dur_us as f64) / 1_000_000.0;

        let mut out = format!(
            "# HELP pockettsql_active_connections Current open TDS connections\n\
# TYPE pockettsql_active_connections gauge\n\
pockettsql_active_connections {active}\n\
# HELP pockettsql_total_connections Total accepted TDS connections\n\
# TYPE pockettsql_total_connections counter\n\
pockettsql_total_connections {conns}\n\
# HELP pockettsql_rejected_connections_total Connections rejected at max_connections limit\n\
# TYPE pockettsql_rejected_connections_total counter\n\
pockettsql_rejected_connections_total {rejected}\n\
# HELP pockettsql_auth_failures_total Failed LOGIN7 authentication attempts\n\
# TYPE pockettsql_auth_failures_total counter\n\
pockettsql_auth_failures_total {auth_fail}\n\
# HELP pockettsql_rate_limited_logins_total Rejected logins due to per-IP brute-force rate limit\n\
# TYPE pockettsql_rate_limited_logins_total counter\n\
pockettsql_rate_limited_logins_total {rate_limited}\n\
# HELP pockettsql_total_queries Total executed SQL batches and RPCs\n\
# TYPE pockettsql_total_queries counter\n\
pockettsql_total_queries {queries}\n\
# HELP pockettsql_total_errors Total failed SQL batches and RPCs\n\
# TYPE pockettsql_total_errors counter\n\
pockettsql_total_errors {errors}\n\
# HELP pockettsql_query_timeouts_total Queries terminated by execution timeout\n\
# TYPE pockettsql_query_timeouts_total counter\n\
pockettsql_query_timeouts_total {timeouts}\n\
# HELP pockettsql_slow_queries_total Queries exceeding slow_query_threshold_ms\n\
# TYPE pockettsql_slow_queries_total counter\n\
pockettsql_slow_queries_total {slow}\n\
# HELP pockettsql_query_duration_microseconds_total Cumulative query duration in microseconds\n\
# TYPE pockettsql_query_duration_microseconds_total counter\n\
pockettsql_query_duration_microseconds_total {dur_us}\n\
# HELP pockettsql_sqlite_busy_retries_total Total SQLITE_BUSY retries\n\
# TYPE pockettsql_sqlite_busy_retries_total counter\n\
pockettsql_sqlite_busy_retries_total {retries}\n\
# HELP pockettsql_bulk_rows_inserted_total Total rows inserted via SqlBulkCopy\n\
# TYPE pockettsql_bulk_rows_inserted_total counter\n\
pockettsql_bulk_rows_inserted_total {bulk}\n\
# HELP pockettsql_wal_checkpoints_total Total WAL TRUNCATE checkpoint operations completed\n\
# TYPE pockettsql_wal_checkpoints_total counter\n\
pockettsql_wal_checkpoints_total {checkpoints}\n\
# HELP pockettsql_group_commit_batches_total Total group-commit transactions executed by WriteCoordinator\n\
# TYPE pockettsql_group_commit_batches_total counter\n\
pockettsql_group_commit_batches_total {gc_batches}\n\
# HELP pockettsql_group_commit_ops_total Total write operations batched through WriteCoordinator\n\
# TYPE pockettsql_group_commit_ops_total counter\n\
pockettsql_group_commit_ops_total {gc_ops}\n\
# HELP pockettsql_databases Number of registered databases\n\
# TYPE pockettsql_databases gauge\n\
pockettsql_databases {db_count}\n\
# HELP pockettsql_disk_bytes Total size of database files in bytes\n\
# TYPE pockettsql_disk_bytes gauge\n\
pockettsql_disk_bytes {total_disk_bytes}\n\
# HELP pockettsql_query_duration_seconds Query duration histogram\n\
# TYPE pockettsql_query_duration_seconds histogram\n"
        );
        for (idx, le) in Self::LATENCY_LABELS.iter().enumerate() {
            let cnt = cum_buckets[idx];
            out.push_str(&format!(
                "pockettsql_query_duration_seconds_bucket{{le=\"{le}\"}} {cnt}\n"
            ));
        }
        let total_hist = cum_buckets[6];
        out.push_str(&format!(
            "pockettsql_query_duration_seconds_sum {dur_secs:.6}\n\
pockettsql_query_duration_seconds_count {total_hist}\n"
        ));
        let err_map = self.error_counts.lock();
        if !err_map.is_empty() {
            out.push_str("# HELP pockettsql_errors_by_code_total Failed queries grouped by SQL Server error number\n# TYPE pockettsql_errors_by_code_total counter\n");
            let mut pairs: Vec<(i32, u64)> = err_map.iter().map(|(&k, &v)| (k, v)).collect();
            pairs.sort_by_key(|(k, _)| *k);
            for (code, cnt) in pairs {
                out.push_str(&format!(
                    "pockettsql_errors_by_code_total{{code=\"{code}\"}} {cnt}\n"
                ));
            }
        }
        out
    }
}

#[derive(Clone)]
pub struct ParsedBatchEntry {
    pub batches: Arc<Vec<Batch>>,
    pub has_write: bool,
    pub has_ddl: bool,
    pub is_fast_inline: bool,
}

const CACHE_SHARDS: usize = 16;

#[inline]
fn fnv1a_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h = (h ^ (*b as u64)).wrapping_mul(0x1000_0000_01b3);
    }
    h
}

pub struct SharedParseCache {
    shards: [RwLock<HashMap<Arc<str>, ParsedBatchEntry>>; CACHE_SHARDS],
    pub epoch: AtomicU64,
}

impl Default for SharedParseCache {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| RwLock::new(HashMap::new())),
            epoch: AtomicU64::new(0),
        }
    }
}

impl SharedParseCache {
    #[inline]
    fn shard_for(&self, sql: &str) -> &RwLock<HashMap<Arc<str>, ParsedBatchEntry>> {
        &self.shards[(fnv1a_str(sql) as usize) & (CACHE_SHARDS - 1)]
    }

    pub fn get(&self, sql: &str) -> Option<ParsedBatchEntry> {
        self.shard_for(sql).read().get(sql).cloned()
    }

    pub fn get_keyed(&self, sql: &str) -> Option<(Arc<str>, ParsedBatchEntry)> {
        let g = self.shard_for(sql).read();
        g.get_key_value(sql)
            .map(|(k, v)| (Arc::clone(k), v.clone()))
    }

    pub fn insert(&self, sql: &str, entry: ParsedBatchEntry) -> Arc<str> {
        let key: Arc<str> = Arc::from(sql);
        let mut guard = self.shard_for(sql).write();
        if let Some((existing_k, _)) = guard.get_key_value(sql) {
            return Arc::clone(existing_k);
        }
        if guard.len() >= 256 {
            guard.clear();
        }
        guard.insert(Arc::clone(&key), entry);
        key
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            shard.write().clear();
        }
        self.epoch.fetch_add(1, Ordering::Release);
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
}

pub type ParseCache = Arc<SharedParseCache>;

#[derive(Debug, Clone)]
pub struct CachedVarDecl {
    pub is_output: bool,
    /// READONLY, which only a table type accepts.
    pub is_table: bool,
    pub is_cursor: bool,
    pub orig_name: Box<str>,
    pub name_lower: Box<str>,
    pub sql_type: SqlType,
    pub default_init: Option<pockettsql_parser::Expr>,
}

type PdefCacheShard = RwLock<HashMap<Box<str>, Arc<[CachedVarDecl]>>>;

#[derive(Hash, PartialEq, Eq)]
pub(crate) struct SignatureKey {
    pub db: Box<str>,
    pub epoch: u64,
    pub options: i32,
    pub date_first: i32,
    pub date_format: Box<str>,
    pub language: Box<str>,
    pub module: Option<i64>,
    pub sql: Box<str>,
    pub definition: Box<str>,
}

#[derive(Clone)]
pub(crate) enum BoundSignature {
    Procedure(Arc<pockettsql_parser::Batch>),
    Dynamic(Arc<[CachedVarDecl]>),
}

pub struct SharedPdefCache {
    signatures: RwLock<HashMap<SignatureKey, BoundSignature>>,
    shards: [PdefCacheShard; CACHE_SHARDS],
}

impl Default for SharedPdefCache {
    fn default() -> Self {
        Self {
            signatures: RwLock::default(),
            shards: std::array::from_fn(|_| RwLock::new(HashMap::new())),
        }
    }
}

impl SharedPdefCache {
    #[inline]
    fn shard_for(&self, pdef: &str) -> &RwLock<HashMap<Box<str>, Arc<[CachedVarDecl]>>> {
        &self.shards[(fnv1a_str(pdef) as usize) & (CACHE_SHARDS - 1)]
    }

    pub fn get(&self, pdef: &str) -> Option<Arc<[CachedVarDecl]>> {
        self.shard_for(pdef).read().get(pdef).cloned()
    }

    pub fn insert(&self, pdef: &str, decls: Arc<[CachedVarDecl]>) {
        let mut guard = self.shard_for(pdef).write();
        if guard.len() >= 64 {
            guard.clear();
        }
        guard.insert(Box::from(pdef), decls);
    }

    pub(crate) fn signature(&self, key: &SignatureKey) -> Option<BoundSignature> {
        self.signatures.read().get(key).cloned()
    }

    pub(crate) fn publish_signature(&self, key: SignatureKey, signature: BoundSignature) {
        if key.sql.len() + key.definition.len() > 16384 { return; }
        let mut cache = self.signatures.write();
        if cache.len() >= 256 { cache.clear(); }
        cache.insert(key, signature);
    }

    pub fn clear(&self) {
        self.signatures.write().clear();
        for shard in &self.shards {
            shard.write().clear();
        }
    }
}

#[derive(Debug)]
pub enum CompiledParamSlot {
    Literal(rusqlite::types::Value),
    RpcVar {
        param_pos: usize,
        sql_type: SqlType,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastColKind {
    Int32,
    Int64,
    Int,
    Bit,
    Float,
    Text,
    Blob,
    Other,
}

impl FastColKind {
    #[inline]
    pub fn from_sql_type(ty: &SqlType) -> Self {
        match ty {
            SqlType::Int => Self::Int32,
            SqlType::BigInt => Self::Int64,
            SqlType::TinyInt | SqlType::SmallInt | SqlType::Null => Self::Int,
            SqlType::Bit => Self::Bit,
            SqlType::Real | SqlType::Float => Self::Float,
            SqlType::Char(_)
            | SqlType::VarChar(_)
            | SqlType::NChar(_)
            | SqlType::NVarChar(_) => Self::Text,
            SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::RowVersion => Self::Blob,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParallelAggOp {
    GroupKey,
    Count,
    Sum,
    Min,
    Max,
}

#[derive(Debug)]
pub struct ParallelRawIntScan {
    pub scan_sql: Box<str>,
    /// Ordered deduplicated column names projected by `scan_sql` (for direct B-tree leaf scan).
    pub scan_cols: Box<[Box<str>]>,
    /// Index of the single integer GROUP BY key column in `scan_sql` (or `None` for ungrouped agg).
    pub key_scan_col: Option<usize>,
    /// For each output column: `(op, Option<scan_col_idx>)`. `COUNT(*)` has `None`.
    pub out_specs: Box<[(ParallelAggOp, Option<usize>)]>,
}

#[derive(Debug)]
pub struct ParallelGroupByPlan {
    pub table_ident: Box<str>,
    pub partial_sql: Box<str>,
    pub ops: Box<[ParallelAggOp]>,
    pub has_group_by: bool,
    pub raw_int_scan: Option<ParallelRawIntScan>,
}

/// Shared compile-check known texts cache across all sessions of an `Engine`.
#[derive(Default)]
pub(crate) struct SharedKnownTexts {
    pub epoch: u64,
    pub keys: std::collections::HashSet<u64>,
}

struct PooledRoConn {
    db_path: std::path::PathBuf,
    conn: rusqlite::Connection,
    has_extensions: bool,
    last_used: Instant,
}

/// Bounded instance-level pool of read-only SQLite connections for parallel GROUP BY scans.
/// Replaces per-plan `ParallelGroupByPlan::ro_conns` (which previously allocated 8 × 2 MiB
/// connections *per distinct cached GROUP BY plan* and held them forever).
pub(crate) struct ParallelRoConnPool {
    entries: Mutex<Vec<PooledRoConn>>,
}

impl Default for ParallelRoConnPool {
    fn default() -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
        }
    }
}

impl ParallelRoConnPool {
    const MAX_CONNS: usize = 8;
    const IDLE_TTL: Duration = Duration::from_secs(30);

    pub(crate) fn acquire(
        &self,
        db_path: &std::path::Path,
        count: usize,
        needs_extensions: bool,
        runtime: &Arc<RwLock<SessionRuntimeInfo>>,
    ) -> Option<Vec<(rusqlite::Connection, bool)>> {
        let now = Instant::now();
        let mut taken: Vec<(rusqlite::Connection, bool)> = Vec::with_capacity(count);
        {
            let mut pool = self.entries.lock();
            // Evict expired idle connections first so unused RO handles release memory.
            let mut idx = 0;
            while idx < pool.len() {
                if now.duration_since(pool[idx].last_used) >= Self::IDLE_TTL {
                    let old = pool.swap_remove(idx);
                    Self::release_conn_memory(&old.conn);
                } else {
                    idx += 1;
                }
            }
            // Prefer exact `has_extensions` match for `db_path`, then any matching `db_path`.
            let mut i = 0;
            while i < pool.len() && taken.len() < count {
                if pool[i].db_path == db_path && pool[i].has_extensions == needs_extensions {
                    let e = pool.swap_remove(i);
                    taken.push((e.conn, e.has_extensions));
                } else {
                    i += 1;
                }
            }
            let mut i = 0;
            while i < pool.len() && taken.len() < count {
                if pool[i].db_path == db_path {
                    let e = pool.swap_remove(i);
                    taken.push((e.conn, e.has_extensions));
                } else {
                    i += 1;
                }
            }
        }

        // Upgrade borrowed connections that lack extensions if this query needs them.
        if needs_extensions {
            for (conn, has_ext) in &mut taken {
                if !*has_ext {
                    if pockettsql_catalog::register_sqlite_extensions(conn, Arc::clone(runtime))
                        .is_err()
                    {
                        self.release(db_path, taken);
                        return None;
                    }
                    *has_ext = true;
                }
            }
        }

        while taken.len() < count {
            let Ok(c) = rusqlite::Connection::open_with_flags(
                db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) else {
                self.release(db_path, taken);
                return None;
            };
            let _ = c.execute_batch(
                "PRAGMA query_only = ON; PRAGMA mmap_size = 0; PRAGMA cache_size = -128; PRAGMA temp_store = MEMORY;",
            );
            if needs_extensions
                && pockettsql_catalog::register_sqlite_extensions(&c, Arc::clone(runtime)).is_err()
            {
                self.release(db_path, taken);
                return None;
            }
            taken.push((c, needs_extensions));
        }

        Some(taken)
    }

    pub(crate) fn release(
        &self,
        db_path: &std::path::Path,
        conns: Vec<(rusqlite::Connection, bool)>,
    ) {
        let now = Instant::now();
        let mut pool = self.entries.lock();
        // Prune expired entries first.
        let mut idx = 0;
        while idx < pool.len() {
            if now.duration_since(pool[idx].last_used) >= Self::IDLE_TTL {
                let old = pool.swap_remove(idx);
                Self::release_conn_memory(&old.conn);
            } else {
                idx += 1;
            }
        }
        for (conn, has_extensions) in conns {
            if pool.len() >= Self::MAX_CONNS {
                // Evict oldest entry.
                if let Some((oldest_idx, _)) = pool
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| e.last_used)
                {
                    let old = pool.swap_remove(oldest_idx);
                    Self::release_conn_memory(&old.conn);
                }
            }
            pool.push(PooledRoConn {
                db_path: db_path.to_path_buf(),
                conn,
                has_extensions,
                last_used: now,
            });
        }
    }

    pub(crate) fn prune_idle(&self) {
        let now = Instant::now();
        let mut pool = self.entries.lock();
        let mut idx = 0;
        while idx < pool.len() {
            if now.duration_since(pool[idx].last_used) >= Self::IDLE_TTL {
                let old = pool.swap_remove(idx);
                Self::release_conn_memory(&old.conn);
            } else {
                idx += 1;
            }
        }
    }

    #[inline]
    fn release_conn_memory(conn: &rusqlite::Connection) {
        conn.flush_prepared_statement_cache();
        unsafe {
            rusqlite::ffi::sqlite3_db_release_memory(conn.handle());
        }
    }
}

/// Immutable bundle of engine-wide shared caches and metrics so every `Session`
/// carries a single `Arc<EngineShared>` (8 B) instead of 7 separate `Arc`s / maps.
pub(crate) struct EngineShared {
    pub metrics: Arc<EngineMetrics>,
    pub parse_cache: ParseCache,
    pub pdef_cache: Arc<SharedPdefCache>,
    pub plan_cache: Arc<SharedPlanCache>,
    pub write_plan_cache: Arc<SharedWritePlanCache>,
    pub known_texts: RwLock<SharedKnownTexts>,
    /// Scalar UDFs whose nested child UDF failed Froid inlining in this catalog
    /// epoch `(parse_cache_epoch, (db_hash, object_id))`, shared across sessions.
    pub froid_non_inlineable: RwLock<(u64, std::collections::HashSet<(u64, i64)>)>,
    pub par_ro_pool: ParallelRoConnPool,
}

impl EngineShared {
    pub(crate) fn new(
        metrics: Arc<EngineMetrics>,
        parse_cache: ParseCache,
        pdef_cache: Arc<SharedPdefCache>,
        plan_cache: Arc<SharedPlanCache>,
        write_plan_cache: Arc<SharedWritePlanCache>,
    ) -> Self {
        Self {
            metrics,
            parse_cache,
            pdef_cache,
            plan_cache,
            write_plan_cache,
            known_texts: RwLock::new(SharedKnownTexts::default()),
            froid_non_inlineable: RwLock::new((0, std::collections::HashSet::new())),
            par_ro_pool: ParallelRoConnPool::default(),
        }
    }
}

#[derive(Debug)]
pub struct CompiledSelectPlan {
    pub(crate) read_keys: Box<[pockettsql_catalog::LockKey]>,
    pub declarations: Option<Arc<[CachedVarDecl]>>,
    pub unused_params: Box<[usize]>,
    pub sqlite_sql: Box<str>,
    pub columns: Box<[ColumnMeta]>,
    pub col_kinds: Box<[FastColKind]>,
    pub slots: Box<[CompiledParamSlot]>,
    pub qs_entry: Option<Arc<QueryStoreEntry>>,
    pub colmeta_wire: std::sync::OnceLock<Box<[u8]>>,
    pub colmeta_ce_wire: std::sync::OnceLock<Box<[u8]>>,
    pub parallel_agg: Option<Box<ParallelGroupByPlan>>,
    /// True when the lowered SQL invokes any clock, sequence, culture-parse, or scalar UDF.
    pub uses_clock: bool,
    /// True when the lowered SQL or parallel plan can trigger `null_eliminated` (Msg 8153).
    pub uses_null_notice: bool,
    /// True when any result column is a CLR / sql_variant type whose metadata needs `hierarchy::enter_database`.
    pub has_clr_columns: bool,
    /// It took too long for the thread of a connection.
    pub(crate) slow: std::sync::atomic::AtomicBool,
}

struct PlanBucketEntry {
    db_lower: Arc<str>,
    schema_ver: u64,
    sql: Arc<str>,
    pdef: Arc<str>,
    plan: Arc<CompiledSelectPlan>,
}

struct PlanCacheShard {
    buckets: RwLock<HashMap<u64, Vec<PlanBucketEntry>>>,
    count: AtomicUsize,
}

impl Default for PlanCacheShard {
    fn default() -> Self {
        Self {
            buckets: RwLock::new(HashMap::new()),
            count: AtomicUsize::new(0),
        }
    }
}

pub struct SharedPlanCache {
    shards: [PlanCacheShard; CACHE_SHARDS],
}

impl Default for SharedPlanCache {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| PlanCacheShard::default()),
        }
    }
}

#[inline]
pub fn hash_plan_key(db_lower: &str, schema_ver: u64, sql: &str, pdef: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ schema_ver.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for b in db_lower.as_bytes() {
        h = (h ^ (*b as u64)).wrapping_mul(0x1000_0000_01b3);
    }
    h ^= 0xff;
    for b in sql.as_bytes() {
        h = (h ^ (*b as u64)).wrapping_mul(0x1000_0000_01b3);
    }
    h ^= 0xfe;
    for b in pdef.as_bytes() {
        h = (h ^ (*b as u64)).wrapping_mul(0x1000_0000_01b3);
    }
    h
}

pub type PlanCacheHit = (Arc<str>, Arc<str>, Arc<str>, Arc<CompiledSelectPlan>);

impl SharedPlanCache {
    #[inline]
    pub fn get(
        &self,
        hash: u64,
        db_lower: &str,
        schema_ver: u64,
        sql: &str,
        pdef: &str,
    ) -> Option<PlanCacheHit> {
        let shard = &self.shards[(hash as usize) & (CACHE_SHARDS - 1)];
        let g = shard.buckets.read();
        let list = g.get(&hash)?;
        list.iter()
            .find(|e| {
                e.schema_ver == schema_ver
                    && &*e.db_lower == db_lower
                    && &*e.sql == sql
                    && &*e.pdef == pdef
            })
            .map(|e| {
                (
                    Arc::clone(&e.db_lower),
                    Arc::clone(&e.sql),
                    Arc::clone(&e.pdef),
                    Arc::clone(&e.plan),
                )
            })
    }

    pub fn insert(
        &self,
        hash: u64,
        db_lower: &str,
        schema_ver: u64,
        sql: &str,
        pdef: &str,
        plan: Arc<CompiledSelectPlan>,
    ) -> PlanCacheHit {
        let shard = &self.shards[(hash as usize) & (CACHE_SHARDS - 1)];
        let db_k: Arc<str> = Arc::from(db_lower);
        let sql_k: Arc<str> = Arc::from(sql);
        let pdef_k: Arc<str> = Arc::from(pdef);
        let mut g = shard.buckets.write();
        if shard.count.load(Ordering::Relaxed) >= 256 {
            g.clear();
            shard.count.store(0, Ordering::Relaxed);
        }
        let list = g.entry(hash).or_default();
        if let Some(existing) = list.iter().find(|e| {
            e.schema_ver == schema_ver
                && &*e.db_lower == db_lower
                && &*e.sql == sql
                && &*e.pdef == pdef
        }) {
            return (
                Arc::clone(&existing.db_lower),
                Arc::clone(&existing.sql),
                Arc::clone(&existing.pdef),
                Arc::clone(&existing.plan),
            );
        }
        list.push(PlanBucketEntry {
            db_lower: Arc::clone(&db_k),
            schema_ver,
            sql: Arc::clone(&sql_k),
            pdef: Arc::clone(&pdef_k),
            plan: Arc::clone(&plan),
        });
        shard.count.fetch_add(1, Ordering::Relaxed);
        (db_k, sql_k, pdef_k, plan)
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            shard.buckets.write().clear();
            shard.count.store(0, Ordering::Relaxed);
        }
    }
}

#[derive(Debug)]
pub struct CompiledWritePlan {
    pub single_input: Option<Arc<pockettsql_binder::binder::SingleInsertInput>>,
    pub declarations: Option<Arc<[CachedVarDecl]>>,
    pub unused_params: Box<[usize]>,
    pub sqlite_sql: Box<str>,
    pub shard_sql: Arc<str>,
    pub slots: Box<[CompiledParamSlot]>,
    /// The target when its rows get identity values.
    pub identity_table: Option<Arc<pockettsql_catalog::TableMeta>>,
    pub filegroup: Arc<str>,
    pub shard_path: Option<std::path::PathBuf>,
    pub shard_handle: std::sync::OnceLock<pockettsql_catalog::ShardWriterHandle>,
    pub allow_write_coordinator: bool,
    pub tds_cur_cmd: u16,
    pub qs_entry: Option<Arc<QueryStoreEntry>>,
    /// True when the lowered SQL invokes any clock, sequence, culture-parse, or scalar UDF.
    pub uses_clock: bool,
    /// It took too long for the thread of a connection.
    pub(crate) slow: std::sync::atomic::AtomicBool,
}

struct WritePlanBucketEntry {
    db_lower: Arc<str>,
    schema_ver: u64,
    sql: Arc<str>,
    pdef: Arc<str>,
    plan: Arc<CompiledWritePlan>,
}

struct WritePlanCacheShard {
    buckets: RwLock<HashMap<u64, Vec<WritePlanBucketEntry>>>,
    count: AtomicUsize,
}

impl Default for WritePlanCacheShard {
    fn default() -> Self {
        Self {
            buckets: RwLock::new(HashMap::new()),
            count: AtomicUsize::new(0),
        }
    }
}

pub struct SharedWritePlanCache {
    shards: [WritePlanCacheShard; CACHE_SHARDS],
}

impl Default for SharedWritePlanCache {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| WritePlanCacheShard::default()),
        }
    }
}

pub type WritePlanCacheHit = (Arc<str>, Arc<str>, Arc<str>, Arc<CompiledWritePlan>);

impl SharedWritePlanCache {
    #[inline]
    pub fn get(
        &self,
        hash: u64,
        db_lower: &str,
        schema_ver: u64,
        sql: &str,
        pdef: &str,
    ) -> Option<WritePlanCacheHit> {
        let shard = &self.shards[(hash as usize) & (CACHE_SHARDS - 1)];
        let g = shard.buckets.read();
        let list = g.get(&hash)?;
        list.iter()
            .find(|e| {
                e.schema_ver == schema_ver
                    && &*e.db_lower == db_lower
                    && &*e.sql == sql
                    && &*e.pdef == pdef
            })
            .map(|e| {
                (
                    Arc::clone(&e.db_lower),
                    Arc::clone(&e.sql),
                    Arc::clone(&e.pdef),
                    Arc::clone(&e.plan),
                )
            })
    }

    pub fn insert(
        &self,
        hash: u64,
        db_lower: &str,
        schema_ver: u64,
        sql: &str,
        pdef: &str,
        plan: Arc<CompiledWritePlan>,
    ) -> WritePlanCacheHit {
        let shard = &self.shards[(hash as usize) & (CACHE_SHARDS - 1)];
        let db_k: Arc<str> = Arc::from(db_lower);
        let sql_k: Arc<str> = Arc::from(sql);
        let pdef_k: Arc<str> = Arc::from(pdef);
        let mut g = shard.buckets.write();
        if shard.count.load(Ordering::Relaxed) >= 256 {
            g.clear();
            shard.count.store(0, Ordering::Relaxed);
        }
        let list = g.entry(hash).or_default();
        if let Some(existing) = list.iter().find(|e| {
            e.schema_ver == schema_ver
                && &*e.db_lower == db_lower
                && &*e.sql == sql
                && &*e.pdef == pdef
        }) {
            return (
                Arc::clone(&existing.db_lower),
                Arc::clone(&existing.sql),
                Arc::clone(&existing.pdef),
                Arc::clone(&existing.plan),
            );
        }
        list.push(WritePlanBucketEntry {
            db_lower: Arc::clone(&db_k),
            schema_ver,
            sql: Arc::clone(&sql_k),
            pdef: Arc::clone(&pdef_k),
            plan: Arc::clone(&plan),
        });
        shard.count.fetch_add(1, Ordering::Relaxed);
        (db_k, sql_k, pdef_k, plan)
    }

    pub fn clear(&self) {
        for shard in &self.shards {
            shard.buckets.write().clear();
            shard.count.store(0, Ordering::Relaxed);
        }
    }
}

pub(crate) fn stmt_contains_write(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Select(sel) => sel.body.into_target().is_some_and(|target| {
            let name = target.table_name();
            target.parts.len() != 1 || !name.starts_with('#') || name.starts_with("##")
        }),
        Stmt::NoOp | Stmt::UseDatabase { .. }
        | Stmt::Declare(_)
        | Stmt::DeclareTable { .. }
        | Stmt::SetVar { .. }
        | Stmt::SelectAssign(_)
        | Stmt::SetOption(_)
        | Stmt::DeclareCursor { .. }
        | Stmt::DeclareCursorVar(_)
        | Stmt::SetCursorVar { .. }
        | Stmt::OpenCursor { .. }
        | Stmt::FetchCursor { .. }
        | Stmt::CloseCursor { .. }
        | Stmt::DeallocateCursor { .. }
        | Stmt::BeginTran { .. }
        | Stmt::CommitTran { .. }
        | Stmt::RollbackTran { .. }
        | Stmt::SaveTran { .. }
        | Stmt::Return(_)
        | Stmt::Print(_)
        | Stmt::Kill(_)
        | Stmt::Throw(_)
        | Stmt::RaisError { .. }
        | Stmt::WaitForDelay(_)
        | Stmt::WaitForTime(_)
        | Stmt::Label(_)
        | Stmt::Goto(_)
        | Stmt::Break
        | Stmt::Continue
        | Stmt::ExecuteAsUser(_)
        | Stmt::Revert
        | Stmt::Checkpoint
        | Stmt::XmlModifyVar { .. }
        | Stmt::BackupDatabase { .. }
        | Stmt::BackupLog { .. } => false,
        Stmt::Exec(ex) => {
            let p = ex.proc_name.table_name().to_ascii_uppercase();
            !matches!(
                p.as_str(),
                "SP_HELP"
                    | "SP_HELPTEXT"
                    | "SP_TABLES"
                    | "SP_COLUMNS"
                    | "SP_PKEYS"
                    | "SP_FKEYS"
                    | "SP_STATISTICS"
                    | "SP_SPECIAL_COLUMNS"
                    | "SP_STORED_PROCEDURES"
                    | "SP_SPROC_COLUMNS"
                    | "SP_DATATYPE_INFO"
                    | "SP_SERVER_INFO"
                    | "SP_LOCK"
                    | "SP_CURSOR_LIST"
                    | "SP_DESCRIBE_CURSOR"
                    | "SP_SPACEUSED"
                    | "SP_WHO"
                    | "SP_WHO2"
                    | "SP_HELP_JOB"
                    | "SP_DESCRIBE_FIRST_RESULT_SET"
                    | "SP_DESCRIBE_UNDECLARED_PARAMETERS"
            )
        }
        Stmt::If {
            then_branch,
            else_branch,
            ..
        } => {
            then_branch.iter().chain(else_branch.iter().flatten()).any(stmt_contains_write)
        }
        Stmt::While { body, .. } => body.iter().any(stmt_contains_write),
        Stmt::BeginEnd(list) => list.iter().any(stmt_contains_write),
        Stmt::TryCatch {
            try_body,
            catch_body,
        } => try_body.iter().any(stmt_contains_write) || catch_body.iter().any(stmt_contains_write),
        _ => true,
    }
}

pub(crate) fn batches_contain_write(batches: &[Batch]) -> bool {
    batches
        .iter()
        .any(|b| b.statements.iter().any(stmt_contains_write))
}

pub(crate) fn stmt_is_ddl_like(stmt: &Stmt) -> bool {
    if let Stmt::Select(s) = stmt {
        return s.body.into_target().is_some();
    }
    matches!(
        stmt,
        Stmt::CreateDatabase { .. }
            | Stmt::DropDatabase { .. }
            | Stmt::AlterDatabase { .. }
            | Stmt::CreateSchema { .. }
            | Stmt::DropSchema { .. }
            | Stmt::CreateLogin { .. }
            | Stmt::AlterLogin { .. }
            | Stmt::AlterAuthorization { .. }
            | Stmt::DropLogin { .. }
            | Stmt::CreateMasterKey { .. }
            | Stmt::CreateCertificate { .. }
            | Stmt::CreateSymmetricKey { .. }
            | Stmt::DropSymmetricKey { .. }
            | Stmt::CreateAsymmetricKey { .. }
            | Stmt::DropAsymmetricKey { .. }
            | Stmt::CreateDatabaseEncryptionKey { .. }
            | Stmt::DropDatabaseEncryptionKey
            | Stmt::CreateColumnMasterKey { .. }
            | Stmt::DropColumnMasterKey { .. }
            | Stmt::CreateColumnEncryptionKey { .. }
            | Stmt::DropColumnEncryptionKey { .. }
            | Stmt::CreateSequence { .. }
            | Stmt::DropSequence { .. }
            | Stmt::RestoreDatabase { .. }
            | Stmt::RestoreLog { .. }
            | Stmt::CreateTable(_)
            | Stmt::AlterTable(_)
            | Stmt::DropTable { .. }
            | Stmt::DropTables { .. }
            | Stmt::CreateIndex(_)
            | Stmt::DropIndex { .. }
            | Stmt::CreateFullTextCatalog { .. }
            | Stmt::DropFullTextCatalog { .. }
            | Stmt::CreateFullTextIndex { .. }
            | Stmt::DropFullTextIndex { .. }
            | Stmt::CreateSpatialIndex { .. }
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
            | Stmt::CreateTypeTable { .. }
            | Stmt::CreateTypeAlias { .. }
            | Stmt::DropType { .. }
            | Stmt::CreateSynonym { .. }
            | Stmt::DropSynonym { .. }
            | Stmt::CreateDefault { .. }
            | Stmt::DropDefault { .. }
            | Stmt::CreateRule { .. }
            | Stmt::DropRule { .. }
            | Stmt::CreateUser { .. }
            | Stmt::DropUser { .. }
            | Stmt::CreateApplicationRole { .. }
            | Stmt::AlterApplicationRole { .. }
            | Stmt::DropApplicationRole { .. }
            | Stmt::CreateRole { .. }
            | Stmt::DropRole { .. }
            | Stmt::AlterRole { .. }
            | Stmt::CreateServerRole { .. }
            | Stmt::DropServerRole { .. }
            | Stmt::AlterServerRole { .. }
            | Stmt::PermissionStmt { .. }
            | Stmt::CreateSecurityPolicy { .. }
            | Stmt::DropSecurityPolicy { .. }
            | Stmt::CreateQueue { .. }
            | Stmt::AlterQueue { .. }
            | Stmt::DropQueue { .. }
            | Stmt::CreateService { .. }
            | Stmt::DropService { .. }
            | Stmt::CreateMessageType { .. }
            | Stmt::DropMessageType { .. }
            | Stmt::CreateContract { .. }
            | Stmt::DropContract { .. }
            | Stmt::UpdateStatistics { .. }
            | Stmt::CreateStatistics { .. }
            | Stmt::DropStatistics { .. }
            | Stmt::CreatePartitionFunction { .. }
            | Stmt::DropPartitionFunction { .. }
            | Stmt::AlterPartitionFunction { .. }
            | Stmt::CreatePartitionScheme { .. }
            | Stmt::DropPartitionScheme { .. }
            | Stmt::AlterPartitionScheme { .. }
    )
}

/// Whether a statement can run on the thread that reads from the client. That
/// thread cannot see an attention meanwhile, and other connections wait for it.
/// So the statement must not read a table or call a function of the user.
fn is_fast_inline_select(stmt: &Stmt) -> bool {
    let Stmt::Select(sel) = stmt else { return false };
    sel.ctes.is_empty()
        && sel.for_json.is_none()
        && sel.for_xml.is_none()
        && matches!(&sel.body, SetExpr::Query(q) if q.into.is_none() && q.from.is_empty() && q.group_by.is_empty()
            && q.where_clause.is_none() && q.having.is_none()
            && q.projection.iter().all(|item| matches!(item, SelectItem::Expr { expr, .. } if !expr.has_query())))
        && stmt.reads().calls.is_empty()
}

pub(crate) fn build_parsed_batch_entry(batches: Vec<Batch>) -> ParsedBatchEntry {
    let has_write = batches_contain_write(&batches);
    let has_ddl = batches
        .iter()
        .any(|b| b.statements.iter().any(stmt_is_ddl_like));
    let is_fast_inline = if batches.len() == 1 && batches[0].statements.len() == 1
        && batches[0].variables.check([]).is_ok()
    {
        match &batches[0].statements[0] {
            stmt @ Stmt::Select(_) => is_fast_inline_select(stmt),
            Stmt::Exec(exec)
                if exec.at_server.is_none()
                    && exec.return_var.is_none()
                    && exec.proc_name.table_name().eq_ignore_ascii_case("sp_executesql")
                    && exec
                        .proc_name
                        .schema_name()
                        .is_none_or(|s| s.eq_ignore_ascii_case("dbo") || s.eq_ignore_ascii_case("sys")) =>
            {
                if let Some(arg0) = exec.args.first()
                    && let Expr::String { value: inner_sql, .. } = &arg0.value
                    && let Ok(inner_batches) = parse_batches(inner_sql)
                {
                    inner_batches.len() == 1
                        && inner_batches[0].statements.len() == 1
                        && is_fast_inline_select(&inner_batches[0].statements[0])
                } else {
                    false
                }
            }
            _ => false,
        }
    } else {
        false
    };
    ParsedBatchEntry {
        batches: Arc::new(batches),
        has_write,
        has_ddl,
        is_fast_inline,
    }
}

pub struct Engine {
    instance: Arc<Instance>,
    shared: Arc<EngineShared>,
    agent_last_runs: Mutex<HashMap<Vec<u8>, Instant>>,
}

pub struct AgentSchedulerGuard {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for AgentSchedulerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Engine {
    pub fn new(instance: Arc<Instance>) -> Arc<Self> {
        let metrics = Arc::new(EngineMetrics::default());
        let _ = metrics
            .write_coordinator
            .set(Arc::clone(&instance.write_coordinator));
        let shared = Arc::new(EngineShared::new(
            metrics,
            Arc::new(SharedParseCache::default()),
            Arc::new(SharedPdefCache::default()),
            Arc::new(SharedPlanCache::default()),
            Arc::new(SharedWritePlanCache::default()),
        ));
        Arc::new(Self {
            instance,
            shared,
            agent_last_runs: Mutex::new(HashMap::new()),
        })
    }

    pub fn instance(&self) -> &Arc<Instance> {
        &self.instance
    }

    pub fn metrics(&self) -> &Arc<EngineMetrics> {
        &self.shared.metrics
    }

    pub fn set_work_mem_bytes(&self, bytes: usize) {
        self.shared
            .metrics
            .work_mem_bytes
            .store(bytes.max(4096), Ordering::Relaxed);
    }

    pub fn work_mem_bytes(&self) -> usize {
        self.shared.metrics.work_mem_bytes.load(Ordering::Relaxed)
    }

    pub fn parse_batches_cached(&self, sql: &str) -> Result<Arc<Vec<Batch>>, SqlError> {
        if sql.len() <= 8192
            && let Some(cached) = self.shared.parse_cache.get(sql)
        {
            return Ok(cached.batches);
        }
        let parsed = parse_batches(sql)?;
        let entry = build_parsed_batch_entry(parsed);
        let batches = Arc::clone(&entry.batches);
        if sql.len() <= 8192 {
            self.shared.parse_cache.insert(sql, entry);
        }
        Ok(batches)
    }

    /// Another session may hold the catalog while this one reads it.
    pub fn open_session(&self, db_name: &str, login_name: &str) -> Result<Session, SqlError> {
        let sid = self.instance.allocate_session_id();
        pockettsql_catalog::schema::retry_locked(|| {
            Session::new_with_engine_shared(
                Arc::clone(&self.instance),
                sid,
                db_name,
                login_name,
                Arc::clone(&self.shared),
                false,
            )
        })
    }

    /// Heap-allocated variant of [`Engine::open_session`] used by TDS connection handlers so
    /// `Session` is never placed by value inside async state machines.
    pub fn open_session_boxed(
        &self,
        db_name: &str,
        login_name: &str,
    ) -> Result<Box<Session>, SqlError> {
        self.open_session(db_name, login_name).map(Box::new)
    }

    #[inline]
    pub fn login_needs_blocking(&self, username: &str) -> bool {
        self.instance.login_needs_blocking(username)
    }

    pub fn verify_login(&self, username: &str, password: &str) -> Result<(), SqlError> {
        self.instance.verify_login(username, password)
    }

    /// Lightweight read-only probe used at startup so an idle server does not open a full
    /// `msdb` connection (with 400 UDFs + system views) when no enabled SQL Agent jobs exist.
    fn msdb_has_enabled_jobs_on_disk(&self) -> bool {
        if !self.instance.is_directory_mode() {
            return false;
        }
        let Some(msdb_path) = self.instance.parallel_read_db_path("msdb") else {
            return false;
        };
        if !msdb_path.exists() {
            return false;
        }
        let Ok(conn) = rusqlite::Connection::open_with_flags(
            &msdb_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) else {
            return false;
        };
        let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA mmap_size = 0; PRAGMA cache_size = -16;");
        let has_table: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'dbo__sysjobs')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !has_table {
            return false;
        }
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM dbo__sysjobs WHERE enabled = 1)",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false)
    }

    pub fn run_due_agent_jobs(&self) -> Result<usize, SqlError> {
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
            "msdb",
            "sa",
        )));
        let (_, msdb) = self.instance.open_database_connection("msdb", rt)?;
        let has_tables: Option<i64> = msdb
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'dbo__sysjobs' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if has_tables.is_none() {
            return Ok(0);
        }

        let mut stmt = msdb
            .prepare(
                r#"
                SELECT j.job_id, s.freq_type, s.freq_interval
                FROM dbo__sysjobs j
                JOIN dbo__sysjobschedules js ON js.job_id = j.job_id
                JOIN dbo__sysschedules s ON s.schedule_id = js.schedule_id
                WHERE j.enabled = 1 AND s.enabled = 1
                "#,
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut iter = stmt.query([]).map_err(|e| SqlError::internal(e.to_string()))?;
        let mut due_candidates: Vec<(Vec<u8>, i64, i64)> = Vec::new();
        while let Some(r) = iter.next().map_err(|e| SqlError::internal(e.to_string()))? {
            due_candidates.push((
                r.get(0).map_err(|e| SqlError::internal(e.to_string()))?,
                r.get(1).map_err(|e| SqlError::internal(e.to_string()))?,
                r.get(2).map_err(|e| SqlError::internal(e.to_string()))?,
            ));
        }
        drop(iter);
        drop(stmt);

        let now = Instant::now();
        let mut executed = 0usize;
        for (job_id, freq_type, freq_interval) in due_candidates {
            let interval_secs = (freq_interval.max(1)) as u64;
            let should_run = {
                let mut guard = self.agent_last_runs.lock();
                match guard.get(&job_id) {
                    None => {
                        guard.insert(job_id.clone(), now);
                        true
                    }
                    Some(prev) => {
                        if freq_type != 1 && now.duration_since(*prev) >= Duration::from_secs(interval_secs) {
                            guard.insert(job_id.clone(), now);
                            true
                        } else {
                            false
                        }
                    }
                }
            };
            if should_run {
                let sid = self.instance.allocate_session_id();
                let _ = run_msdb_job_by_id(&self.instance, &msdb, sid, &job_id);
                executed += 1;
            }
        }
        // Periodic Change Tracking & CDC retention cleanup across all online user databases.
        if let Ok(dbs) = self.instance.list_databases() {
            let now_ms = chrono::Utc::now().timestamp_millis();
            for (_, db_name, ..) in dbs {
                if matches!(
                    db_name.to_ascii_lowercase().as_str(),
                    "master" | "tempdb" | "model" | "msdb"
                ) || self.instance.is_database_restoring(&db_name)
                {
                    continue;
                }
                let db_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(&db_name, "sa")));
                if let Ok((_, db_conn)) = self.instance.open_database_connection(&db_name, db_rt) {
                    let _ = pockettsql_catalog::prune_expired_retention(&db_conn, now_ms);
                }
            }
        }
        Ok(executed)
    }

    pub fn spawn_agent_scheduler(self: &Arc<Self>) -> AgentSchedulerGuard {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let eng = Arc::clone(self);
        let handle = std::thread::Builder::new()
            .name("pockettsql-agent".to_string())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let msdb_epoch = eng.instance.db_write_epoch_handle("msdb");
                let initial_ep = msdb_epoch.load(Ordering::Acquire);
                // Skip waking/opening full `msdb` (with 400 UDFs + views) on boot when no
                // jobs exist. If `msdb` was already written before `spawn_agent_scheduler`
                // (`initial_ep > 0`) or persisted jobs exist on disk, run immediately.
                let has_boot_jobs = initial_ep > 0 || eng.msdb_has_enabled_jobs_on_disk();
                let mut last_msdb_ep = if has_boot_jobs { None } else { Some(initial_ep) };
                let mut has_active_jobs = false;
                let mut last_catalog_ver = eng.instance.db_catalog_version();
                let mut last_retention = Instant::now();
                let mut last_ro_prune = Instant::now();
                while !stop_flag.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(250));
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    if last_ro_prune.elapsed() >= Duration::from_secs(10) {
                        last_ro_prune = Instant::now();
                        eng.shared.par_ro_pool.prune_idle();
                    }
                    let cur_ep = msdb_epoch.load(Ordering::Acquire);
                    let cur_cat = eng.instance.db_catalog_version();
                    let retention_due = last_retention.elapsed() >= Duration::from_secs(30)
                        && (cur_cat != last_catalog_ver || has_active_jobs);
                    // Avoid opening `msdb` + registering SQLite UDFs when idle and no
                    // schedules exist; wake up immediately whenever `msdb` is written.
                    if !has_active_jobs && Some(cur_ep) == last_msdb_ep && !retention_due {
                        continue;
                    }
                    if retention_due {
                        last_retention = Instant::now();
                        last_catalog_ver = cur_cat;
                    }
                    if let Ok(ran) = eng.run_due_agent_jobs() {
                        last_msdb_ep = Some(cur_ep);
                        has_active_jobs |= ran > 0;
                    }
                }
            });
        AgentSchedulerGuard {
            stop,
            handle: handle.ok(),
        }
    }
}
