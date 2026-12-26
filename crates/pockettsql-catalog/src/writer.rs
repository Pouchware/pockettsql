use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::task::{Context, Poll, Waker};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pockettsql_types::SqlError;
use parking_lot::{Condvar, Mutex, RwLock};
use rusqlite::{Connection, types::Value as SqliteValue};

use crate::functions::{SessionRuntimeInfo, register_sqlite_extensions};
use crate::instance::{StorageConfig, SyncMode};

pub type ShardKey = (String, String);
type WriteResult = Result<(usize, i64), rusqlite::Error>;

/// Maximum on-disk `-wal` file size retained after a WAL reset (64 MiB).
pub const WAL_JOURNAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;
/// Soft cap on active WAL frames (~64 MiB at 4 KiB pages) before triggering a
/// coordinated reader snapshot release and writer-side PASSIVE wrap catch-up.
pub const WAL_SOFT_CAP_FRAMES: i32 = 16_384;
/// Fallback `-wal` size threshold (80 MiB — strictly above the 64 MiB
/// `journal_size_limit` high-water mark so an already-capped `-wal` file never
/// triggers spurious writer-thread checkpoints!) for embedded/standalone writers
/// running without a periodic background checkpointer.
const WRITER_FALLBACK_WAL_BYTES: u64 = 80 * 1024 * 1024;
/// Check `-wal` fallback threshold once every N committed write ops.
const WRITER_FALLBACK_OP_INTERVAL: u64 = 16_384;

/// Inline storage for up to 4 SQLite parameters (zero heap allocation for common OLTP DML,
/// while keeping `WriteRequest` compact in `WriteCoordinator` group-commit batches).
#[allow(clippy::large_enum_variant)]
pub enum WriteParams {
    Inline {
        len: u8,
        arr: [SqliteValue; 4],
    },
    Heap(Vec<SqliteValue>),
}

impl WriteParams {
    #[inline]
    pub fn from_vec(mut v: Vec<SqliteValue>) -> Self {
        if v.len() <= 4 {
            let len = v.len() as u8;
            let mut arr: [SqliteValue; 4] = std::array::from_fn(|_| SqliteValue::Null);
            for (dst, src) in arr.iter_mut().zip(v.drain(..)) {
                *dst = src;
            }
            Self::Inline { len, arr }
        } else {
            Self::Heap(v)
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[SqliteValue] {
        match self {
            Self::Inline { len, arr } => &arr[..*len as usize],
            Self::Heap(v) => v.as_slice(),
        }
    }
}

struct AsyncWriteState {
    failed_params: Option<Box<WriteParams>>,
    res: Option<WriteResult>,
    waker: Option<Waker>,
    closed: bool,
}

struct AsyncWriteReply {
    state: Arc<Mutex<AsyncWriteState>>,
    sent: bool,
}

impl AsyncWriteReply {
    #[inline]
    fn send(mut self, res: WriteResult) {
        self.sent = true;
        let waker = {
            let mut g = self.state.lock();
            g.res = Some(res);
            g.waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }
}

impl Drop for AsyncWriteReply {
    fn drop(&mut self) {
        if !self.sent {
            let waker = {
                let mut g = self.state.lock();
                g.closed = true;
                g.waker.take()
            };
            if let Some(w) = waker {
                w.wake();
            }
        }
    }
}

pub struct PendingWriteOp {
    state: Arc<Mutex<AsyncWriteState>>,
    _inflight: InflightGuard,
}

impl PendingWriteOp {
    /// Available only after a constraint failure. Successful requests release
    /// their parameters on the writer thread just as before.
    pub fn take_failed_params(&mut self) -> Option<Box<WriteParams>> {
        self.state.lock().failed_params.take()
    }
}

impl Future for PendingWriteOp {
    type Output = Result<WriteResult, SqlError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut g = self.state.lock();
        if let Some(res) = g.res.take() {
            return Poll::Ready(Ok(res));
        }
        if g.closed {
            return Poll::Ready(Err(SqlError::internal(
                "Writer worker dropped reply channel.",
            )));
        }
        match &mut g.waker {
            Some(existing) if existing.will_wake(cx.waker()) => {}
            slot => *slot = Some(cx.waker().clone()),
        }
        Poll::Pending
    }
}

enum WriteReply {
    Sync(SyncSender<WriteResult>),
    Async(AsyncWriteReply),
}

impl WriteReply {
    #[inline]
    fn send(self, res: WriteResult) {
        match self {
            Self::Sync(tx) => {
                let _ = tx.send(res);
            }
            Self::Async(tx) => tx.send(res),
        }
    }
}

struct WriteRequest {
    sql: Arc<str>,
    params: WriteParams,
    reply: WriteReply,
}

impl WriteRequest {
    fn finish(self, result: WriteResult) -> (WriteReply, WriteResult) {
        if result.as_ref().is_err_and(|e| e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation))
            && let WriteReply::Async(reply) = &self.reply
        {
            reply.state.lock().failed_params = Some(Box::new(self.params));
        }
        (self.reply, result)
    }
}

struct QueueState {
    pending: Vec<WriteRequest>,
    shutdown: Option<SyncSender<()>>,
    closed: bool,
}

struct SharedQueue {
    state: Mutex<QueueState>,
    cv: Condvar,
}

/// Cached direct handle to a shard's dedicated single-writer thread.
/// Eliminates map lookups, string lowercasing, and PathBuf cloning on the DML hot path.
#[derive(Clone)]
pub struct ShardWriterHandle {
    queue: Arc<SharedQueue>,
    inflight: Arc<AtomicUsize>,
}

impl std::fmt::Debug for ShardWriterHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShardWriterHandle")
            .field("inflight", &self.inflight.load(Ordering::Relaxed))
            .finish()
    }
}

