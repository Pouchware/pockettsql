use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pockettsql_types::SqlError;
use parking_lot::Mutex;
use rusqlite::{Connection, types::Value as SqliteValue};

use crate::functions::{SessionRuntimeInfo, register_sqlite_extensions};
use crate::instance::{StorageConfig, SyncMode};

pub type ShardKey = (String, String);

struct WriteRequest {
    sql: String,
    params: Vec<SqliteValue>,
    reply: SyncSender<Result<(usize, i64), rusqlite::Error>>,
}

enum WorkerCmd {
    Exec(WriteRequest),
    Shutdown(SyncSender<()>),
}

struct WorkerHandle {
    tx: Sender<WorkerCmd>,
    inflight: Arc<AtomicUsize>,
    join: Option<JoinHandle<()>>,
}

struct InflightGuard(Arc<AtomicUsize>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct WriteCoordinator {
    workers: Mutex<HashMap<ShardKey, WorkerHandle>>,
    window_us: AtomicU64,
    pub batches_committed: AtomicU64,
    pub ops_committed: AtomicU64,
}

impl Default for WriteCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl WriteCoordinator {
    pub fn new() -> Self {
        Self {
            workers: Mutex::new(HashMap::new()),
            window_us: AtomicU64::new(1000),
            batches_committed: AtomicU64::new(0),
            ops_committed: AtomicU64::new(0),
        }
    }

    pub fn set_window_us(&self, window_us: u64) {
        self.window_us.store(window_us, Ordering::Relaxed);
    }

    pub fn window_us(&self) -> u64 {
        self.window_us.load(Ordering::Relaxed)
    }

    /// Submits a write SQL statement to the dedicated single-writer thread for `(db_key, shard_key)`
    /// with group commit batching.
    pub fn execute_on_shard(
        self: &Arc<Self>,
        db_name: &str,
        shard_name: &str,
        db_path: PathBuf,
        storage_cfg: StorageConfig,
        sql: String,
        params: Vec<SqliteValue>,
    ) -> Result<Result<(usize, i64), rusqlite::Error>, SqlError> {
        let key: ShardKey = (db_name.to_ascii_lowercase(), shard_name.to_ascii_lowercase());
        let (tx, inflight) = {
            let mut guard = self.workers.lock();
            if let Some(h) = guard.get(&key) {
                (h.tx.clone(), Arc::clone(&h.inflight))
            } else {
                let (tx, rx) = mpsc::channel::<WorkerCmd>();
                let coord = Arc::clone(self);
                let inflight = Arc::new(AtomicUsize::new(0));
                let inflight_loop = Arc::clone(&inflight);
                let db_clone = db_name.to_string();
                let join = thread::Builder::new()
                    .name(format!("pockettsql-writer-{}-{}", key.0, key.1))
                    .spawn(move || {
                        writer_loop(coord, db_clone, db_path, storage_cfg, rx, inflight_loop);
                    })
                    .map_err(|e| SqlError::internal(format!("Failed to spawn writer thread: {e}")))?;
                guard.insert(
                    key.clone(),
                    WorkerHandle {
                        tx: tx.clone(),
                        inflight: Arc::clone(&inflight),
                        join: Some(join),
                    },
                );
                (tx, inflight)
            }
        };

        inflight.fetch_add(1, Ordering::Relaxed);
        let _inflight_guard = InflightGuard(inflight);

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let req = WriteRequest {
            sql,
            params,
            reply: reply_tx,
        };
        if tx.send(WorkerCmd::Exec(req)).is_err() {
            // Worker exited (e.g. DB dropped); evict stale handle cleanly.
            self.workers.lock().remove(&key);
            return Err(SqlError::internal("Database writer worker is closed."));
        }
        match reply_rx.recv() {
            Ok(res) => Ok(res),
            Err(_) => Err(SqlError::internal("Writer worker dropped reply channel.")),
        }
    }

    pub fn close_db(&self, db_name: &str) {
        let target = db_name.to_ascii_lowercase();
        let handles: Vec<WorkerHandle> = {
            let mut guard = self.workers.lock();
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
            let _ = h.tx.send(WorkerCmd::Shutdown(tx));
            let _ = rx.recv_timeout(Duration::from_secs(5));
            if let Some(j) = h.join.take() {
                let _ = j.join();
            }
        }
    }

    pub fn shutdown_all(&self) {
        let handles: Vec<WorkerHandle> = {
            let mut guard = self.workers.lock();
            guard.drain().map(|(_, h)| h).collect()
        };
        for mut h in handles {
            let (tx, rx) = mpsc::sync_channel(1);
            let _ = h.tx.send(WorkerCmd::Shutdown(tx));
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
    let conn = if is_aes {
        crate::aes_vfs::ensure_aes_vfs_registered();
        Connection::open_with_flags_and_vfs(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_CREATE,
            crate::aes_vfs::AES_VFS_NAME,
        )?
    } else {
        Connection::open(db_path)?
    };
    let sync_kw = match sc.synchronous {
        SyncMode::Full => "FULL",
        SyncMode::Normal => "NORMAL",
    };
    let mmap_pragma = if is_aes {
        ""
    } else {
        " PRAGMA mmap_size = 268435456;"
    };
    let pragmas = format!(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = {sync_kw}; PRAGMA cache_size = {}; PRAGMA wal_autocheckpoint = {}; PRAGMA temp_store = MEMORY; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 15000;{mmap_pragma}",
        sc.cache_size_kb, sc.wal_autocheckpoint
    );
    conn.execute_batch(&pragmas)?;
    conn.set_prepared_statement_cache_capacity(128);
    let rt = Arc::new(parking_lot::RwLock::new(SessionRuntimeInfo::new(
        db_name, "sa",
    )));
    let _ = register_sqlite_extensions(&conn, rt);
    Ok(conn)
}

fn writer_loop(
    coord: Arc<WriteCoordinator>,
    db_name: String,
    db_path: PathBuf,
    storage_cfg: StorageConfig,
    rx: Receiver<WorkerCmd>,
    inflight: Arc<AtomicUsize>,
) {
    let Ok(mut conn) = open_writer_conn(&db_name, &db_path, storage_cfg) else {
        return;
    };

    while let Ok(first) = rx.recv() {
        let mut batch: Vec<WriteRequest> = Vec::with_capacity(128);
        let mut shutdown_ack: Option<SyncSender<()>> = None;

        match first {
            WorkerCmd::Exec(req) => batch.push(req),
            WorkerCmd::Shutdown(ack) => {
                shutdown_ack = Some(ack);
            }
        }

        if shutdown_ack.is_none() {
            // Drain immediately queued requests first.
            while batch.len() < 128 {
                match rx.try_recv() {
                    Ok(WorkerCmd::Exec(req)) => batch.push(req),
                    Ok(WorkerCmd::Shutdown(ack)) => {
                        shutdown_ack = Some(ack);
                        break;
                    }
                    Err(_) => break,
                }
            }
            // Adaptive group commit: only wait for sibling writers when multiple writers are active.
            let win_us = coord.window_us();
            if shutdown_ack.is_none()
                && win_us > 0
                && batch.len() < 128
                && (inflight.load(Ordering::Relaxed) > 1 || batch.len() > 1)
            {
                let deadline = Instant::now() + Duration::from_micros(win_us);
                while batch.len() < 128 {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    match rx.recv_timeout(deadline - now) {
                        Ok(WorkerCmd::Exec(req)) => batch.push(req),
                        Ok(WorkerCmd::Shutdown(ack)) => {
                            shutdown_ack = Some(ack);
                            break;
                        }
                        Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            }
        }

        if !batch.is_empty() {
            execute_group_commit_batch(&mut conn, batch, &coord);
        }

        if let Some(ack) = shutdown_ack {
            let _ = conn.close();
            let _ = ack.send(());
            break;
        }
    }
}

type WriteResult = Result<(usize, i64), rusqlite::Error>;

fn execute_group_commit_batch(
    conn: &mut Connection,
    batch: Vec<WriteRequest>,
    coord: &WriteCoordinator,
) {
    let n_ops = batch.len() as u64;
    if let Err(e) = conn.execute_batch("BEGIN IMMEDIATE;") {
        let msg = e.to_string();
        for req in batch {
            let _ = req.reply.send(Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some(msg.clone()),
            )));
        }
        return;
    }

    let mut outcomes: Vec<(SyncSender<WriteResult>, WriteResult)> = Vec::with_capacity(batch.len());

    for (i, req) in batch.into_iter().enumerate() {
        let sp_name = format!("gc_{i}");
        if let Err(e) = conn.execute_batch(&format!("SAVEPOINT {sp_name};")) {
            outcomes.push((req.reply, Err(e)));
            continue;
        }
        let exec_res = conn
            .prepare_cached(&req.sql)
            .and_then(|mut stmt| stmt.execute(rusqlite::params_from_iter(req.params.iter())))
            .map(|affected| (affected, conn.last_insert_rowid()));
        match exec_res {
            Ok(val) => {
                let _ = conn.execute_batch(&format!("RELEASE {sp_name};"));
                outcomes.push((req.reply, Ok(val)));
            }
            Err(err) => {
                let _ = conn.execute_batch(&format!("ROLLBACK TO {sp_name}; RELEASE {sp_name};"));
                outcomes.push((req.reply, Err(err)));
            }
        }
    }

    match conn.execute_batch("COMMIT;") {
        Ok(()) => {
            coord.batches_committed.fetch_add(1, Ordering::Release);
            coord.ops_committed.fetch_add(n_ops, Ordering::Release);
            for (reply, res) in outcomes {
                let _ = reply.send(res);
            }
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK;");
            let msg = e.to_string();
            for (reply, res) in outcomes {
                let _ = match res {
                    Err(orig) => reply.send(Err(orig)),
                    Ok(_) => reply.send(Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                        Some(msg.clone()),
                    ))),
                };
            }
        }
    }
}
