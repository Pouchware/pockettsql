use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pockettsql_catalog::{Instance, ReplicationHook};
use pockettsql_engine::Engine;
use pockettsql_types::SqlError;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

#[derive(Debug, Clone)]
pub struct ClusterConfig {
    pub node_id: u64,
    pub listen_addr: SocketAddr,
    pub peers: Vec<(u64, SocketAddr)>,
    pub state_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterRole {
    Follower,
    Candidate,
    Leader,
}

#[derive(Debug, Clone)]
struct LogEntry {
    term: u64,
    index: u64,
    db: String,
    sql: String,
    applied_locally: bool,
}

struct RaftState {
    current_term: u64,
    voted_for: Option<u64>,
    role: ClusterRole,
    leader_id: Option<u64>,
    log: Vec<LogEntry>,
    commit_index: u64,
    last_applied: u64,
    applying: bool,
    follower_attempt: Option<[u8; 16]>,
    snapshot_index: u64,
    snapshot_term: u64,
    snapshot_blobs: Vec<(String, Vec<u8>)>,
    last_heartbeat: Instant,
    next_index: HashMap<u64, u64>,
    match_index: HashMap<u64, u64>,
}

impl RaftState {
    fn new() -> Self {
        Self {
            current_term: 0,
            voted_for: None,
            role: ClusterRole::Follower,
            leader_id: None,
            log: Vec::new(),
            commit_index: 0,
            last_applied: 0,
            applying: false,
            follower_attempt: None,
            snapshot_index: 0,
            snapshot_term: 0,
            snapshot_blobs: Vec::new(),
            last_heartbeat: Instant::now(),
            next_index: HashMap::new(),
            match_index: HashMap::new(),
        }
    }

    // Validate the entire transmitted prefix before modifying the local suffix.
    // A heartbeat establishes agreement only through prev_log_index.
    fn append_prefix(&mut self, msg: &Value) -> Option<(u64, bool)> {
        let prev = msg.get("prev_log_index")?.as_u64()?;
        let mut prior_term = msg.get("prev_log_term")?.as_u64()?;
        let leader_commit = msg.get("leader_commit")?.as_u64()?;
        if prev > self.last_log_index()
            || (prev >= self.snapshot_index && self.entry_term(prev) != prior_term)
        {
            return None;
        }
        let mut matched = prev;
        let mut replacement = None;
        let mut suffix = Vec::new();
        for item in msg.get("entries")?.as_array()? {
            let index = item.get("index")?.as_u64()?;
            let term = item.get("term")?.as_u64()?;
            let db = item.get("db")?.as_str()?;
            let sql = item.get("sql")?.as_str()?;
            if index != matched.checked_add(1)?
                || term == 0
                || term < prior_term
                || term > self.current_term
                || db.trim().is_empty()
                || sql.trim().is_empty()
            {
                return None;
            }
            matched = index;
            prior_term = term;
            if index < self.snapshot_index {
                continue;
            }
            if index == self.snapshot_index {
                if term != self.snapshot_term {
                    return None;
                }
                continue;
            }
            if replacement.is_none() {
                if let Some(old) = self.entry_at(index)
                    && old.term == term
                {
                    if old.db != db || old.sql != sql {
                        return None;
                    }
                    continue;
                }
                if index <= self.commit_index.max(self.last_applied) {
                    return None;
                }
                replacement = Some(usize::try_from(index - self.snapshot_index - 1).ok()?);
            }
            suffix.push(LogEntry {
                term,
                index,
                db: db.into(),
                sql: sql.into(),
                applied_locally: false,
            });
        }
        if matched < self.snapshot_index {
            return None;
        }
        if let Some(pos) = replacement {
            self.log.truncate(pos);
            self.log.extend(suffix);
        }
        let before = self.commit_index;
        self.commit_index = before.max(leader_commit.min(matched));
        Some((
            matched,
            replacement.is_some() || before != self.commit_index,
        ))
    }

    fn last_log_index(&self) -> u64 {
        self.log
            .last()
            .map(|e| e.index)
            .unwrap_or(self.snapshot_index)
    }

    fn last_log_term(&self) -> u64 {
        self.log
            .last()
            .map(|e| e.term)
            .unwrap_or(self.snapshot_term)
    }

    fn entry_at(&self, index: u64) -> Option<&LogEntry> {
        if index <= self.snapshot_index {
            None
        } else {
            self.log.get((index - self.snapshot_index - 1) as usize)
        }
    }