impl ShardWriterHandle {
    /// Non-blocking async submission directly into the shard's group-commit queue.
    #[inline]
    pub fn submit_async(
        &self,
        sql: Arc<str>,
        params: WriteParams,
    ) -> Result<PendingWriteOp, SqlError> {
        self.inflight.fetch_add(1, Ordering::Relaxed);
        let inflight_guard = InflightGuard(Arc::clone(&self.inflight));

        let state = Arc::new(Mutex::new(AsyncWriteState {
            failed_params: None,
            res: None,
            waker: None,
            closed: false,
        }));
        let req = WriteRequest {
            sql,
            params,
            reply: WriteReply::Async(AsyncWriteReply {
                state: Arc::clone(&state),
                sent: false,
            }),
        };
        {
            let mut g = self.queue.state.lock();
            if g.closed || g.shutdown.is_some() {
                return Err(SqlError::internal("Database writer worker is closed."));
            }
            let was_empty = g.pending.is_empty();
            g.pending.push(req);
            if was_empty {
                self.queue.cv.notify_one();
            }
        }
        Ok(PendingWriteOp {
            state,
            _inflight: inflight_guard,
        })
    }
}

struct WorkerHandle {
    queue: Arc<SharedQueue>,
    inflight: Arc<AtomicUsize>,
    wrap_requested: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

struct InflightGuard(Arc<AtomicUsize>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct WriterShared {
    window_us: AtomicU64,
    batches_committed: Arc<AtomicU64>,
    ops_committed: Arc<AtomicU64>,
    wal_reset_epoch: Arc<AtomicU64>,
}

pub struct WriteCoordinator {
    workers: RwLock<HashMap<ShardKey, WorkerHandle>>,
    shared: Arc<WriterShared>,
    pub batches_committed: Arc<AtomicU64>,
    pub ops_committed: Arc<AtomicU64>,
}

impl std::fmt::Debug for WriteCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteCoordinator")
            .field("window_us", &self.shared.window_us.load(Ordering::Relaxed))
            .field("batches_committed", &self.batches_committed.load(Ordering::Relaxed))
            .field("ops_committed", &self.ops_committed.load(Ordering::Relaxed))
            .finish()
    }
}

