use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use pockettsql_catalog::{Instance, SessionRuntimeInfo};
use pockettsql_parser::{Batch, parse_batches};
use pockettsql_types::SqlError;
use parking_lot::{Mutex, RwLock};
use rusqlite::OptionalExtension;

use crate::broker_agent::run_msdb_job_by_id;
use crate::session::Session;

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
    pub total_query_duration_us: AtomicU64,
    pub busy_retries: AtomicU64,
    pub bulk_rows_inserted: AtomicU64,
    pub wal_checkpoints: AtomicU64,
    pub group_commit_batches: AtomicU64,
    pub group_commit_ops: AtomicU64,
    /// Cumulative Prometheus histogram buckets (le = 1ms, 5ms, 25ms, 100ms, 500ms, 2s, +Inf).
    pub latency_buckets_ms: [AtomicU64; 7],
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
            total_query_duration_us: AtomicU64::new(0),
            busy_retries: AtomicU64::new(0),
            bulk_rows_inserted: AtomicU64::new(0),
            wal_checkpoints: AtomicU64::new(0),
            group_commit_batches: AtomicU64::new(0),
            group_commit_ops: AtomicU64::new(0),
            latency_buckets_ms: std::array::from_fn(|_| AtomicU64::new(0)),
            error_counts: Mutex::new(HashMap::new()),
            started_at: Instant::now(),
        }
    }
}

impl EngineMetrics {
    const LATENCY_BOUNDS_US: [u64; 6] = [1_000, 5_000, 25_000, 100_000, 500_000, 2_000_000];
    const LATENCY_LABELS: [&'static str; 7] = ["0.001", "0.005", "0.025", "0.1", "0.5", "2.0", "+Inf"];

    pub fn record_query_duration_us(&self, us: u64) -> bool {
        self.total_query_duration_us.fetch_add(us, Ordering::Relaxed);
        for (idx, bound) in Self::LATENCY_BOUNDS_US.iter().enumerate() {
            if us <= *bound {
                self.latency_buckets_ms[idx].fetch_add(1, Ordering::Relaxed);
            }
        }
        self.latency_buckets_ms[6].fetch_add(1, Ordering::Relaxed);
        let threshold_ms = self.slow_query_threshold_ms.load(Ordering::Relaxed);
        if threshold_ms > 0 && us >= threshold_ms.saturating_mul(1_000) {
            self.slow_queries.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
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
        let queries = self.total_queries.load(Ordering::Relaxed);
        let errors = self.total_errors.load(Ordering::Relaxed);
        let timeouts = self.query_timeouts.load(Ordering::Relaxed);
        let slow = self.slow_queries.load(Ordering::Relaxed);
        let dur_us = self.total_query_duration_us.load(Ordering::Relaxed);
        let retries = self.busy_retries.load(Ordering::Relaxed);
        let bulk = self.bulk_rows_inserted.load(Ordering::Relaxed);
        let checkpoints = self.wal_checkpoints.load(Ordering::Relaxed);
        let gc_batches = self.group_commit_batches.load(Ordering::Relaxed);
        let gc_ops = self.group_commit_ops.load(Ordering::Relaxed);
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
            let cnt = self.latency_buckets_ms[idx].load(Ordering::Relaxed);
            out.push_str(&format!(
                "pockettsql_query_duration_seconds_bucket{{le=\"{le}\"}} {cnt}\n"
            ));
        }
        let total_hist = self.latency_buckets_ms[6].load(Ordering::Relaxed);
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

pub type ParseCache = Arc<Mutex<HashMap<String, Arc<Vec<Batch>>>>>;

pub struct Engine {
    instance: Arc<Instance>,
    next_session_id: AtomicU64,
    metrics: Arc<EngineMetrics>,
    parse_cache: ParseCache,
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
        Arc::new(Self {
            instance,
            next_session_id: AtomicU64::new(51),
            metrics: Arc::new(EngineMetrics::default()),
            parse_cache: Arc::new(Mutex::new(HashMap::new())),
            agent_last_runs: Mutex::new(HashMap::new()),
        })
    }

    pub fn instance(&self) -> &Arc<Instance> {
        &self.instance
    }

    pub fn metrics(&self) -> &Arc<EngineMetrics> {
        &self.metrics
    }

    pub fn parse_batches_cached(&self, sql: &str) -> Result<Arc<Vec<Batch>>, SqlError> {
        if sql.len() <= 8192
            && let Some(cached) = self.parse_cache.lock().get(sql).cloned()
        {
            return Ok(cached);
        }
        let parsed = Arc::new(parse_batches(sql)?);
        if sql.len() <= 8192 {
            let mut guard = self.parse_cache.lock();
            if guard.len() >= 512 {
                guard.clear();
            }
            guard.insert(sql.to_string(), Arc::clone(&parsed));
        }
        Ok(parsed)
    }

    pub fn open_session(&self, db_name: &str, login_name: &str) -> Result<Session, SqlError> {
        let sid = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        Session::new_with_shared(
            Arc::clone(&self.instance),
            sid,
            db_name,
            login_name,
            Arc::clone(&self.metrics),
            Arc::clone(&self.parse_cache),
        )
    }

    pub fn verify_login(&self, username: &str, password: &str) -> Result<(), SqlError> {
        self.instance.verify_login(username, password)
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
                let sid = self.next_session_id.fetch_add(1, Ordering::Relaxed);
                let _ = run_msdb_job_by_id(&self.instance, &msdb, sid, &job_id);
                executed += 1;
            }
        }
        // Periodic Change Tracking & CDC retention cleanup across all online user databases.
        if let Ok(dbs) = self.instance.list_databases() {
            let now_ms = chrono::Utc::now().timestamp_millis();
            for (_, db_name, _, _) in dbs {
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
        let handle = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                let _ = eng.run_due_agent_jobs();
                std::thread::sleep(Duration::from_millis(250));
            }
        });
        AgentSchedulerGuard {
            stop,
            handle: Some(handle),
        }
    }
}
