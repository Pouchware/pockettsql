pub mod replication;

use std::cell::Cell;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use pockettsql_catalog::{
    FileIoPolicy, Instance, LinkedServerClient, LinkedServerConfig, ReplicationHook, StorageConfig,
};
use pockettsql_engine::Engine;
pub use replication::{ClusterConfig, ClusterNode, ClusterRole};
use pockettsql_tds::{
    ConnectionLimits, DEFAULT_MAX_TDS_MESSAGE_BYTES, FedAuthConfig, LoginRateLimiter, TlsPolicy,
    client::tds_query_plain, generate_self_signed_tls_config, handle_connection_with_limits,
    load_tls_config_from_pem,
};
use pockettsql_types::{ResultSet, SqlError, SqlServerVersion};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};
use tracing::{error, info, warn};

/// Stack size for each I/O shard OS thread and its bounded blocking pool (8 MiB,
/// down from 64 MiB — keeps huge headroom over 2 MiB debug stacks while cutting
/// multi-shard virtual address reservations from >1 GiB to ~160 MiB).
const IO_SHARD_STACK_SIZE: usize = 8 << 20;

/// Cap each shard's `current_thread` Tokio blocking pool (default is 512) so 8 shards
/// do not accumulate dozens of idle blocking threads and mimalloc thread heaps.
const IO_SHARD_MAX_BLOCKING_THREADS: usize = 4;

/// Idle interval before an I/O shard with open connections returns burst pages to the OS.
const IO_SHARD_IDLE_COLLECT_INTERVAL: Duration = Duration::from_secs(2);

static ALLOCATOR_COLLECT_HOOK: OnceLock<fn(bool)> = OnceLock::new();

/// Register an allocator page-collection callback (such as mimalloc's `mi_collect`)
/// invoked when I/O shards transition to idle or exit. Kept as a hook so library
/// consumers and tests using a custom `#[global_allocator]` do not force-link
/// `mimalloc` (`MI_MALLOC_OVERRIDE`).
pub fn register_allocator_collect(hook: fn(bool)) {
    let _ = ALLOCATOR_COLLECT_HOOK.set(hook);
}

#[inline]
fn collect_allocator_idle(force: bool) {
    if let Some(hook) = ALLOCATOR_COLLECT_HOOK.get() {
        hook(force);
    }
}

#[derive(Clone)]
enum TlsProvider {
    Eager(Arc<rustls::ServerConfig>),
    LazySelfSigned(Arc<OnceLock<Arc<rustls::ServerConfig>>>),
}

async fn resolve_tls_config(
    provider: &TlsProvider,
    stream: &TcpStream,
    handshake_timeout: Duration,
) -> std::io::Result<Option<Arc<rustls::ServerConfig>>> {
    match provider {
        TlsProvider::Eager(cfg) => Ok(Some(Arc::clone(cfg))),
        TlsProvider::LazySelfSigned(cell) => {
            if let Some(cfg) = cell.get() {
                return Ok(Some(Arc::clone(cfg)));
            }
            // Peek the initial bytes so plain TDS connections under `TlsPolicy::Optional`
            // never pay for self-signed certificate generation (`rcgen`).
            let mut peek_buf = [0u8; 512];
            let n = match tokio::time::timeout(handshake_timeout, stream.peek(&mut peek_buf)).await
            {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "TDS handshake peek timed out",
                    ));
                }
            };
            if n == 0 {
                return Ok(None);
            }
            let needs_tls = if peek_buf[0] == 0x16 {
                // TDS 8.0 direct TLS ClientHello
                true
            } else if peek_buf[0] == 0x12 {
                // TDS 7.4 PRELOGIN packet
                if n >= 8 {
                    let pkt_len = u16::from_be_bytes([peek_buf[2], peek_buf[3]]) as usize;
                    let is_eom = (peek_buf[1] & 0x01) != 0;
                    if is_eom && pkt_len >= 8 && n >= pkt_len {
                        let req = pockettsql_tds::prelogin::parse_prelogin(&peek_buf[8..pkt_len]);
                        !matches!(
                            req.encryption,
                            pockettsql_tds::prelogin::ENCRYPT_OFF
                                | pockettsql_tds::prelogin::ENCRYPT_NOT_SUP
                        )
                    } else {
                        // Fragmented or multi-packet PRELOGIN: generate cert conservatively.
                        true
                    }
                } else {
                    true
                }
            } else {
                // Malformed/unknown initial byte: let `handle_connection_with_limits` reject it.
                false
            };
            if !needs_tls {
                return Ok(None);
            }
            if let Some(cfg) = cell.get() {
                return Ok(Some(Arc::clone(cfg)));
            }
            let generated = generate_self_signed_tls_config()?;
            let cfg = cell.get_or_init(|| generated);
            Ok(Some(Arc::clone(cfg)))
        }
    }
}