impl Default for WriteCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl WriteCoordinator {
    pub fn new() -> Self {
        let batches_committed = Arc::new(AtomicU64::new(0));
        let ops_committed = Arc::new(AtomicU64::new(0));
        let wal_reset_epoch = Arc::new(AtomicU64::new(0));
        let shared = Arc::new(WriterShared {
            window_us: AtomicU64::new(1000),
            batches_committed: Arc::clone(&batches_committed),
            ops_committed: Arc::clone(&ops_committed),
            wal_reset_epoch,
        });
        Self {
            workers: RwLock::new(HashMap::new()),
            shared,
            batches_committed,
            ops_committed,
        }
    }

    pub fn wal_reset_epoch_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.shared.wal_reset_epoch)
    }

    /// Signal active writer thread(s) for `db_name` to run a quick non-blocking
    /// `PASSIVE` catch-up right between two group-commit batches so `nBackfill == mxFrame`
    /// and the next commit wraps `-wal` back to frame 1.
    pub fn request_wal_wrap(&self, db_name: &str) {
        let target = db_name.to_ascii_lowercase();
        let guard = self.workers.read();
        for ((d, _), handle) in guard.iter() {
            if *d == target {
                handle.wrap_requested.store(true, Ordering::Release);
            }
        }
    }

    pub fn set_window_us(&self, window_us: u64) {
        self.shared.window_us.store(window_us, Ordering::Relaxed);
    }

    pub fn window_us(&self) -> u64 {
        self.shared.window_us.load(Ordering::Relaxed)
    }

    pub fn get_or_spawn_handle(
        self: &Arc<Self>,
        db_name: &str,
        shard_name: &str,
        db_path: PathBuf,
        storage_cfg: StorageConfig,
        write_epoch: Option<Arc<AtomicU64>>,
    ) -> Result<ShardWriterHandle, SqlError> {
        let key: ShardKey = (db_name.to_ascii_lowercase(), shard_name.to_ascii_lowercase());
        {
            let guard = self.workers.read();
            if let Some(h) = guard.get(&key) {
                return Ok(ShardWriterHandle {
                    queue: Arc::clone(&h.queue),
                    inflight: Arc::clone(&h.inflight),
                });
            }
        }
        let mut guard = self.workers.write();
        if let Some(h) = guard.get(&key) {
            return Ok(ShardWriterHandle {
                queue: Arc::clone(&h.queue),
                inflight: Arc::clone(&h.inflight),
            });
        }
        let queue = Arc::new(SharedQueue {
            state: Mutex::new(QueueState {
                pending: Vec::with_capacity(256),
                shutdown: None,
                closed: false,
            }),
            cv: Condvar::new(),
        });
        let shared = Arc::clone(&self.shared);
        let inflight = Arc::new(AtomicUsize::new(0));
        let inflight_loop = Arc::clone(&inflight);
        let wrap_requested = Arc::new(AtomicBool::new(false));
        let wrap_loop = Arc::clone(&wrap_requested);
        let queue_loop = Arc::clone(&queue);
        let db_clone = db_name.to_string();
        let join = thread::Builder::new()
            .name(format!("pockettsql-writer-{}-{}", key.0, key.1))
            .spawn(move || {
                writer_loop(
                    shared,
                    db_clone,
                    db_path,
                    storage_cfg,
                    queue_loop,
                    inflight_loop,
                    wrap_loop,
                    write_epoch,
                );
            })
            .map_err(|e| SqlError::internal(format!("Failed to spawn writer thread: {e}")))?;
        guard.insert(
            key,
            WorkerHandle {
                queue: Arc::clone(&queue),
                inflight: Arc::clone(&inflight),
                wrap_requested,
                join: Some(join),
            },
        );
        Ok(ShardWriterHandle { queue, inflight })
    }

    /// Submits a write SQL statement to the dedicated single-writer thread for `(db_key, shard_key)`
    /// with group commit batching (blocking caller).
    pub fn execute_on_shard(
        self: &Arc<Self>,
        db_name: &str,
        shard_name: &str,
        db_path: PathBuf,
        storage_cfg: StorageConfig,
        sql: String,
        params: Vec<SqliteValue>,
    ) -> Result<WriteResult, SqlError> {
        let handle = self.get_or_spawn_handle(db_name, shard_name, db_path, storage_cfg, None)?;

        handle.inflight.fetch_add(1, Ordering::Relaxed);
        let _inflight_guard = InflightGuard(Arc::clone(&handle.inflight));

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let req = WriteRequest {
            sql: Arc::from(sql),
            params: WriteParams::from_vec(params),
            reply: WriteReply::Sync(reply_tx),
        };
        {
            let mut g = handle.queue.state.lock();
            if g.closed || g.shutdown.is_some() {
                let key = (db_name.to_ascii_lowercase(), shard_name.to_ascii_lowercase());
                drop(g);
                self.workers.write().remove(&key);
                return Err(SqlError::internal("Database writer worker is closed."));
            }
            let was_empty = g.pending.is_empty();
            g.pending.push(req);
            if was_empty {
                handle.queue.cv.notify_one();
            }
        }
        match reply_rx.recv() {
            Ok(res) => Ok(res),
            Err(_) => Err(SqlError::internal("Writer worker dropped reply channel.")),
        }
    }

    /// Non-blocking async submission for sharded Tokio `LocalSet` workers so sibling connections
    /// on the same I/O thread coalesce into the same group-commit batch while awaiting completion.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_on_shard_async(
        self: &Arc<Self>,
        db_name: &str,
        shard_name: &str,
        db_path: PathBuf,
        storage_cfg: StorageConfig,
        sql: Arc<str>,
        params: WriteParams,
        write_epoch: Option<Arc<AtomicU64>>,
    ) -> Result<PendingWriteOp, SqlError> {
        let handle =
            self.get_or_spawn_handle(db_name, shard_name, db_path, storage_cfg, write_epoch)?;
        handle.submit_async(sql, params)
    }

    pub fn close_db(&self, db_name: &str) {
        let target = db_name.to_ascii_lowercase();
        let handles: Vec<WorkerHandle> = {
            let mut guard = self.workers.write();
            let keys: Vec<ShardKey> = guard
                .keys()
                .filter(|(d, _)| *d == target)
                .cloned()
                .collect();
            let mut removed = Vec::with_capacity(keys.len());
            for k in keys {
                if let Some(h) = guard.remove(&k) {
                    removed.push(h);
                }
            }
            removed
        };
        for mut h in handles {
            let (tx, rx) = mpsc::sync_channel(1);
            {
                let mut g = h.queue.state.lock();
                g.shutdown = Some(tx);
                h.queue.cv.notify_one();
            }
            let _ = rx.recv_timeout(Duration::from_secs(5));
            if let Some(j) = h.join.take() {
                let _ = j.join();
            }
        }
    }

    pub fn shutdown_all(&self) {
        let handles: Vec<WorkerHandle> = {
            let mut guard = self.workers.write();
            guard.drain().map(|(_, h)| h).collect()
        };
        for mut h in handles {
            let (tx, rx) = mpsc::sync_channel(1);
            {
                let mut g = h.queue.state.lock();
                g.shutdown = Some(tx);
                h.queue.cv.notify_one();
            }
            let _ = rx.recv_timeout(Duration::from_secs(5));
            if let Some(j) = h.join.take() {
                let _ = j.join();
            }
        }
    }
}