    fn entry_term(&self, index: u64) -> u64 {
        if index == 0 {
            0
        } else if index == self.snapshot_index {
            self.snapshot_term
        } else {
            self.entry_at(index).map(|e| e.term).unwrap_or(0)
        }
    }
}

struct RaftStore {
    conn: Mutex<Connection>,
}

fn read_counter(n: i64) -> rusqlite::Result<u64> {
    u64::try_from(n).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn store_counter(n: u64) -> rusqlite::Result<i64> {
    i64::try_from(n).map_err(|_| rusqlite::Error::InvalidQuery)
}

impl RaftStore {
    fn open(state_dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(state_dir)?;
        let db_path = state_dir.join("raft_state.db");
        let conn = Connection::open(&db_path).map_err(|e| std::io::Error::other(e.to_string()))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA busy_timeout = 10000;
             CREATE TABLE IF NOT EXISTS raft_meta (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 current_term INTEGER NOT NULL,
                 voted_for INTEGER NULL,
                 commit_index INTEGER NOT NULL,
                 last_applied INTEGER NOT NULL,
                 snapshot_index INTEGER NOT NULL,
                 snapshot_term INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS raft_pending (id INTEGER PRIMARY KEY CHECK(id=1));
             CREATE TABLE IF NOT EXISTS raft_follower_attempt (id INTEGER PRIMARY KEY CHECK(id=1), nonce BLOB NOT NULL);
             CREATE TABLE IF NOT EXISTS raft_log (
                 idx INTEGER PRIMARY KEY,
                 term INTEGER NOT NULL,
                 db TEXT NOT NULL,
                 sql TEXT NOT NULL,
                 applied_locally INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS raft_snapshots (
                 db_name TEXT PRIMARY KEY,
                 data BLOB NOT NULL
             );",
        )
        .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    #[cfg(test)]
    fn load(&self) -> std::io::Result<RaftState> {
        self.read_state(None).map_err(std::io::Error::other)
    }

    fn read_state(&self, engine: Option<&Engine>) -> rusqlite::Result<RaftState> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        let c = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let pending: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM raft_pending)", [], |r| {
            r.get(0)
        })?;
        let attempt: Option<[u8; 16]> = c
            .query_row(
                "SELECT nonce FROM raft_follower_attempt WHERE id=1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if pending != attempt.is_some() {
            // Leader votes, snapshot installs and legacy interrupted writes
            // have no follower receipt protocol. Never guess their outcome.
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut s = RaftState::new();
        let meta = c.query_row(
            "SELECT current_term, voted_for, commit_index, last_applied, snapshot_index, snapshot_term FROM raft_meta WHERE id=1",
            [], |r| Ok((read_counter(r.get(0)?)?, r.get::<_, Option<i64>>(1)?.map(read_counter).transpose()?,
                read_counter(r.get(2)?)?, read_counter(r.get(3)?)?, read_counter(r.get(4)?)?, read_counter(r.get(5)?)?)),
        ).optional()?;
        if let Some(values) = meta {
            (
                s.current_term,
                s.voted_for,
                s.commit_index,
                s.last_applied,
                s.snapshot_index,
                s.snapshot_term,
            ) = values;
        }
        s.log = c
            .prepare("SELECT idx, term, db, sql, applied_locally FROM raft_log ORDER BY idx")?
            .query_map([], |r| {
                Ok(LogEntry {
                    index: read_counter(r.get(0)?)?,
                    term: read_counter(r.get(1)?)?,
                    db: r.get(2)?,
                    sql: r.get(3)?,
                    applied_locally: match r.get::<_, i64>(4)? {
                        0 => false,
                        1 => true,
                        _ => return Err(rusqlite::Error::InvalidQuery),
                    },
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        s.snapshot_blobs = c
            .prepare("SELECT db_name, data FROM raft_snapshots ORDER BY db_name")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        if (meta.is_none() && (!s.log.is_empty() || !s.snapshot_blobs.is_empty()))
            || s.snapshot_index > s.commit_index
            || s.snapshot_index > s.last_applied
            || s.commit_index.max(s.last_applied) > s.last_log_index()
            || (s.snapshot_index == 0) != (s.snapshot_term == 0)
            || s.snapshot_term > s.current_term
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut previous = (s.snapshot_index, s.snapshot_term);
        for entry in &s.log {
            if entry.index != previous.0 + 1
                || entry.term == 0
                || entry.term < previous.1
                || entry.term > s.current_term
                || entry.db.is_empty()
                || entry.sql.is_empty()
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            previous = (entry.index, entry.term);
        }
        if let Some(nonce) = attempt {
            let engine = engine.ok_or(rusqlite::Error::InvalidQuery)?;
            if s.last_applied >= s.commit_index {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let entries = s
                .log
                .iter()
                .filter(|e| e.index > s.last_applied && e.index <= s.commit_index);
            let receipts = follower_receipts(nonce, entries);
            if receipts.is_empty() {
                return Err(rusqlite::Error::InvalidQuery);
            }
            for (index, receipt) in receipts {
                let entry = s.entry_at(index).ok_or(rusqlite::Error::InvalidQuery)?;
                engine
                    .open_session(&entry.db, "sa")
                    .and_then(|s| s.verify_follower_receipt(&receipt))
                    .map_err(|e| {
                        warn!(?e, index, "Interrupted follower apply requires recovery");
                        rusqlite::Error::InvalidQuery
                    })?;
            }
            // Data is already durable. Do not execute the SQL again.
            if c.execute(
                "UPDATE raft_meta SET last_applied=commit_index WHERE id=1",
                [],
            )? != 1
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            c.execute("DELETE FROM raft_pending", [])?;
            c.execute("DELETE FROM raft_follower_attempt", [])?;
            s.last_applied = s.commit_index;
        }
        c.commit()?;
        Ok(s)
    }

    fn save(&self, s: &RaftState, save_snapshots: bool) -> rusqlite::Result<()> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        let c = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            c.execute(
                "INSERT OR REPLACE INTO raft_meta (id, current_term, voted_for, commit_index, last_applied, snapshot_index, snapshot_term) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    store_counter(s.current_term)?,
                    s.voted_for.map(store_counter).transpose()?,
                    store_counter(s.commit_index)?,
                    store_counter(s.last_applied)?,
                    store_counter(s.snapshot_index)?,
                    store_counter(s.snapshot_term)?,
                ],
            )?;
            c.execute("DELETE FROM raft_follower_attempt", [])?;
            if let Some(nonce) = s.follower_attempt {
                if !s.applying {
                    return Err(rusqlite::Error::InvalidQuery);
                }
                c.execute("INSERT INTO raft_follower_attempt VALUES(1, ?1)", [nonce])?;
            }
            if s.applying {
                c.execute("INSERT OR IGNORE INTO raft_pending VALUES(1)", [])?;
            } else {
                c.execute("DELETE FROM raft_pending", [])?;
            }
            c.execute("DELETE FROM raft_log", [])?;
            {
                let mut ins = c.prepare_cached(
                    "INSERT INTO raft_log (idx, term, db, sql, applied_locally) VALUES (?1, ?2, ?3, ?4, ?5)",
                )?;
                for e in &s.log {
                    ins.execute(params![
                        store_counter(e.index)?,
                        store_counter(e.term)?,
                        e.db,
                        e.sql,
                        if e.applied_locally { 1i64 } else { 0i64 },
                    ])?;
                }
            }
            if save_snapshots {
                c.execute("DELETE FROM raft_snapshots", [])?;
                let mut ins_snap =
                    c.prepare_cached("INSERT INTO raft_snapshots (db_name, data) VALUES (?1, ?2)")?;
                for (db, data) in &s.snapshot_blobs {
                    ins_snap.execute(params![db, data])?;
                }
            }
        }
        c.commit()
    }
}

// Entries run serially. A receipt on the last write to each database
// witnesses its entire prefix. Bind it to this attempt and the exact log.
fn follower_receipts<'a>(
    nonce: [u8; 16],
    entries: impl Iterator<Item = &'a LogEntry>,
) -> HashMap<u64, [u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    digest.update(nonce);
    let mut last = HashMap::new();
    for e in entries {
        digest.update(e.index.to_le_bytes());
        digest.update(e.term.to_le_bytes());
        digest.update([u8::from(e.applied_locally)]);
        for text in [&e.db, &e.sql] {
            digest.update((text.len() as u128).to_le_bytes());
            digest.update(text.as_bytes());
        }
        if !e.applied_locally {
            last.insert(e.db.to_ascii_lowercase(), e.index);
        }
    }
    last.into_values()
        .map(|index| {
            (
                index,
                digest
                    .clone()
                    .chain_update(index.to_le_bytes())
                    .finalize()
                    .into(),
            )
        })
        .collect()
}

fn apply_entry(
    engine: &Engine,
    entry: LogEntry,
    receipt: Option<[u8; 32]>,
) -> Result<bool, SqlError> {
    let mut session = engine.open_session(&entry.db, "sa")?;
    session.set_replay_mode(true);
    session.apply_follower_unit(&entry.sql, receipt)
}

struct ReplicateRequest {
    db: String,
    sql: String,
    pending: bool,
    reply: oneshot::Sender<Result<u64, SqlError>>,
}

pub struct ClusterNode {
    node_id: u64,
    listen_addr: SocketAddr,
    total_nodes: usize,
    is_leader_flag: Arc<AtomicBool>,
    term_atomic: AtomicU64,
    leader_atomic: AtomicU64,
    commit_atomic: AtomicU64,
    snapshot_atomic: AtomicU64,
    state: Arc<Mutex<RaftState>>,
    store: Option<RaftStore>,
    failed: AtomicBool,
    inbound: tokio::sync::Mutex<()>,
    apply_engine: Arc<Engine>,
    instance: Arc<Instance>,
    rep_tx: mpsc::UnboundedSender<ReplicateRequest>,
}

impl ClusterNode {
    pub async fn start(
        cfg: ClusterConfig,
        instance: Arc<Instance>,
        shutdown_rx: watch::Receiver<bool>,
    ) -> std::io::Result<Arc<Self>> {
        let listener = TcpListener::bind(cfg.listen_addr).await?;
        let bound_addr = listener.local_addr()?;
        let total_nodes = cfg.peers.len() + 1;

        let apply_engine = Engine::new(Arc::clone(&instance));
        let mut initial = RaftState::new();
        let store = match &cfg.state_dir {
            Some(dir) => {
                let st = RaftStore::open(dir)?;
                initial = st.read_state(Some(&apply_engine)).map_err(|e| {
                    std::io::Error::other(format!(
                        "Cannot verify Raft state. Recovery required. {e}"
                    ))
                })?;
                Some(st)
            }
            None => None,
        };
        if initial.commit_index != initial.last_applied {
            return Err(std::io::Error::other(
                "Persisted Raft commit and apply positions differ. Recovery required.",
            ));
        }
        let init_term = initial.current_term;
        let init_commit = initial.commit_index;
        let init_snap = initial.snapshot_index;

        let state = Arc::new(Mutex::new(initial));
        let is_leader_flag = Arc::new(AtomicBool::new(false));
        let (rep_tx, mut rep_rx) = mpsc::unbounded_channel::<ReplicateRequest>();

        let node = Arc::new(Self {
            node_id: cfg.node_id,
            listen_addr: bound_addr,
            total_nodes,
            is_leader_flag: Arc::clone(&is_leader_flag),
            term_atomic: AtomicU64::new(init_term),
            leader_atomic: AtomicU64::new(0),
            commit_atomic: AtomicU64::new(init_commit),
            snapshot_atomic: AtomicU64::new(init_snap),
            state: Arc::clone(&state),
            store,
            failed: AtomicBool::new(false),
            inbound: tokio::sync::Mutex::new(()),
            apply_engine,
            instance: Arc::clone(&instance),
            rep_tx,
        });

        // RPC accept loop.
        let rpc_node = Arc::clone(&node);
        let mut rpc_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rpc_shutdown.changed() => {
                        if *rpc_shutdown.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _peer)) => {
                                let n = Arc::clone(&rpc_node);
                                tokio::spawn(async move {
                                    let _ = handle_rpc_conn(stream, n).await;
                                });
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        });

        // Coordinator loop: handles heartbeats, election timers, and client write replication.
        let coord_node = Arc::clone(&node);
        let peers = cfg.peers.clone();
        let mut coord_shutdown = shutdown_rx;
        tokio::spawn(async move {
            let mut hb_ticker = tokio::time::interval(Duration::from_millis(100));
            let base_timeout_ms = 1500 + (coord_node.node_id % 4) * 300;
            loop {
                tokio::select! {
                    _ = coord_shutdown.changed() => {
                        if *coord_shutdown.borrow() {
                            coord_node.is_leader_flag.store(false, Ordering::Release);
                            break;
                        }
                    }
                    Some(req) = rep_rx.recv() => {
                        let res = coord_node.handle_client_replicate(&peers, req.db, req.sql, req.pending).await;
                        let _ = req.reply.send(res);
                    }
                    _ = hb_ticker.tick() => {
                        if coord_node.failed.load(Ordering::Acquire) { continue; }
                        let (role, since_hb) = {
                            let s = coord_node.state.lock().unwrap();
                            (s.role, s.last_heartbeat.elapsed())
                        };
                        match role {
                            ClusterRole::Leader => {
                                let _ = coord_node.broadcast_append_entries(&peers).await;
                            }
                            ClusterRole::Follower | ClusterRole::Candidate => {
                                let timeout = Duration::from_millis(base_timeout_ms);
                                if since_hb >= timeout {
                                    coord_node.run_election(&peers).await;
                                }
                            }
                        }
                    }
                }
            }
        });

        info!(
            node_id = cfg.node_id,
            %bound_addr,
            peers = cfg.peers.len(),
            persistent = node.store.is_some(),
            init_term,
            init_commit,
            "Raft cluster node started"
        );
        Ok(node)
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn node_id(&self) -> u64 {
        self.node_id
    }

    pub fn is_leader(&self) -> bool {
        self.is_leader_flag.load(Ordering::Acquire)
    }

    pub fn role(&self) -> ClusterRole {
        self.state.lock().unwrap().role
    }

    pub fn current_term(&self) -> u64 {
        self.term_atomic.load(Ordering::Relaxed)
    }

    pub fn leader_id(&self) -> Option<u64> {
        let id = self.leader_atomic.load(Ordering::Relaxed);
        (id != 0).then_some(id)
    }

    pub fn commit_index(&self) -> u64 {
        self.commit_atomic.load(Ordering::Relaxed)
    }

    pub fn snapshot_index(&self) -> u64 {
        self.snapshot_atomic.load(Ordering::Relaxed)
    }

    pub fn compact_to_snapshot(&self) -> Result<u64, SqlError> {
        if self.failed.load(Ordering::Acquire) {
            return Err(SqlError::internal("Raft node requires recovery"));
        }
        let _gate = self
            .inbound
            .try_lock()
            .map_err(|_| SqlError::internal("Raft apply in progress"))?;
        let before = self.state.lock().unwrap().commit_index;
        let snapshots = self.instance.export_user_db_snapshots()?;
        let mut s = self.state.lock().unwrap();
        if before != s.commit_index || s.last_applied != before || s.applying {
            return Err(SqlError::internal(
                "Raft state changed during snapshot capture",
            ));
        }
        let snap_idx = s.commit_index;
        if snap_idx == 0 {
            s.snapshot_blobs = snapshots;
            self.persist(&s, true)
                .map_err(|e| SqlError::internal(e.to_string()))?;
            return Ok(0);
        }
        let snap_term = s.entry_term(snap_idx);
        s.snapshot_index = snap_idx;
        s.snapshot_term = snap_term;
        s.snapshot_blobs = snapshots;
        s.log.retain(|e| e.index > snap_idx);
        self.persist(&s, true)
            .map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(snap_idx)
    }

    fn sync_atomics(&self, s: &RaftState) {
        self.is_leader_flag.store(
            s.role == ClusterRole::Leader && !self.failed.load(Ordering::Acquire),
            Ordering::Release,
        );
        self.term_atomic.store(s.current_term, Ordering::Relaxed);
        self.leader_atomic
            .store(s.leader_id.unwrap_or(0), Ordering::Relaxed);
        self.commit_atomic.store(s.commit_index, Ordering::Relaxed);
        self.snapshot_atomic
            .store(s.snapshot_index, Ordering::Relaxed);
    }

    fn persist(&self, s: &RaftState, save_snapshots: bool) -> std::io::Result<()> {
        if self.failed.load(Ordering::Acquire) {
            return Err(std::io::Error::other("Raft node requires recovery"));
        }
        if let Some(st) = &self.store
            && let Err(error) = st.save(s, save_snapshots)
        {
            self.failed.store(true, Ordering::Release);
            self.is_leader_flag.store(false, Ordering::Release);
            warn!(%error, "Raft storage failure, stopping participation");
            return Err(std::io::Error::other(error));
        }
        self.sync_atomics(s);
        Ok(())
    }

    async fn run_election(&self, peers: &[(u64, SocketAddr)]) {
        let (term, last_idx, last_term) = {
            let Ok(_gate) = self.inbound.try_lock() else {
                return;
            };
            if self.failed.load(Ordering::Acquire) {
                return;
            }
            let mut s = self.state.lock().unwrap();
            s.current_term += 1;
            s.role = ClusterRole::Candidate;
            s.voted_for = Some(self.node_id);
            s.leader_id = None;
            s.last_heartbeat = Instant::now();
            if self.persist(&s, false).is_err() {
                return;
            }
            (s.current_term, s.last_log_index(), s.last_log_term())
        };

        let quorum = (self.total_nodes / 2) + 1;
        let mut votes = 1usize;

        if votes < quorum && !peers.is_empty() {
            let payload = json!({
                "type": "RequestVote",
                "term": term,
                "candidate_id": self.node_id,
                "last_log_index": last_idx,
                "last_log_term": last_term,
            })
            .to_string();

            let mut handles = Vec::with_capacity(peers.len());
            for &(_, addr) in peers {
                let p = payload.clone();
                handles.push(tokio::spawn(async move { send_rpc(addr, &p, 400).await }));
            }
            for h in handles {
                if let Ok(Some(resp)) = h.await {
                    let resp_term = resp.get("term").and_then(|v| v.as_u64()).unwrap_or(0);
                    let granted = resp
                        .get("vote_granted")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if resp_term > term {
                        let mut s = self.state.lock().unwrap();
                        if resp_term > s.current_term {
                            s.current_term = resp_term;
                            s.role = ClusterRole::Follower;
                            s.voted_for = None;
                            s.last_heartbeat = Instant::now();
                            if self.persist(&s, false).is_err() {
                                return;
                            }
                        }
                        return;
                    }
                    if granted {
                        votes += 1;
                    }
                }
            }
        }

        let won = {
            let mut s = self.state.lock().unwrap();
            if s.role == ClusterRole::Candidate && s.current_term == term && votes >= quorum {
                s.role = ClusterRole::Leader;
                s.leader_id = Some(self.node_id);
                let next = s.last_log_index() + 1;
                s.next_index.clear();
                s.match_index.clear();
                for &(pid, _) in peers {
                    s.next_index.insert(pid, next);
                    s.match_index.insert(pid, 0);
                }
                if self.persist(&s, false).is_err() {
                    return;
                }
                true
            } else {
                false
            }
        };

        if won {
            info!(node_id = self.node_id, term, "Node elected Raft leader");
            let _ = self.broadcast_append_entries(peers).await;
        }
    }

    async fn handle_client_replicate(
        &self,
        peers: &[(u64, SocketAddr)],
        db: String,
        sql: String,
        pending: bool,
    ) -> Result<u64, SqlError> {
        let (target_idx, target_term) = {
            let mut s = self.state.lock().unwrap();
            if self.failed.load(Ordering::Acquire) || s.applying {
                return Err(SqlError::internal(
                    "Raft node is not ready for another write",
                ));
            }
            if s.role != ClusterRole::Leader {
                return Err(SqlError::new(
                    3906,
                    16,
                    1,
                    format!(
                        "Failed to update database \"{db}\" because the database is read-only."
                    ),
                ));
            }
            let next_idx = s.last_log_index() + 1;
            let term = s.current_term;
            s.log.push(LogEntry {
                term,
                index: next_idx,
                db,
                sql,
                applied_locally: !pending,
            });
            // Until a quorum decides the entry, another local write cannot
            // safely build on it. An interrupted vote must require recovery.
            s.applying = true;
            self.persist(&s, false)
                .map_err(|e| SqlError::internal(e.to_string()))?;
            (next_idx, term)
        };

        let quorum = (self.total_nodes / 2) + 1;
        if quorum > 1 {
            for _attempt in 0..10 {
                let acks = self.broadcast_append_entries(peers).await;
                if acks >= quorum {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }

        let committed = {
            let mut s = self.state.lock().unwrap();
            if s.role != ClusterRole::Leader || s.current_term != target_term {
                self.stop_for_recovery();
                return Err(SqlError::internal(
                    "Leadership lost during replication, write outcome unknown",
                ));
            }
            let mut match_count = 1usize;
            for &(pid, _) in peers {
                if s.match_index.get(&pid).copied().unwrap_or(0) >= target_idx {
                    match_count += 1;
                }
            }
            if match_count >= quorum {
                s.commit_index = target_idx;
                if !pending {
                    s.last_applied = target_idx;
                    s.applying = false;
                }
                self.persist(&s, false)
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                true
            } else {
                false
            }
        };

        if !committed {
            self.stop_for_recovery();
            return Err(SqlError::internal(
                "Raft quorum unavailable. Write outcome unknown, recovery required.",
            ));
        }

        if !peers.is_empty() {
            let _ = self.broadcast_append_entries(peers).await;
        }
        Ok(target_idx)
    }

    async fn broadcast_append_entries(&self, peers: &[(u64, SocketAddr)]) -> usize {
        if peers.is_empty() {
            return 1;
        }
        let snapshot = {
            let s = self.state.lock().unwrap();
            if s.role != ClusterRole::Leader {
                return 0;
            }
            let mut per_peer: Vec<(u64, SocketAddr, u64, u64, u64, String)> =
                Vec::with_capacity(peers.len());
            for &(pid, addr) in peers {
                let next_idx = s.next_index.get(&pid).copied().unwrap_or(1).max(1);
                if s.snapshot_index > 0 && next_idx <= s.snapshot_index {
                    let snaps: Vec<Value> = s
                        .snapshot_blobs
                        .iter()
                        .map(|(db, data)| {
                            json!({
                                "db": db,
                                "b64": b64_encode(data),
                            })
                        })
                        .collect();
                    per_peer.push((
                        pid,
                        addr,
                        s.snapshot_index,
                        s.snapshot_index,
                        10_000,
                        json!({
                            "type": "InstallSnapshot",
                            "term": s.current_term,
                            "leader_id": self.node_id,
                            "last_included_index": s.snapshot_index,
                            "last_included_term": s.snapshot_term,
                            "snapshots": snaps,
                        })
                        .to_string(),
                    ));
                    continue;
                }
                let prev_idx = next_idx - 1;
                let prev_term = s.entry_term(prev_idx);
                let skip_count = prev_idx.saturating_sub(s.snapshot_index) as usize;
                let entries: Vec<Value> = s
                    .log
                    .iter()
                    .skip(skip_count)
                    .map(|e| {
                        json!({
                            "term": e.term,
                            "index": e.index,
                            "db": e.db,
                            "sql": e.sql,
                        })
                    })
                    .collect();
                let sent_last = s.last_log_index();
                per_peer.push((
                    pid,
                    addr,
                    prev_idx,
                    sent_last,
                    400,
                    json!({
                        "type": "AppendEntries",
                        "term": s.current_term,
                        "leader_id": self.node_id,
                        "prev_log_index": prev_idx,
                        "prev_log_term": prev_term,
                        "entries": entries,
                        "leader_commit": s.commit_index,
                    })
                    .to_string(),
                ));
            }
            (s.current_term, per_peer)
        };

        let (term, per_peer) = snapshot;
        let mut handles = Vec::with_capacity(per_peer.len());
        for (pid, addr, prev_idx, sent_last, timeout_ms, payload) in per_peer {
            handles.push(tokio::spawn(async move {
                (
                    pid,
                    prev_idx,
                    sent_last,
                    send_rpc(addr, &payload, timeout_ms).await,
                )
            }));
        }

        let mut acks = 1usize;
        for h in handles {
            if let Ok((pid, prev_idx, sent_last, Some(resp))) = h.await {
                let r_term = resp.get("term").and_then(|v| v.as_u64()).unwrap_or(0);
                let ok = resp
                    .get("success")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if r_term > term {
                    let mut s = self.state.lock().unwrap();
                    if r_term > s.current_term {
                        s.current_term = r_term;
                        s.role = ClusterRole::Follower;
                        s.voted_for = None;
                        s.leader_id = None;
                        if self.persist(&s, false).is_err() {
                            return 0;
                        }
                    }
                    return 0;
                }
                let mut s = self.state.lock().unwrap();
                if s.current_term != term || s.role != ClusterRole::Leader {
                    return 0;
                }
                if ok && r_term == term {
                    let matched = resp
                        .get("match_index")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0)
                        .min(sent_last);
                    s.match_index.insert(pid, matched);
                    s.next_index.insert(pid, matched + 1);
                    acks += 1;
                } else {
                    let peer_last = resp
                        .get("match_index")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let next_back = peer_last.saturating_add(1).min(prev_idx).max(1);
                    s.next_index.insert(pid, next_back);
                }
            }
        }
        acks
    }
}

impl ClusterNode {
    fn stop_for_recovery(&self) {
        self.failed.store(true, Ordering::Release);
        self.is_leader_flag.store(false, Ordering::Release);
    }

    fn request_vote_for_write(&self, db: &str, sql: &str, pending: bool) -> Result<u64, SqlError> {
        let (tx, rx) = oneshot::channel();
        self.rep_tx
            .send(ReplicateRequest {
                db: db.to_owned(),
                sql: sql.to_owned(),
                pending,
                reply: tx,
            })
            .map_err(|_| SqlError::internal("Raft coordinator channel closed."))?;
        rx.blocking_recv()
            .map_err(|_| SqlError::internal("Raft replication response dropped."))?
    }
}

impl ReplicationHook for ClusterNode {
    fn is_leader(&self) -> bool {
        self.is_leader_flag.load(Ordering::Acquire)
    }

    fn replicate_write(&self, db: &str, sql: &str) -> Result<(), SqlError> {
        self.request_vote_for_write(db, sql, false).map(|_| ())
    }

    fn replicate_pending(&self, db: &str, sql: &str) -> Result<Option<u64>, SqlError> {
        self.request_vote_for_write(db, sql, true).map(Some)
    }

    fn finish_local_commit(&self, index: u64, committed: bool) -> Result<(), SqlError> {
        let mut s = self.state.lock().unwrap();
        if !committed || !s.applying || s.commit_index != index || s.last_log_index() != index {
            self.stop_for_recovery();
            return Err(SqlError::internal(
                "Raft commit and local storage disagree. Recovery required.",
            ));
        }
        if let Some(last) = s.log.last_mut() {
            last.applied_locally = true;
        }
        s.last_applied = index;
        s.applying = false;
        self.persist(&s, false)
            .map_err(|e| SqlError::internal(e.to_string()))
    }
}

async fn handle_rpc_conn(stream: TcpStream, node: Arc<ClusterNode>) -> std::io::Result<()> {
    let (rh, mut wh) = stream.into_split();
    let mut reader = BufReader::new(rh);
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        return Ok(());
    }
    let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
        return Ok(());
    };
    let msg_type = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let inbound = node.inbound.lock().await;
    if node.failed.load(Ordering::Acquire) || node.state.lock().unwrap().applying {
        return Err(std::io::Error::other("Raft storage unavailable"));
    }
    let resp = match msg_type {
        "RequestVote" => {
            let term = msg.get("term").and_then(|v| v.as_u64()).unwrap_or(0);
            let cand_id = msg
                .get("candidate_id")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let last_idx = msg
                .get("last_log_index")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let last_term = msg
                .get("last_log_term")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);

            let mut s = node.state.lock().unwrap();
            let mut dirty = false;
            if term > s.current_term {
                s.current_term = term;
                s.voted_for = None;
                s.role = ClusterRole::Follower;
                s.leader_id = None;
                dirty = true;
            }
            let up_to_date = (last_term, last_idx) >= (s.last_log_term(), s.last_log_index());
            let can_vote = s.voted_for.is_none() || s.voted_for == Some(cand_id);
            let grant = term >= s.current_term && can_vote && up_to_date;
            if grant {
                s.voted_for = Some(cand_id);
                s.last_heartbeat = Instant::now();
                dirty = true;
            }
            if dirty {
                node.persist(&s, false)?;
            } else {
                node.sync_atomics(&s);
            }
            debug!(
                node_id = node.node_id,
                term = s.current_term,
                cand_id,
                grant,
                "Handled RequestVote"
            );
            json!({ "term": s.current_term, "vote_granted": grant })
        }
        "InstallSnapshot" => {
            let term = msg.get("term").and_then(|v| v.as_u64()).unwrap_or(0);
            let leader_id = msg.get("leader_id").and_then(|v| v.as_u64()).unwrap_or(0);
            let last_inc_idx = msg
                .get("last_included_index")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let last_inc_term = msg
                .get("last_included_term")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let (proceed, retry, reply_term) = {
                let mut s = node.state.lock().unwrap();
                if term < s.current_term {
                    (false, false, s.current_term)
                } else {
                    if term > s.current_term || s.role != ClusterRole::Follower {
                        if term > s.current_term {
                            s.voted_for = None;
                        }
                        s.current_term = term;
                        s.role = ClusterRole::Follower;
                    }
                    s.leader_id = Some(leader_id);
                    s.last_heartbeat = Instant::now();
                    node.persist(&s, false)?;
                    // Never overwrite a newer committed or applied prefix on retry.
                    let newer =
                        last_inc_idx > s.commit_index.max(s.last_applied).max(s.snapshot_index);
                    let retry = last_inc_idx <= s.last_applied
                        && s.entry_term(last_inc_idx) == last_inc_term;
                    (newer, retry, s.current_term)
                }
            };

            if (!proceed && !retry)
                || last_inc_idx == 0
                || last_inc_term == 0
                || last_inc_term > term
            {
                json!({ "term": reply_term, "success": false, "match_index": 0 })
            } else if let Some(decoded_snaps) = decode_snapshots(&msg) {
                if retry {
                    json!({ "term": reply_term, "success": true, "match_index": last_inc_idx })
                } else {
                    {
                        let mut s = node.state.lock().unwrap();
                        s.applying = true;
                        node.persist(&s, false)?;
                    }
                    let inst = Arc::clone(&node.instance);
                    let restored = tokio::task::spawn_blocking(move || {
                        inst.restore_user_db_snapshots(&decoded_snaps)?;
                        Ok::<_, SqlError>(decoded_snaps)
                    })
                    .await;

                    let restored = restored.map_err(|e| {
                        node.failed.store(true, Ordering::Release);
                        std::io::Error::other(e)
                    })?;
                    if let Ok(decoded_snaps) = restored {
                        let mut s = node.state.lock().unwrap();
                        if last_inc_idx > s.snapshot_index {
                            if s.entry_term(last_inc_idx) != last_inc_term {
                                s.log.clear();
                            }
                            s.applying = false;
                            s.snapshot_index = last_inc_idx;
                            s.snapshot_term = last_inc_term;
                            s.snapshot_blobs = decoded_snaps;
                            s.commit_index = s.commit_index.max(last_inc_idx);
                            s.last_applied = s.last_applied.max(last_inc_idx);
                            s.log.retain(|e| e.index > last_inc_idx);
                            node.persist(&s, true)?;
                        }
                        json!({
                            "term": s.current_term,
                            "success": true,
                            "match_index": last_inc_idx,
                        })
                    } else {
                        let mut s = node.state.lock().unwrap();
                        s.applying = false;
                        node.persist(&s, false)?;
                        json!({ "term": reply_term, "success": false, "match_index": 0 })
                    }
                }
            } else {
                json!({ "term": reply_term, "success": false, "match_index": 0 })
            }
        }
        "AppendEntries" => {
            let term = msg.get("term").and_then(|v| v.as_u64()).unwrap_or(0);
            let leader_id = msg.get("leader_id").and_then(|v| v.as_u64()).unwrap_or(0);
            let (reply_term, success, match_idx, pending) = {
                let mut s = node.state.lock().unwrap();
                if term < s.current_term {
                    (s.current_term, false, 0, Vec::new())
                } else {
                    let mut dirty = false;
                    if term > s.current_term || s.role != ClusterRole::Follower {
                        if term > s.current_term {
                            s.voted_for = None;
                        }
                        s.current_term = term;
                        s.role = ClusterRole::Follower;
                        dirty = true;
                    }
                    s.leader_id = Some(leader_id);
                    s.last_heartbeat = Instant::now();

                    if let Some((matched, changed)) = s.append_prefix(&msg) {
                        dirty |= changed;
                        let mut entries = Vec::new();
                        if s.last_applied < s.commit_index {
                            for index in s.last_applied + 1..=s.commit_index {
                                let entry = s.entry_at(index).ok_or_else(|| {
                                    std::io::Error::other("Missing committed Raft entry")
                                })?;
                                entries.push(entry.clone());
                            }
                            s.applying = true;
                            if node.store.is_some() {
                                s.follower_attempt = Some(*uuid::Uuid::new_v4().as_bytes());
                            }
                            dirty = true;
                        }
                        if dirty {
                            node.persist(&s, false)?;
                        }
                        node.sync_atomics(&s);
                        (s.current_term, true, matched, entries)
                    } else {
                        if dirty {
                            node.persist(&s, false)?;
                        } else {
                            node.sync_atomics(&s);
                        }
                        (s.current_term, false, s.last_log_index(), Vec::new())
                    }
                }
            };

            if !pending.is_empty() {
                let engine = Arc::clone(&node.apply_engine);
                let attempt = node.state.lock().unwrap().follower_attempt;
                let result = tokio::task::spawn_blocking(move || {
                    let mut receipts = attempt
                        .map(|nonce| follower_receipts(nonce, pending.iter()))
                        .unwrap_or_default();
                    for entry in pending {
                        if !entry.applied_locally {
                            let receipt = receipts.remove(&entry.index);
                            if !apply_entry(&engine, entry, receipt)? {
                                // A later receipt must not certify an earlier
                                // mixed or cross-database batch.
                                receipts.clear();
                            }
                        }
                    }
                    Ok::<_, SqlError>(())
                })
                .await;
                if !matches!(result, Ok(Ok(()))) {
                    node.failed.store(true, Ordering::Release);
                    node.is_leader_flag.store(false, Ordering::Release);
                    warn!(?result, "Follower apply failed, recovery required");
                    return Err(std::io::Error::other("Follower apply failed"));
                }
                let mut s = node.state.lock().unwrap();
                s.last_applied = s.commit_index;
                s.follower_attempt = None;
                s.applying = false;
                node.persist(&s, false)?;
            }
            json!({
                "term": reply_term,
                "success": success,
                "match_index": match_idx,
            })
        }
        _ => json!({ "error": "unknown" }),
    };

    drop(inbound);
    let out = format!("{resp}\n");
    wh.write_all(out.as_bytes()).await?;
    Ok(())
}