/// Cheap lock-free snapshot of database write/query activity used to skip
/// background `spawn_blocking` WAL checkpoints when the server is idle.
fn wal_activity_fingerprint(
    eng: &Engine,
    inst: &Instance,
    cluster: Option<&ClusterNode>,
) -> (u64, u64, u64, u64, u64, u64) {
    let m = eng.metrics();
    (
        m.total_queries_count(),
        m.group_commit_ops.load(Ordering::Relaxed),
        m.bulk_rows_inserted.load(Ordering::Relaxed),
        m.total_connections.load(Ordering::Relaxed),
        inst.db_catalog_version_relaxed(),
        cluster.map_or(0, |c| c.commit_index()),
    )
}

/// RAII guard for per-shard active connection count; reclaims burst pages via
/// `mi_collect(false)` and wakes the shard loop to disarm its idle timer when
/// the last connection on the shard disconnects.
struct ShardConnGuard {
    active_conns: Rc<Cell<usize>>,
    idle_notify: Rc<Notify>,
}

impl ShardConnGuard {
    fn new(active_conns: Rc<Cell<usize>>, idle_notify: Rc<Notify>) -> Self {
        active_conns.set(active_conns.get().saturating_add(1));
        Self {
            active_conns,
            idle_notify,
        }
    }
}

impl Drop for ShardConnGuard {
    fn drop(&mut self) {
        let remaining = self.active_conns.get().saturating_sub(1);
        self.active_conns.set(remaining);
        if remaining == 0 {
            collect_allocator_idle(false);
            self.idle_notify.notify_one();
        }
    }
}

struct TdsLinkedServerClient;

impl LinkedServerClient for TdsLinkedServerClient {
    fn execute_query(&self, cfg: &LinkedServerConfig, sql: &str) -> Result<ResultSet, SqlError> {
        let ds = cfg.data_source.clone();
        let user = cfg.rmt_user.clone().unwrap_or_else(|| "sa".to_string());
        let pw = cfg.rmt_password.clone().unwrap_or_default();
        let db = cfg.catalog.clone().unwrap_or_else(|| "master".to_string());
        let q = sql.to_string();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| SqlError::internal(format!("Failed creating TDS client runtime: {e}")))?;
            rt.block_on(tds_query_plain(&ds, &user, &pw, &db, &q))
        })
        .join()
        .map_err(|_| SqlError::internal("Linked server client thread panicked."))?
    }
}

#[derive(Default)]
pub enum ServerStorage {
    #[default]
    Memory,
    Directory(PathBuf),
}

pub struct ServerOptions {
    pub addr: SocketAddr,
    pub storage: ServerStorage,
    pub health_port: Option<u16>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub sa_password: Option<String>,
    pub sql_version: SqlServerVersion,
    pub tls_policy: TlsPolicy,
    pub max_connections: Option<usize>,
    pub max_message_bytes: usize,
    pub handshake_timeout: Duration,
    pub idle_timeout: Option<Duration>,
    pub query_timeout: Option<Duration>,
    pub max_login_failures_per_min: Option<u32>,
    pub storage_config: StorageConfig,
    pub file_io_policy: FileIoPolicy,
    pub wal_checkpoint_interval: Option<Duration>,
    pub shutdown_timeout: Duration,
    pub slow_query_threshold_ms: u64,
    pub work_mem_bytes: usize,
    pub wal_archive_dir: Option<PathBuf>,
    pub cluster: Option<ClusterConfig>,
    pub tde_master_key: Option<String>,
    pub fedauth: Option<FedAuthConfig>,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            storage: ServerStorage::Memory,
            health_port: None,
            tls_cert: None,
            tls_key: None,
            sa_password: None,
            sql_version: SqlServerVersion::default(),
            tls_policy: TlsPolicy::Optional,
            max_connections: Some(1024),
            max_message_bytes: DEFAULT_MAX_TDS_MESSAGE_BYTES,
            handshake_timeout: Duration::from_secs(15),
            idle_timeout: None,
            query_timeout: None,
            max_login_failures_per_min: None,
            storage_config: StorageConfig::default(),
            file_io_policy: FileIoPolicy::default(),
            wal_checkpoint_interval: None,
            shutdown_timeout: Duration::from_secs(15),
            slow_query_threshold_ms: 500,
            work_mem_bytes: 64 * 1024 * 1024,
            wal_archive_dir: None,
            cluster: None,
            tde_master_key: None,
            fedauth: None,
        }
    }
}