impl Drop for WriteCoordinator {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

fn open_writer_conn(
    db_name: &str,
    db_path: &PathBuf,
    sc: StorageConfig,
) -> Result<Connection, rusqlite::Error> {
    let is_aes = crate::aes_vfs::is_registered_encrypted_path(db_path);
    // Keep `master` on the shared-mmap / normal-cache path: default connections
    // without `CREATE DATABASE` store user tables in `master`, and when `master.db`
    // is tiny at idle (<500 KiB) one shared mmap costs negligible RssFile.
    let is_cold_sys_db = matches!(
        db_name.to_ascii_lowercase().as_str(),
        "tempdb" | "model" | "msdb"
    );
    let open_flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
        | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = if is_aes {
        crate::aes_vfs::ensure_aes_vfs_registered();
        Connection::open_with_flags_and_vfs(
            db_path,
            open_flags,
            crate::aes_vfs::AES_VFS_NAME,
        )?
    } else if !is_cold_sys_db && crate::shared_mmap_vfs::is_available() {
        crate::shared_mmap_vfs::ensure_shared_mmap_vfs_registered();
        Connection::open_with_flags_and_vfs(
            db_path,
            open_flags,
            crate::shared_mmap_vfs::SHARED_MMAP_VFS_NAME,
        )?
    } else {
        Connection::open_with_flags(db_path, open_flags)?
    };
    let sync_kw = match sc.synchronous {
        SyncMode::Full => "FULL",
        SyncMode::Normal => "NORMAL",
    };
    let cache_kb = if is_cold_sys_db { -64 } else { sc.cache_size_kb };
    let mmap_pragma = if is_aes {
        ""
    } else if is_cold_sys_db {
        " PRAGMA mmap_size = 0;"
    } else {
        " PRAGMA mmap_size = 268435456;"
    };
    // Disable synchronous `wal_autocheckpoint` on the dedicated single-writer thread:
    // under sustained 1M-row random UPDATEs, a synchronous 1000-page autocheckpoint stalls
    // the writer for ~80-95ms every 1000 dirty pages. Background non-blocking PASSIVE
    // checkpoints in the server keep WAL bounded without blocking group-commit batches,
    // and `journal_size_limit` truncates `-wal` to <=64 MiB as soon as it wraps to frame 1.
    // This thread serves every session, and does not know the lock timeout or
    // the cancellation of one. A session that finds the file busy waits itself.
    let pragmas = format!(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = {sync_kw}; PRAGMA journal_size_limit = {WAL_JOURNAL_SIZE_LIMIT_BYTES}; PRAGMA cache_size = {cache_kb}; PRAGMA wal_autocheckpoint = 0; PRAGMA temp_store = MEMORY; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 50;{mmap_pragma}",
    );
    conn.execute_batch(&pragmas)?;
    // WriteCoordinator executes through WriterStmtCache exclusively.
    conn.set_prepared_statement_cache_capacity(0);
    let rt = Arc::new(parking_lot::RwLock::new(SessionRuntimeInfo::new(
        db_name, "sa",
    )));
    let _ = register_sqlite_extensions(&conn, rt);
    Ok(conn)
}

struct WriterStmtCache {
    entries: Vec<(Arc<str>, *mut rusqlite::ffi::sqlite3_stmt)>,
}

impl WriterStmtCache {
    fn new() -> Self {
        Self {
            entries: Vec::with_capacity(16),
        }
    }