async fn send_rpc(addr: SocketAddr, line_json: &str, io_timeout_ms: u64) -> Option<Value> {
    let Ok(Ok(mut stream)) =
        tokio::time::timeout(Duration::from_millis(1000), TcpStream::connect(addr)).await
    else {
        return None;
    };
    let line = format!("{line_json}\n");
    if tokio::time::timeout(
        Duration::from_millis(io_timeout_ms),
        stream.write_all(line.as_bytes()),
    )
    .await
    .is_err()
    {
        return None;
    }
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    match tokio::time::timeout(
        Duration::from_millis(io_timeout_ms),
        reader.read_line(&mut resp),
    )
    .await
    {
        Ok(Ok(n)) if n > 0 => serde_json::from_str::<Value>(resp.trim()).ok(),
        _ => None,
    }
}

fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn decode_snapshots(msg: &Value) -> Option<Vec<(String, Vec<u8>)>> {
    let mut names = std::collections::HashSet::new();
    msg.get("snapshots")?
        .as_array()?
        .iter()
        .map(|item| {
            let db = item.get("db")?.as_str()?;
            let key = db.to_ascii_lowercase();
            if key.trim().is_empty()
                || matches!(key.as_str(), "master" | "model" | "msdb" | "tempdb")
                || !names.insert(key)
            {
                return None;
            }
            let bytes = b64_decode(item.get("b64")?.as_str()?)?;
            (!bytes.is_empty()).then(|| (db.to_owned(), bytes))
        })
        .collect()
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (i, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let v0 = val(chunk[0])?;
        let v1 = val(chunk[1])?;
        let p2 = chunk[2] == b'=';
        let p3 = chunk[3] == b'=';
        let v2 = if p2 { 0 } else { val(chunk[2])? };
        let v3 = if p3 { 0 } else { val(chunk[3])? };
        if ((p2 || p3) && i + 1 != bytes.len() / 4)
            || (p2 && (!p3 || v1 & 15 != 0))
            || (!p2 && p3 && v2 & 3 != 0)
        {
            return None;
        }
        let n = (v0 << 18) | (v1 << 12) | (v2 << 6) | v3;
        out.push(((n >> 16) & 0xFF) as u8);
        if !p2 {
            out.push(((n >> 8) & 0xFF) as u8);
        }
        if !p3 {
            out.push((n & 0xFF) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;

    #[test]
    fn decode_the_whole_manifest_or_reject_it() {
        assert!(decode_snapshots(&json!({})).is_none());
        assert_eq!(decode_snapshots(&json!({"snapshots": []})), Some(vec![]));
        let first = json!({"db":"Data", "b64":"AQ=="});
        for bad in [
            json!({"db":"data","b64":"AQ=="}),
            json!({"db":"master","b64":"AQ=="}),
            json!({"db":"other"}),
            json!({"db":"other","b64":"AQ==AA=="}),
            json!({"db":"other","b64":"AQ=A"}),
            json!({"db":"other","b64":"AR=="}),
            json!({"db":"other","b64":""}),
        ] {
            assert!(decode_snapshots(&json!({"snapshots":[first, bad]})).is_none());
        }
        for len in 1..=256 {
            let bytes: Vec<u8> = (0..=255).take(len).collect();
            assert_eq!(b64_decode(&b64_encode(&bytes)), Some(bytes));
        }
    }
}

#[cfg(test)]
mod prefix_tests {
    use super::*;

    fn entry(index: u64, term: u64) -> Value {
        json!({"index":index, "term":term, "db":"test", "sql":"INSERT t VALUES(1)"})
    }

    #[test]
    fn only_commit_the_verified_prefix_and_never_partially_merge() {
        let mut s = RaftState::new();
        s.current_term = 3;
        let mut request = json!({"prev_log_index":0,"prev_log_term":0,"leader_commit":1,
            "entries":[entry(1,1),entry(2,1),entry(3,1)]});
        assert_eq!(s.append_prefix(&request), Some((3, true)));
        request["leader_commit"] = json!(3);
        request["prev_log_index"] = json!(1);
        request["prev_log_term"] = json!(1);
        request["entries"] = json!([]);
        assert_eq!(s.append_prefix(&request), Some((1, false)));
        assert_eq!(s.commit_index, 1);
        for bad in [
            entry(4, 2),
            entry(3, 1),
            entry(3, 4),
            json!({"index":3,"term":2}),
        ] {
            request["entries"] = json!([entry(2, 2), bad]);
            assert_eq!(s.append_prefix(&request), None);
            assert_eq!(s.entry_term(2), 1);
            assert_eq!(s.last_log_index(), 3);
        }
        request["entries"] = json!([entry(2, 2)]);
        assert_eq!(s.append_prefix(&request), Some((2, true)));
        assert_eq!(s.commit_index, 2);
        assert_eq!(s.last_log_index(), 2);
        request["entries"] = json!([entry(2, 3)]);
        assert_eq!(s.append_prefix(&request), None);
        assert_eq!(s.entry_term(2), 2);
    }
}

#[cfg(test)]
mod store_tests {
    use super::*;

    #[test]
    fn failed_store_preserves_the_previous_commit_and_rejects_corrupt_rows() {
        let dir = std::env::temp_dir().join(format!("pql-store-{}", std::process::id()));
        let store = RaftStore::open(&dir).unwrap();
        let mut state = RaftState::new();
        state.current_term = 1;
        state.log.push(LogEntry {
            index: 1,
            term: 1,
            db: "Test".into(),
            sql: "SELECT 1".into(),
            applied_locally: false,
        });
        store.save(&state, true).unwrap();
        state.current_term = 2;
        state.log[0].index = u64::MAX;
        assert!(store.save(&state, false).is_err());
        let loaded = store.load().unwrap();
        assert_eq!(loaded.current_term, 1);
        assert_eq!(loaded.last_log_index(), 1);
        state.log[0].index = 1;
        let execute = |sql| store.conn.lock().unwrap().execute_batch(sql).unwrap();
        execute(
            "CREATE TRIGGER fail_write BEFORE INSERT ON raft_log BEGIN SELECT RAISE(ABORT,'write failure'); END",
        );
        assert!(store.save(&state, false).is_err());
        assert_eq!(store.load().unwrap().current_term, 1);
        execute("UPDATE raft_log SET idx=2");
        assert!(store.load().is_err());
        execute("UPDATE raft_log SET idx=1, term=-1");
        assert!(store.load().is_err());
        execute("UPDATE raft_log SET term=1, sql=x'ff'");
        assert!(store.load().is_err());
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod follower_tests {
    use super::*;
    // Fail the final Raft metadata write in a separate test process. Exit
    // without dropping the node, closing connections or checkpointing WAL.
    #[tokio::test]
    async fn restart_after_data_commit_before_raft_ack() {
        const CHILD: &str = "POCKETTSQL_TEST_RAFT_CRASH_DIR";
        let child = std::env::var_os(CHILD);
        let dir = child.clone().map(PathBuf::from).unwrap_or_else(|| {
            std::env::temp_dir().join(format!("pql-crash-{}", uuid::Uuid::new_v4()))
        });
        let config = ClusterConfig {
            node_id: 2,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            peers: vec![],
            state_dir: Some(dir.clone()),
        };
        let request = json!({
            "type":"AppendEntries","leader_id":1,"term":1,
            "prev_log_index":0,"prev_log_term":0,"leader_commit":1,
            "entries":[{"index":1,"term":1,"db":"Orders","sql":"INSERT t VALUES(7)"}]
        })
        .to_string();
        if child.is_some() {
            let instance = Instance::open_dir(dir.join("data")).unwrap();
            instance.create_database("Orders").unwrap();
            let engine = Engine::new(instance.clone());
            let mut reader = engine.open_session("Orders", "sa").unwrap();
            reader.execute_batch("CREATE TABLE t(i INT)").unwrap();
            let (_shutdown, rx) = watch::channel(false);
            let node = ClusterNode::start(config, instance, rx).await.unwrap();
            node.store.as_ref().unwrap().conn.lock().unwrap().execute_batch(
                "CREATE TEMP TRIGGER fail_ack BEFORE INSERT ON raft_meta WHEN NEW.last_applied=1
                 BEGIN SELECT RAISE(ABORT,'simulated metadata failure'); END;"
            ).unwrap();
            assert!(send_rpc(node.listen_addr(), &request, 3000).await.is_none());
            assert!(node.failed.load(Ordering::Acquire));
            assert_eq!(node.state.lock().unwrap().last_applied, 1);
            std::process::exit(86);
        }
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "replication::follower_tests::restart_after_data_commit_before_raft_ack",
                "--nocapture",
            ])
            .env(CHILD, &dir)
            .output()
            .unwrap();
        assert_eq!(run.status.code(), Some(86), "{run:?}");
        let instance = Instance::open_dir(dir.join("data")).unwrap();
        let (shutdown, rx) = watch::channel(false);
        let node = ClusterNode::start(config, instance.clone(), rx)
            .await
            .unwrap();
        assert_eq!(node.store.as_ref().unwrap().load().unwrap().last_applied, 1);
        let ack = send_rpc(node.listen_addr(), &request, 3000).await.unwrap();
        assert_eq!(ack["success"], true);
        let engine = Engine::new(instance);
        let mut reader = engine.open_session("Orders", "sa").unwrap();
        let result = reader.execute_batch("SELECT i FROM t").unwrap();
        let pockettsql_types::ExecOutput::ResultSet(rows) = &result[0] else {
            panic!()
        };
        assert_eq!(rows.rows, vec![vec![pockettsql_types::SqlValue::Int(7)]]);
        let weak = Arc::downgrade(&node);
        shutdown.send(true).unwrap();
        drop((reader, engine, node));
        for _ in 0..200 {
            if weak.upgrade().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_follower_requires_matching_receipts_from_every_database() {
        let dir = std::env::temp_dir().join(format!("pql-receipts-{}", uuid::Uuid::new_v4()));
        let instance = Instance::open_dir(dir.join("data")).unwrap();
        let engine = Engine::new(instance.clone());
        for db in ["Orders", "Stock"] {
            instance.create_database(db).unwrap();
            engine
                .open_session(db, "sa")
                .unwrap()
                .execute_batch("CREATE TABLE t(i INT)")
                .unwrap();
        }
        let store = RaftStore::open(&dir).unwrap();
        let mut s = RaftState::new();
        s.current_term = 1;
        s.applying = true;
        s.commit_index = 3;
        let nonce = *uuid::Uuid::new_v4().as_bytes();
        s.follower_attempt = Some(nonce);
        for (index, db, sql) in [
            (1, "Orders", "INSERT t VALUES(1)"),
            (2, "Stock", "INSERT t VALUES(2)"),
            (3, "Orders", "BEGIN TRAN; INSERT t VALUES(3); COMMIT"),
        ] {
            s.log.push(LogEntry {
                index,
                db: db.into(),
                term: 1,
                sql: sql.into(),
                applied_locally: false,
            });
        }
        store.save(&s, false).unwrap();
        let mut receipts = follower_receipts(nonce, s.log.iter());
        assert_eq!(receipts.len(), 2);
        for entry in &s.log {
            assert!(store.read_state(Some(&engine)).is_err());
            apply_entry(&engine, entry.clone(), receipts.remove(&entry.index)).unwrap();
        }
        // A receipt is evidence only for the specific persisted attempt and log.
        let original = s.log[0].sql.clone();
        s.log[0].sql = "INSERT t VALUES(9)".into();
        store.save(&s, false).unwrap();
        assert!(store.read_state(Some(&engine)).is_err());
        s.log[0].sql = original;
        s.follower_attempt = Some(*uuid::Uuid::new_v4().as_bytes());
        store.save(&s, false).unwrap();
        assert!(store.read_state(Some(&engine)).is_err());
        s.follower_attempt = Some(nonce);
        store.save(&s, false).unwrap();
        drop((engine, instance, store));

        let store = RaftStore::open(&dir).unwrap();
        let engine = Engine::new(Instance::open_dir(dir.join("data")).unwrap());
        assert_eq!(store.read_state(Some(&engine)).unwrap().last_applied, 3);
        assert_eq!(store.load().unwrap().last_applied, 3);
        for (db, expected) in [("Orders", vec![1, 3]), ("Stock", vec![2])] {
            let result = engine
                .open_session(db, "sa")
                .unwrap()
                .execute_batch("SELECT i FROM t ORDER BY i")
                .unwrap();
            let pockettsql_types::ExecOutput::ResultSet(rows) = &result[0] else {
                panic!()
            };
            assert_eq!(
                rows.rows,
                expected
                    .into_iter()
                    .map(|i| vec![pockettsql_types::SqlValue::Int(i)])
                    .collect::<Vec<_>>()
            );
        }
        drop((store, engine));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn retransmission_is_idempotent_and_failed_apply_never_advances_or_restarts_silently() {
        let dir = std::env::temp_dir().join(format!("pql-apply-{}", std::process::id()));
        let config = ClusterConfig {
            node_id: 2,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            peers: vec![],
            state_dir: Some(dir.clone()),
        };
        let instance = Instance::open_dir(dir.join("data")).unwrap();
        instance.create_database("Orders").unwrap();
        let engine = Engine::new(instance.clone());
        let mut reader = engine.open_session("Orders", "sa").unwrap();
        reader.execute_batch("CREATE TABLE t(i INT)").unwrap();
        let (shutdown, rx) = watch::channel(false);
        let node = ClusterNode::start(config.clone(), instance.clone(), rx)
            .await
            .unwrap();
        let addr = node.listen_addr();
        let request = |index: u64, sql: &str| {
            json!({
                "type":"AppendEntries", "leader_id":1, "term":1,
                "prev_log_index":index-1, "prev_log_term": if index == 1 {0} else {1},
                "leader_commit":index,
                "entries":[{"index":index,"term":1,"db":"Orders","sql":sql}],
            })
            .to_string()
        };
        for _ in 0..2 {
            let ack = send_rpc(addr, &request(1, "INSERT t VALUES(7)"), 3000)
                .await
                .unwrap();
            assert_eq!(ack["success"], true);
            assert_eq!(ack["match_index"], 1);
        }
        let result = reader.execute_batch("SELECT i FROM t").unwrap();
        let pockettsql_types::ExecOutput::ResultSet(rows) = &result[0] else {
            panic!()
        };
        assert_eq!(rows.rows, vec![vec![pockettsql_types::SqlValue::Int(7)]]);
        assert!(
            send_rpc(addr, &request(2, "INSERT missing_table VALUES(9)"), 3000)
                .await
                .is_none()
        );
        assert!(node.failed.load(Ordering::Acquire));
        assert_eq!(node.state.lock().unwrap().last_applied, 1);
        let stored = node
            .store
            .as_ref()
            .unwrap()
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT commit_index, last_applied FROM raft_meta",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .unwrap();
        assert_eq!(stored, (2, 1));
        let weak = Arc::downgrade(&node);
        shutdown.send(true).unwrap();
        assert!(
            ClusterNode::start(config, instance, shutdown.subscribe())
                .await
                .is_err()
        );
        drop(reader);
        drop(engine);
        drop(node);
        for _ in 0..200 {
            if weak.upgrade().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod leader_vote_tests {
    use super::*;

    async fn leader(
        dir: &Path,
        peers: Vec<(u64, SocketAddr)>,
    ) -> (Arc<ClusterNode>, watch::Sender<bool>) {
        let (stop, rx) = watch::channel(false);
        let node = ClusterNode::start(
            ClusterConfig {
                node_id: 1,
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                peers,
                state_dir: Some(dir.join("raft")),
            },
            Instance::open_dir(dir.join("db")).unwrap(),
            rx,
        )
        .await
        .unwrap();
        {
            let mut s = node.state.lock().unwrap();
            s.role = ClusterRole::Leader;
            s.current_term = 1;
            node.persist(&s, false).unwrap();
        }
        (node, stop)
    }

    #[tokio::test]
    async fn local_confirmation_closes_the_durable_vote() {
        let dir = std::env::temp_dir().join(format!("pql-vote-{}", std::process::id()));
        let (node, stop) = leader(&dir, vec![]).await;
        let idx = node
            .handle_client_replicate(&[], "master".into(), "SELECT 1".into(), true)
            .await
            .unwrap();
        assert_eq!(node.commit_index(), idx);
        assert_eq!(node.state.lock().unwrap().last_applied, 0);
        let store = node.store.as_ref().unwrap();
        assert!(store.load().is_err());
        assert!(node.compact_to_snapshot().is_err());
        node.finish_local_commit(idx, true).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.last_applied, idx);
        assert!(loaded.log[0].applied_locally);
        let weak = Arc::downgrade(&node);
        stop.send(true).unwrap();
        drop(node);
        for _ in 0..200 {
            if weak.upgrade().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn lost_quorum_never_publishes_a_private_write_or_accepts_a_later_one() {
        let dir = std::env::temp_dir().join(format!("pql-noquorum-{}", std::process::id()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (node, stop) = leader(&dir, vec![(2, addr)]).await;
        drop(listener);
        let instance = node.instance.clone();
        let engine = Engine::new(instance.clone());
        let mut session = engine.open_session("master", "sa").unwrap();
        session.execute_batch("CREATE TABLE t(i INT)").unwrap();
        instance.set_replication_hook(Some(node.clone()));
        tokio::task::spawn_blocking(move || {
            let e = session.execute_batch("INSERT t VALUES(1)").unwrap_err();
            assert!(e.message.contains("quorum"), "{e}");
            assert!(session.execute_batch("INSERT t VALUES(2)").is_err());
            let result = session.execute_batch("SELECT i FROM t").unwrap();
            let pockettsql_types::ExecOutput::ResultSet(rows) = &result[0] else {
                panic!()
            };
            assert!(rows.rows.is_empty());
        })
        .await
        .unwrap();
        assert!(!node.is_leader());
        assert_eq!(node.commit_index(), 0);
        assert_eq!(node.state.lock().unwrap().last_applied, 0);
        assert!(node.store.as_ref().unwrap().load().is_err());
        let weak = Arc::downgrade(&node);
        instance.set_replication_hook(None);
        stop.send(true).unwrap();
        drop((node, engine, instance));
        for _ in 0..200 {
            if weak.upgrade().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