pub async fn start_server(
    addr: SocketAddr,
    storage: ServerStorage,
) -> std::io::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let (tds_addr, _health, handle) = start_server_with_options(ServerOptions {
        addr,
        storage,
        ..Default::default()
    })
    .await?;
    Ok((tds_addr, handle))
}

pub async fn start_server_with_options(
    opts: ServerOptions,
) -> std::io::Result<(SocketAddr, Option<SocketAddr>, tokio::task::JoinHandle<()>)> {
    let (_tx, rx) = tokio::sync::watch::channel(false);
    start_server_with_shutdown(opts, rx).await
}

pub async fn start_server_with_shutdown(
    opts: ServerOptions,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<(SocketAddr, Option<SocketAddr>, tokio::task::JoinHandle<()>)> {
    let default_raft_dir = match &opts.storage {
        ServerStorage::Directory(dir) => Some(dir.join("_raft")),
        ServerStorage::Memory => None,
    };
    let instance = match opts.storage {
        ServerStorage::Memory => Instance::in_memory()
            .map_err(|e| std::io::Error::other(e.message))?,
        ServerStorage::Directory(dir) => Instance::open_dir(dir)
            .map_err(|e| std::io::Error::other(e.message))?,
    };
    instance.set_storage_config(opts.storage_config);
    instance.set_file_io_policy(opts.file_io_policy);
    instance.set_tde_master_key(opts.tde_master_key);
    instance.set_wal_archive_dir(opts.wal_archive_dir)
        .map_err(|e| std::io::Error::other(e.message))?;
    instance.set_sa_password(opts.sa_password);
    instance.set_sql_version(opts.sql_version);
    instance.set_linked_server_client(Some(Arc::new(TdsLinkedServerClient)));
    let cluster_node = if let Some(mut cluster_cfg) = opts.cluster {
        if cluster_cfg.state_dir.is_none() {
            cluster_cfg.state_dir = default_raft_dir;
        }
        let node = ClusterNode::start(cluster_cfg, Arc::clone(&instance), shutdown_rx.clone()).await?;
        let hook: Arc<dyn ReplicationHook> = Arc::clone(&node) as Arc<dyn ReplicationHook>;
        instance.set_replication_hook(Some(hook));
        Some(node)
    } else {
        None
    };
    let tls_provider = match (opts.tls_cert, opts.tls_key) {
        (Some(cert_p), Some(key_p)) => {
            let cert = std::fs::read_to_string(cert_p)?;
            let key = std::fs::read_to_string(key_p)?;
            TlsProvider::Eager(load_tls_config_from_pem(&cert, &key)?)
        }
        _ if opts.tls_policy == TlsPolicy::Optional => {
            TlsProvider::LazySelfSigned(Arc::new(OnceLock::new()))
        }
        _ => TlsProvider::Eager(generate_self_signed_tls_config()?),
    };
    let engine = Engine::new(Arc::clone(&instance));
    engine
        .metrics()
        .slow_query_threshold_ms
        .store(opts.slow_query_threshold_ms, Ordering::Relaxed);
    engine.set_work_mem_bytes(opts.work_mem_bytes);
    let agent_guard = engine.spawn_agent_scheduler();
    let listener = TcpListener::bind(opts.addr).await?;
    let local_addr = listener.local_addr()?;
    info!(%local_addr, sql_version = ?opts.sql_version, tls_policy = ?opts.tls_policy, "pockettsql TDS server listening");

    let shutting_down = Arc::new(AtomicBool::new(false));
    let conn_sem = opts
        .max_connections
        .filter(|&n| n > 0)
        .map(|n| Arc::new(Semaphore::new(n)));
    let rate_limiter = opts
        .max_login_failures_per_min
        .filter(|&n| n > 0)
        .map(|n| Arc::new(LoginRateLimiter::new(n)));

    let checkpoint_task = opts.wal_checkpoint_interval.filter(|d| !d.is_zero()).map(|interval| {
        let cp_inst = Arc::clone(&instance);
        let cp_eng = Arc::clone(&engine);
        let cp_stop = Arc::clone(&shutting_down);
        let cp_cluster = cluster_node.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await;
            let mut last_epochs: std::collections::HashMap<String, u64> =
                std::collections::HashMap::new();
            let mut last_fp =
                wal_activity_fingerprint(&cp_eng, &cp_inst, cp_cluster.as_deref());
            loop {
                ticker.tick().await;
                if cp_stop.load(Ordering::Relaxed) {
                    break;
                }
                let cur_fp = wal_activity_fingerprint(&cp_eng, &cp_inst, cp_cluster.as_deref());
                if cur_fp == last_fp
                    && cp_eng.metrics().active_connections.load(Ordering::Relaxed) == 0
                {
                    continue;
                }
                last_fp = cur_fp;
                let inst = Arc::clone(&cp_inst);
                let eng = Arc::clone(&cp_eng);
                let mut epochs = std::mem::take(&mut last_epochs);
                if let Ok(updated) = tokio::task::spawn_blocking(move || {
                    // Use non-blocking PASSIVE checkpoint while serving live traffic;
                    // destructive `checkpoint_all_dbs()` (shutdown_all + TRUNCATE) runs
                    // only on graceful server shutdown after active connections drain.
                    let count = inst.passive_checkpoint_dirty_dbs(&mut epochs);
                    if count > 0 {
                        eng.metrics()
                            .wal_checkpoints
                            .fetch_add(count as u64, Ordering::Relaxed);
                    }
                    epochs
                })
                .await
                {
                    last_epochs = updated;
                }
            }
        })
    });

    let mut health_addr = None;
    let health_task = if let Some(hp) = opts.health_port {
        let h_listener = TcpListener::bind(SocketAddr::new(opts.addr.ip(), hp)).await?;
        let bound_h = h_listener.local_addr()?;
        health_addr = Some(bound_h);
        info!(%bound_h, "pockettsql HTTP health/metrics endpoint listening");
        let h_inst = Arc::clone(&instance);
        let h_eng = Arc::clone(&engine);
        let h_down = Arc::clone(&shutting_down);
        let h_max_conns = opts.max_connections;
        let h_cluster = cluster_node.clone();
        Some(tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = h_listener.accept().await else {
                    break;
                };
                let inst = Arc::clone(&h_inst);
                let eng = Arc::clone(&h_eng);
                let down = Arc::clone(&h_down);
                let c_node = h_cluster.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let dbs: Vec<String> = inst
                        .list_databases()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(_, n, ..)| n)
                        .collect();
                    let (status_line, content_type, body) = if first_line.starts_with("GET /metrics") {
                        let mut prom = eng
                            .metrics()
                            .render_prometheus(dbs.len(), inst.total_disk_bytes());
                        if let Some(cn) = &c_node {
                            prom.push_str(&format!(
                                "# TYPE pockettsql_cluster_is_leader gauge\npockettsql_cluster_is_leader {}\n\
                                 # TYPE pockettsql_cluster_term counter\npockettsql_cluster_term {}\n\
                                 # TYPE pockettsql_cluster_leader_id gauge\npockettsql_cluster_leader_id {}\n\
                                 # TYPE pockettsql_cluster_commit_index counter\npockettsql_cluster_commit_index {}\n",
                                if cn.is_leader() { 1 } else { 0 },
                                cn.current_term(),
                                cn.leader_id().unwrap_or(0),
                                cn.commit_index(),
                            ));
                        }
                        ("HTTP/1.1 200 OK", "text/plain; version=0.0.4; charset=utf-8", prom)
                    } else if first_line.starts_with("GET /readyz") {
                        let ready = !down.load(Ordering::Relaxed);
                        let status = if ready {
                            "HTTP/1.1 200 OK"
                        } else {
                            "HTTP/1.1 503 Service Unavailable"
                        };
                        let json = serde_json::json!({ "ready": ready }).to_string();
                        (status, "application/json", json)
                    } else if first_line.contains("/cluster/compact") {
                        let json = if let Some(cn) = &c_node {
                            match tokio::task::block_in_place(|| cn.compact_to_snapshot()) {
                                Ok(idx) => serde_json::json!({ "ok": true, "snapshot_index": idx }).to_string(),
                                Err(e) => serde_json::json!({ "ok": false, "error": e.message }).to_string(),
                            }
                        } else {
                            serde_json::json!({ "ok": false, "error": "clustering disabled" }).to_string()
                        };
                        ("HTTP/1.1 200 OK", "application/json", json)
                    } else {
                        let m = eng.metrics();
                        let json = serde_json::json!({
                            "status": if down.load(Ordering::Relaxed) { "draining" } else { "ok" },
                            "version": env!("CARGO_PKG_VERSION"),
                            "sql_version": inst.sql_version().product_version(),
                            "uptime_seconds": m.started_at.elapsed().as_secs(),
                            "databases": dbs,
                            "active_connections": m.active_connections.load(Ordering::Relaxed),
                            "max_connections": h_max_conns,
                            "total_queries": m.total_queries_count(),
                            "total_errors": m.total_errors.load(Ordering::Relaxed),
                            "cluster_is_leader": c_node.as_ref().map(|c| c.is_leader()),
                            "cluster_term": c_node.as_ref().map(|c| c.current_term()),
                            "cluster_leader_id": c_node.as_ref().and_then(|c| c.leader_id()),
                            "cluster_commit_index": c_node.as_ref().map(|c| c.commit_index()),
                            "cluster_snapshot_index": c_node.as_ref().map(|c| c.snapshot_index()),
                        })
                        .to_string();
                        ("HTTP/1.1 200 OK", "application/json", json)
                    };
                    let resp = format!(
                        "{status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        }))
    } else {
        None
    };

    let base_limits = ConnectionLimits {
        tls_policy: opts.tls_policy,
        max_message_bytes: opts.max_message_bytes,
        handshake_timeout: opts.handshake_timeout,
        idle_timeout: opts.idle_timeout,
        query_timeout: opts.query_timeout,
        login_rate_limiter: rate_limiter,
        peer_ip: None,
        fedauth: opts.fedauth.map(Arc::new),
    };
    let shutdown_timeout = opts.shutdown_timeout;

    // Thread-per-core sharded I/O worker pool: each worker owns an independent
    // `current_thread` Tokio reactor (kqueue/epoll/IOCP) so connections stay pinned
    // to a single core with zero reactor lock contention or work-stealing bounce.
    type ShardJob = (
        std::net::TcpStream,
        SocketAddr,
        Option<tokio::sync::OwnedSemaphorePermit>,
        ConnectionLimits,
    );
    let num_shards = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8);
    let mut shard_txs: Vec<Option<tokio::sync::mpsc::UnboundedSender<ShardJob>>> =
        vec![None; num_shards];
    let mut shard_threads: Vec<std::thread::JoinHandle<()>> = Vec::with_capacity(num_shards);
    let shard_eng_base = Arc::clone(&engine);
    let shard_tls_base = tls_provider;
    let mmap_wake = Arc::new(Notify::new());
    let mp_shutdown_rx = shutdown_rx.clone();
    let mp_cluster = cluster_node.clone();

    let handle = tokio::spawn(async move {
        let _keep_agent = agent_guard;
        let _keep_health = health_task;
        let _keep_checkpoint = checkpoint_task;
        let _keep_mmap_promote = if instance.is_directory_mode() {
            let mp_inst = Arc::clone(&instance);
            let mp_eng = Arc::clone(&engine);
            let mp_stop = Arc::clone(&shutting_down);
            let mp_wake = Arc::clone(&mmap_wake);
            let mut mp_shutdown = mp_shutdown_rx;
            Some(tokio::spawn(async move {
                let mut last_epochs: std::collections::HashMap<String, u64> =
                    std::collections::HashMap::new();
                let mut last_fp =
                    wal_activity_fingerprint(&mp_eng, &mp_inst, mp_cluster.as_deref());
                // Start parked until a client connects (or a cluster node advances), so an
                // idle server neither wakes 10x/sec nor spawns a Tokio blocking thread.
                let mut idle_ticks: u8 = 2;
                loop {
                    if mp_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if idle_ticks >= 2
                        && mp_eng.metrics().active_connections.load(Ordering::Relaxed) == 0
                        && wal_activity_fingerprint(&mp_eng, &mp_inst, mp_cluster.as_deref())
                            == last_fp
                    {
                        if mp_cluster.is_some() {
                            tokio::select! {
                                _ = mp_wake.notified() => {}
                                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                                _ = mp_shutdown.changed() => {
                                    if *mp_shutdown.borrow() {
                                        break;
                                    }
                                }
                            }
                        } else {
                            tokio::select! {
                                _ = mp_wake.notified() => {}
                                _ = mp_shutdown.changed() => {
                                    if *mp_shutdown.borrow() {
                                        break;
                                    }
                                }
                            }
                        }
                        if mp_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        idle_ticks = 0;
                    }

                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                        _ = mp_shutdown.changed() => {
                            if *mp_shutdown.borrow() {
                                break;
                            }
                        }
                    }
                    if mp_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let cur_fp =
                        wal_activity_fingerprint(&mp_eng, &mp_inst, mp_cluster.as_deref());
                    if cur_fp == last_fp {
                        idle_ticks = idle_ticks.saturating_add(1);
                        continue;
                    }
                    last_fp = cur_fp;
                    idle_ticks = 0;
                    let inst = Arc::clone(&mp_inst);
                    let mut epochs = std::mem::take(&mut last_epochs);
                    if let Ok(updated) = tokio::task::spawn_blocking(move || {
                        let _ = inst.passive_checkpoint_dirty_dbs(&mut epochs);
                        epochs
                    })
                    .await
                    {
                        last_epochs = updated;
                    }
                }
            }))
        } else {
            None
        };
        let mut next_shard = 0usize;
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        info!("pockettsql TDS server shutting down gracefully");
                        shutting_down.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, peer)) => {
                            mmap_wake.notify_one();
                            let permit = match &conn_sem {
                                Some(sem) => match Arc::clone(sem).try_acquire_owned() {
                                    Ok(p) => Some(p),
                                    Err(_) => {
                                        engine
                                            .metrics()
                                            .rejected_connections
                                            .fetch_add(1, Ordering::Relaxed);
                                        warn!(%peer, "Connection rejected: max_connections reached");
                                        drop(stream);
                                        continue;
                                    }
                                },
                                None => None,
                            };
                            let mut conn_limits = base_limits.clone();
                            conn_limits.peer_ip = Some(peer.ip());
                            if let Ok(std_stream) = stream.into_std() {
                                let idx = next_shard % shard_txs.len();
                                next_shard = next_shard.wrapping_add(1);
                                let tx = shard_txs[idx].get_or_insert_with(|| {
                                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ShardJob>();
                                    let shard_eng = Arc::clone(&shard_eng_base);
                                    let shard_tls = shard_tls_base.clone();
                                    if let Ok(jh) = std::thread::Builder::new()
                                        .name(format!("pockettsql-io-{idx}"))
                                        .stack_size(IO_SHARD_STACK_SIZE)
                                        .spawn(move || {
                                            pockettsql_tds::set_dedicated_io_shard(true);
                                            pockettsql_engine::set_shard_conn_pool_enabled(true);
                                            let rt = tokio::runtime::Builder::new_current_thread()
                                                .thread_stack_size(IO_SHARD_STACK_SIZE)
                                                .max_blocking_threads(IO_SHARD_MAX_BLOCKING_THREADS)
                                                .enable_all()
                                                .build()
                                                .expect("build pockettsql I/O shard runtime");
                                            let local = tokio::task::LocalSet::new();
                                            rt.block_on(local.run_until(async move {
                                                let active_conns = Rc::new(Cell::new(0usize));
                                                let idle_notify = Rc::new(Notify::new());
                                                let mut last_queries =
                                                    shard_eng.metrics().total_queries_count();
                                                let mut had_activity = false;

                                                let spawn_conn = |job: ShardJob,
                                                                  active_conns: &Rc<Cell<usize>>,
                                                                  idle_notify: &Rc<Notify>| {
                                                    let (std_stream, peer, permit, conn_limits) = job;
                                                    let _ = std_stream.set_nonblocking(true);
                                                    let Ok(stream) = TcpStream::from_std(std_stream) else {
                                                        drop(permit);
                                                        return;
                                                    };
                                                    let eng = Arc::clone(&shard_eng);
                                                    let tls_provider = shard_tls.clone();
                                                    let guard = ShardConnGuard::new(
                                                        Rc::clone(active_conns),
                                                        Rc::clone(idle_notify),
                                                    );
                                                    tokio::task::spawn_local(async move {
                                                        let _permit = permit;
                                                        let _guard = guard;
                                                        let tls = match resolve_tls_config(
                                                            &tls_provider,
                                                            &stream,
                                                            conn_limits.handshake_timeout,
                                                        )
                                                        .await
                                                        {
                                                            Ok(cfg) => cfg,
                                                            Err(e) => {
                                                                if !matches!(
                                                                    e.kind(),
                                                                    std::io::ErrorKind::UnexpectedEof
                                                                        | std::io::ErrorKind::ConnectionReset
                                                                        | std::io::ErrorKind::TimedOut
                                                                ) {
                                                                    error!(%peer, error = %e, "TLS config error");
                                                                }
                                                                return;
                                                            }
                                                        };
                                                        if let Err(e) = handle_connection_with_limits(
                                                            stream,
                                                            eng,
                                                            tls,
                                                            conn_limits,
                                                        )
                                                        .await
                                                            && e.kind() != std::io::ErrorKind::UnexpectedEof
                                                            && e.kind() != std::io::ErrorKind::ConnectionReset
                                                        {
                                                            error!(%peer, error = %e, "Connection error");
                                                        }
                                                    });
                                                };

                                                loop {
                                                    if active_conns.get() == 0 {
                                                        let Some(job) = rx.recv().await else {
                                                            break;
                                                        };
                                                        had_activity = true;
                                                        last_queries = shard_eng
                                                            .metrics()
                                                            .total_queries_count();
                                                        spawn_conn(job, &active_conns, &idle_notify);
                                                    } else {
                                                        tokio::select! {
                                                            job = rx.recv() => {
                                                                let Some(job) = job else {
                                                                    break;
                                                                };
                                                                had_activity = true;
                                                                last_queries = shard_eng
                                                                    .metrics()
                                                                    .total_queries_count();
                                                                spawn_conn(job, &active_conns, &idle_notify);
                                                            }
                                                            _ = idle_notify.notified() => {
                                                                // Re-evaluate `active_conns == 0` so we
                                                                // disarm the idle timer when idle.
                                                                had_activity = false;
                                                            }
                                                            _ = tokio::time::sleep(IO_SHARD_IDLE_COLLECT_INTERVAL) => {
                                                                let cur_q = shard_eng
                                                                    .metrics()
                                                                    .total_queries_count();
                                                                if cur_q != last_queries {
                                                                    last_queries = cur_q;
                                                                    had_activity = true;
                                                                } else if had_activity {
                                                                    collect_allocator_idle(false);
                                                                    had_activity = false;
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }));
                                            pockettsql_engine::clear_shard_conn_pool();
                                            collect_allocator_idle(true);
                                        })
                                    {
                                        shard_threads.push(jh);
                                    }
                                    tx
                                });
                                let _ = tx.send((
                                    std_stream,
                                    peer,
                                    permit,
                                    conn_limits,
                                ));
                            }
                        }
                        Err(e) => {
                            error!(error = %e, "Accept failed");
                            break;
                        }
                    }
                }
            }
        }

        // Wait up to shutdown_timeout for active connections to finish draining.
        let deadline = tokio::time::Instant::now() + shutdown_timeout;
        while engine.metrics().active_connections.load(Ordering::Relaxed) > 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        drop(shard_txs);
        let _ = tokio::task::spawn_blocking(move || {
            for jh in shard_threads {
                let _ = jh.join();
            }
        })
        .await;
        let cp_inst = Arc::clone(&instance);
        match tokio::task::spawn_blocking(move || cp_inst.checkpoint_report()).await {
            Ok((_, failures)) => {
                for error in failures {
                    warn!(%error, "Shutdown checkpoint incomplete");
                }
            }
            Err(error) => warn!(%error, "Shutdown checkpoint task failed"),
        }
    });

    Ok((local_addr, health_addr, handle))
}

pub async fn run_healthcheck_probe(url: &str) -> std::io::Result<()> {
    let trimmed = url.strip_prefix("http://").unwrap_or(url);
    let (host_port, path) = match trimmed.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (trimmed, "/healthz".to_string()),
    };
    let mut stream = tokio::time::timeout(
        Duration::from_secs(3),
        TcpStream::connect(host_port),
    )
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "Healthcheck connect timeout"))??;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await?;
    let mut buf = vec![0u8; 2048];
    let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "Healthcheck read timeout"))??;
    let resp = String::from_utf8_lossy(&buf[..n]);
    let status_line = resp.lines().next().unwrap_or("");
    if status_line.contains(" 200 ") {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "Unhealthy HTTP response: {status_line}"
        )))
    }
}