    #[inline]
    fn get_or_prepare(
        &mut self,
        conn: &Connection,
        sql: &Arc<str>,
    ) -> Result<*mut rusqlite::ffi::sqlite3_stmt, rusqlite::Error> {
        if let Some(first) = self.entries.first()
            && (Arc::ptr_eq(&first.0, sql) || *first.0 == **sql)
        {
            return Ok(first.1);
        }
        if let Some(pos) = self
            .entries
            .iter()
            .position(|(k, _)| Arc::ptr_eq(k, sql) || **k == **sql)
        {
            self.entries.swap(0, pos);
            return Ok(self.entries[0].1);
        }
        if self.entries.len() >= 32 {
            let (_, old) = self.entries.pop().unwrap();
            if !old.is_null() {
                unsafe {
                    rusqlite::ffi::sqlite3_finalize(old);
                }
            }
        }
        let mut raw_stmt: *mut rusqlite::ffi::sqlite3_stmt = std::ptr::null_mut();
        let rc = unsafe {
            rusqlite::ffi::sqlite3_prepare_v3(
                conn.handle(),
                sql.as_ptr().cast::<std::ffi::c_char>(),
                i32::try_from(sql.len()).map_err(|_| rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_TOOBIG), None,
                ))?,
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
            return Err(writer_raw_err(conn, rc));
        }
        self.entries.push((Arc::clone(sql), raw_stmt));
        let last = self.entries.len() - 1;
        self.entries.swap(0, last);
        Ok(raw_stmt)
    }

    fn clear(&mut self) {
        for (_, stmt) in self.entries.drain(..) {
            if !stmt.is_null() {
                unsafe {
                    rusqlite::ffi::sqlite3_finalize(stmt);
                }
            }
        }
    }
}

impl Drop for WriterStmtCache {
    fn drop(&mut self) {
        self.clear();
    }
}

fn writer_raw_err(conn: &Connection, rc: std::ffi::c_int) -> rusqlite::Error {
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

/// # Safety
/// The caller must hold exclusive use of a live prepared statement.
#[inline]
pub unsafe fn validate_bind_count(raw_stmt: *mut rusqlite::ffi::sqlite3_stmt, count: usize) -> rusqlite::Result<()> {
    use rusqlite::ffi;
    // Reset retains numeric bindings. Validate arity before touching a
    // cached statement so no request can inherit another request's values.
    let expected = unsafe { ffi::sqlite3_bind_parameter_count(raw_stmt) } as usize;
    if count != expected {
        return Err(rusqlite::Error::InvalidParameterCount(count, expected));
    }
    Ok(())
}

/// Execute a write whose result rows are not exposed to the client.
///
/// # Safety
/// The caller must own a live, fully bound statement until reset.
#[inline]
pub unsafe fn finish_write(raw_stmt: *mut rusqlite::ffi::sqlite3_stmt) -> i32 {
    use rusqlite::ffi;
    // A RETURNING row precedes final status, including commit errors.
    let mut step_rc = unsafe { ffi::sqlite3_step(raw_stmt) };
    while step_rc == ffi::SQLITE_ROW {
        step_rc = unsafe { ffi::sqlite3_step(raw_stmt) };
    }
    step_rc
}

#[inline]
fn exec_raw_write_stmt(
    conn: &Connection,
    cache: &mut WriterStmtCache,
    sql: &Arc<str>,
    params: &[SqliteValue],
) -> WriteResult {
    use rusqlite::ffi;
    let raw_stmt = cache.get_or_prepare(conn, sql)?;
    unsafe { validate_bind_count(raw_stmt, params.len())? };
    let mut needs_clear = false;
    for (idx, val) in params.iter().enumerate() {
        let bind_idx = (idx + 1) as std::ffi::c_int;
        let rc = match val {
            SqliteValue::Null => unsafe { ffi::sqlite3_bind_null(raw_stmt, bind_idx) },
            SqliteValue::Integer(i) => unsafe { ffi::sqlite3_bind_int64(raw_stmt, bind_idx, *i) },
            SqliteValue::Real(f) => unsafe { ffi::sqlite3_bind_double(raw_stmt, bind_idx, *f) },
            SqliteValue::Text(s) => {
                needs_clear = true;
                unsafe {
                    ffi::sqlite3_bind_text64(
                        raw_stmt,
                        bind_idx,
                        s.as_ptr().cast::<std::ffi::c_char>(),
                        s.len() as u64,
                        ffi::SQLITE_STATIC(),
                        ffi::SQLITE_UTF8 as u8,
                    )
                }
            }
            SqliteValue::Blob(b) => {
                needs_clear = true;
                unsafe {
                    ffi::sqlite3_bind_blob64(
                        raw_stmt,
                        bind_idx,
                        b.as_ptr().cast::<std::ffi::c_void>(),
                        b.len() as u64,
                        ffi::SQLITE_STATIC(),
                    )
                }
            }
        };
        if rc != ffi::SQLITE_OK {
            let error = writer_raw_err(conn, rc);
            unsafe {
                ffi::sqlite3_reset(raw_stmt);
                ffi::sqlite3_clear_bindings(raw_stmt);
            }
            return Err(error);
        }
    }
    let step_rc = unsafe { finish_write(raw_stmt) };
    let res = if step_rc == ffi::SQLITE_DONE {
        let affected = unsafe { ffi::sqlite3_changes64(conn.handle()) }.max(0) as usize;
        let lid = conn.last_insert_rowid();
        Ok((affected, lid))
    } else {
        Err(writer_raw_err(conn, step_rc))
    };
    unsafe {
        ffi::sqlite3_reset(raw_stmt);
        if needs_clear {
            ffi::sqlite3_clear_bindings(raw_stmt);
        }
    }
    res
}

#[allow(clippy::too_many_arguments)]
fn writer_loop(
    shared: Arc<WriterShared>,
    db_name: String,
    db_path: PathBuf,
    storage_cfg: StorageConfig,
    queue: Arc<SharedQueue>,
    inflight: Arc<AtomicUsize>,
    wrap_requested: Arc<AtomicBool>,
    write_epoch: Option<Arc<AtomicU64>>,
) {
    let Ok(mut conn) = open_writer_conn(&db_name, &db_path, storage_cfg) else {
        let mut g = queue.state.lock();
        g.closed = true;
        return;
    };

    let wal_path = {
        let mut s = db_path.as_os_str().to_owned();
        s.push("-wal");
        PathBuf::from(s)
    };
    let mut stmt_cache = WriterStmtCache::new();
    let mut batch: Vec<WriteRequest> = Vec::with_capacity(256);
    let mut outcomes: Vec<(WriteReply, WriteResult)> = Vec::with_capacity(256);
    let mut ops_since_check: u64 = 0;

    loop {
        batch.clear();
        if batch.capacity() > 1024 {
            batch.shrink_to(256);
        }
        if outcomes.capacity() > 1024 {
            outcomes.shrink_to(256);
        }
        let shutdown_ack: Option<SyncSender<()>>;
        {
            let mut g = queue.state.lock();
            while g.pending.is_empty() && g.shutdown.is_none() {
                queue.cv.wait(&mut g);
            }
            std::mem::swap(&mut batch, &mut g.pending);
            shutdown_ack = g.shutdown.take();
        }

        if shutdown_ack.is_none() && !batch.is_empty() {
            // Natural group commit (PostgreSQL/RocksDB style): when the previous commit was running,
            // concurrent writers already queued in `g.pending` and were swapped in O(1) above.
            // Avoid OS timer sleeps (`Condvar::wait_for` oversleeps 500-1000µs on macOS); only do a
            // brief yield if we grabbed a single op while sibling writers are already in flight.
            if shared.window_us.load(Ordering::Relaxed) > 0 && batch.len() == 1 && inflight.load(Ordering::Relaxed) > 1 {
                for _ in 0..2 {
                    thread::yield_now();
                    let mut g = queue.state.lock();
                    if !g.pending.is_empty() {
                        batch.append(&mut g.pending);
                        break;
                    }
                }
            }
        }

        let batch_len = batch.len() as u64;
        if !batch.is_empty() {
            execute_group_commit_batch(
                &mut conn,
                &mut stmt_cache,
                &mut batch,
                &mut outcomes,
                &shared,
                write_epoch.as_deref(),
            );
            ops_since_check = ops_since_check.saturating_add(batch_len);
        }

        // A failed rollback must never leave the next batch inside an
        // abandoned transaction. Retire the connection and release waiters.
        if !conn.is_autocommit() {
            let pending = {
                let mut state = queue.state.lock();
                state.closed = true;
                std::mem::take(&mut state.pending)
            };
            drop(pending);
            stmt_cache.clear();
            drop(conn);
            if let Some(ack) = shutdown_ack {
                let _ = ack.send(());
            }
            break;
        }

        if shutdown_ack.is_none() {
            let requested = wrap_requested.swap(false, Ordering::AcqRel);
            let fallback_due = if !requested && ops_since_check >= WRITER_FALLBACK_OP_INTERVAL {
                ops_since_check = 0;
                std::fs::metadata(&wal_path)
                    .map(|m| m.len() >= WRITER_FALLBACK_WAL_BYTES)
                    .unwrap_or(false)
            } else {
                false
            };
            if requested || fallback_due {
                ops_since_check = 0;
                run_passive_wal_catchup(&conn, &shared.wal_reset_epoch);
            }
        }

        if let Some(ack) = shutdown_ack {
            stmt_cache.clear();
            let _ = conn.close();
            queue.state.lock().closed = true;
            let _ = ack.send(());
            break;
        }
    }
}

fn run_passive_wal_catchup(conn: &Connection, wal_reset_epoch: &AtomicU64) {
    let mut log_frames: std::ffi::c_int = 0;
    let mut ckpt_frames: std::ffi::c_int = 0;
    let rc = unsafe {
        rusqlite::ffi::sqlite3_wal_checkpoint_v2(
            conn.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_CHECKPOINT_PASSIVE,
            &mut log_frames,
            &mut ckpt_frames,
        )
    };
    if (rc == rusqlite::ffi::SQLITE_OK || rc == rusqlite::ffi::SQLITE_BUSY)
        && log_frames >= WAL_SOFT_CAP_FRAMES
        && ckpt_frames < log_frames
    {
        wal_reset_epoch.fetch_add(1, Ordering::Release);
    }
}

fn execute_group_commit_batch(
    conn: &mut Connection,
    stmt_cache: &mut WriterStmtCache,
    batch: &mut Vec<WriteRequest>,
    outcomes: &mut Vec<(WriteReply, WriteResult)>,
    shared: &WriterShared,
    write_epoch: Option<&AtomicU64>,
) {
    let record = |successful: u64| {
        if successful != 0 {
            if let Some(ep) = write_epoch {
                ep.fetch_add(1, Ordering::Release);
            }
            shared.batches_committed.fetch_add(1, Ordering::Release);
            shared.ops_committed.fetch_add(successful, Ordering::Release);
        }
    };
    if batch.len() == 1 {
        let req = batch.pop().unwrap();
        let result = exec_raw_write_stmt(conn, stmt_cache, &req.sql, req.params.as_slice());
        record(u64::from(result.is_ok()));
        let (reply,result) = req.finish(result);
        reply.send(result);
        return;
    }

    let tx = match conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) {
        Ok(tx) => tx,
        Err(err) => {
            for req in batch.drain(..) {
                req.reply.send(Err(batch_error(&err)));
            }
            return;
        }
    };
    outcomes.clear();
    let mut successful = 0;
    let mut pending = batch.drain(..);
    while let Some(req) = pending.next() {
        let result = exec_raw_write_stmt(&tx, stmt_cache, &req.sql, req.params.as_slice());
        // ABORT leaves the transaction alive. FULL, IOERR and ROLLBACK can
        // end it. Never let another queued statement run in autocommit.
        if tx.is_autocommit() {
            let cause = result.err().unwrap_or(rusqlite::Error::InvalidQuery);
            for (reply, previous) in outcomes.drain(..) {
                reply.send(previous.and_then(|_| Err(batch_error(&cause))));
            }
            for skipped in pending {
                skipped.reply.send(Err(batch_error(&cause)));
            }
            req.reply.send(Err(cause));
            return;
        }
        successful += u64::from(result.is_ok());
        outcomes.push(req.finish(result));
    }

    match tx.commit() {
        Ok(()) => {
            record(successful);
            for (reply, result) in outcomes.drain(..) {
                reply.send(result);
            }
        }
        Err(err) => {
            for (reply, previous) in outcomes.drain(..) {
                reply.send(previous.and_then(|_| Err(batch_error(&err))));
            }
        }
    }
}

fn batch_error(cause: &rusqlite::Error) -> rusqlite::Error {
    use rusqlite::ffi;
    // A sibling's constraint violation must not be attributed to an
    // unrelated request. Preserve storage failures and lock diagnostics.
    let code = match cause {
        rusqlite::Error::SqliteFailure(code, _) if code.code != ffi::ErrorCode::ConstraintViolation => *code,
        _ => ffi::Error::new(ffi::SQLITE_ABORT_ROLLBACK),
    };
    rusqlite::Error::SqliteFailure(code, Some(format!("Writer transaction aborted: {code}")))
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
