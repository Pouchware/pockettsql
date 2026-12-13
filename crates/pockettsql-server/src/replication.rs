use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use pockettsql_catalog::{Instance, ReplicationHook};
use pockettsql_engine::Engine;
use pockettsql_types::SqlError;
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
            last_heartbeat: Instant::now(),
            next_index: HashMap::new(),
            match_index: HashMap::new(),
        }
    }

    fn last_log_index(&self) -> u64 {
        self.log.last().map(|e| e.index).unwrap_or(0)
    }

    fn last_log_term(&self) -> u64 {
        self.log.last().map(|e| e.term).unwrap_or(0)
    }

    fn entry_term(&self, index: u64) -> u64 {
        if index == 0 {
            0
        } else {
            self.log
                .get((index - 1) as usize)
                .map(|e| e.term)
                .unwrap_or(0)
        }
    }
}

struct ApplyItem {
    index: u64,
    db: String,
    sql: String,
    done: Option<oneshot::Sender<()>>,
}

struct ReplicateRequest {
    db: String,
    sql: String,
    reply: oneshot::Sender<Result<(), SqlError>>,
}

pub struct ClusterNode {
    node_id: u64,
    listen_addr: SocketAddr,
    total_nodes: usize,
    is_leader_flag: Arc<AtomicBool>,
    term_atomic: AtomicU64,
    leader_atomic: AtomicU64,
    commit_atomic: AtomicU64,
    state: Arc<Mutex<RaftState>>,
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
        let state = Arc::new(Mutex::new(RaftState::new()));
        let is_leader_flag = Arc::new(AtomicBool::new(false));
        let (rep_tx, mut rep_rx) = mpsc::unbounded_channel::<ReplicateRequest>();
        let (apply_tx, mut apply_rx) = mpsc::unbounded_channel::<ApplyItem>();

        let node = Arc::new(Self {
            node_id: cfg.node_id,
            listen_addr: bound_addr,
            total_nodes,
            is_leader_flag: Arc::clone(&is_leader_flag),
            term_atomic: AtomicU64::new(0),
            leader_atomic: AtomicU64::new(0),
            commit_atomic: AtomicU64::new(0),
            state: Arc::clone(&state),
            rep_tx,
        });

        // Serial applier task for committed entries received from a leader.
        let apply_inst = Arc::clone(&instance);
        tokio::spawn(async move {
            let apply_engine = Engine::new(Arc::clone(&apply_inst));
            while let Some(item) = apply_rx.recv().await {
                let eng = Arc::clone(&apply_engine);
                let db = item.db;
                let sql = item.sql;
                let idx = item.index;
                let res = tokio::task::spawn_blocking(move || {
                    match eng.open_session(&db, "sa") {
                        Ok(mut sess) => {
                            sess.set_replay_mode(true);
                            if let Err(e) = sess.execute_batch(&sql) {
                                warn!(index = idx, error = %e.message, "Follower apply error");
                            }
                        }
                        Err(e) => warn!(index = idx, error = %e.message, "Follower session error"),
                    }
                })
                .await;
                if let Err(e) = res {
                    warn!(index = idx, error = %e, "Follower apply task panicked");
                }
                if let Some(tx) = item.done {
                    let _ = tx.send(());
                }
            }
        });

        // RPC accept loop.
        let rpc_node = Arc::clone(&node);
        let rpc_apply = apply_tx.clone();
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
                                let atx = rpc_apply.clone();
                                tokio::spawn(async move {
                                    let _ = handle_rpc_conn(stream, n, atx).await;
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
            let mut hb_ticker = tokio::time::interval(Duration::from_millis(75));
            let base_timeout_ms = 240 + (coord_node.node_id % 4) * 75;
            loop {
                tokio::select! {
                    _ = coord_shutdown.changed() => {
                        if *coord_shutdown.borrow() {
                            coord_node.is_leader_flag.store(false, Ordering::Release);
                            break;
                        }
                    }
                    Some(req) = rep_rx.recv() => {
                        let res = coord_node.handle_client_replicate(&peers, req.db, req.sql).await;
                        let _ = req.reply.send(res);
                    }
                    _ = hb_ticker.tick() => {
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

        info!(node_id = cfg.node_id, %bound_addr, peers = cfg.peers.len(), "Raft cluster node started");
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

    fn sync_atomics(&self, s: &RaftState) {
        self.is_leader_flag
            .store(s.role == ClusterRole::Leader, Ordering::Release);
        self.term_atomic.store(s.current_term, Ordering::Relaxed);
        self.leader_atomic
            .store(s.leader_id.unwrap_or(0), Ordering::Relaxed);
        self.commit_atomic.store(s.commit_index, Ordering::Relaxed);
    }

    async fn run_election(&self, peers: &[(u64, SocketAddr)]) {
        let (term, last_idx, last_term) = {
            let mut s = self.state.lock().unwrap();
            s.current_term += 1;
            s.role = ClusterRole::Candidate;
            s.voted_for = Some(self.node_id);
            s.leader_id = None;
            s.last_heartbeat = Instant::now();
            self.sync_atomics(&s);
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
                handles.push(tokio::spawn(async move { send_rpc(addr, &p).await }));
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
                            self.sync_atomics(&s);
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
                self.sync_atomics(&s);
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
    ) -> Result<(), SqlError> {
        let target_idx = {
            let mut s = self.state.lock().unwrap();
            if s.role != ClusterRole::Leader {
                return Err(SqlError::new(
                    3906,
                    16,
                    1,
                    format!("Failed to update database \"{db}\" because the database is read-only."),
                ));
            }
            let next_idx = s.last_log_index() + 1;
            let term = s.current_term;
            s.log.push(LogEntry {
                term,
                index: next_idx,
                db,
                sql,
                applied_locally: true,
            });
            s.last_applied = s.last_applied.max(next_idx);
            next_idx
        };

        let quorum = (self.total_nodes / 2) + 1;
        if quorum > 1 {
            for _attempt in 0..8 {
                let acks = self.broadcast_append_entries(peers).await;
                if acks >= quorum {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }

        let committed = {
            let mut s = self.state.lock().unwrap();
            if s.role != ClusterRole::Leader {
                return Err(SqlError::new(
                    3906,
                    16,
                    1,
                    "Leadership lost during replication.",
                ));
            }
            let mut match_count = 1usize;
            for &(pid, _) in peers {
                if s.match_index.get(&pid).copied().unwrap_or(0) >= target_idx {
                    match_count += 1;
                }
            }
            if match_count >= quorum {
                s.commit_index = s.commit_index.max(target_idx);
                self.sync_atomics(&s);
                true
            } else {
                false
            }
        };

        if !committed {
            return Err(SqlError::internal(
                "Failed to replicate write to Raft majority quorum.",
            ));
        }

        // Flush commit_index immediately so followers apply before returning to caller.
        if !peers.is_empty() {
            let _ = self.broadcast_append_entries(peers).await;
        }
        Ok(())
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
            let mut per_peer: Vec<(u64, SocketAddr, u64, u64, String)> = Vec::with_capacity(peers.len());
            for &(pid, addr) in peers {
                let next_idx = s.next_index.get(&pid).copied().unwrap_or(1).max(1);
                let prev_idx = next_idx - 1;
                let prev_term = s.entry_term(prev_idx);
                let entries: Vec<Value> = s
                    .log
                    .iter()
                    .skip(prev_idx as usize)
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
        for (pid, addr, prev_idx, sent_last, payload) in per_peer {
            handles.push(tokio::spawn(async move {
                (pid, prev_idx, sent_last, send_rpc(addr, &payload).await)
            }));
        }

        let mut acks = 1usize;
        for h in handles {
            if let Ok((pid, prev_idx, sent_last, Some(resp))) = h.await {
                let r_term = resp.get("term").and_then(|v| v.as_u64()).unwrap_or(0);
                let ok = resp.get("success").and_then(|v| v.as_bool()).unwrap_or(false);
                if r_term > term {
                    let mut s = self.state.lock().unwrap();
                    if r_term > s.current_term {
                        s.current_term = r_term;
                        s.role = ClusterRole::Follower;
                        s.voted_for = None;
                        s.leader_id = None;
                        self.sync_atomics(&s);
                    }
                    return 0;
                }
                let mut s = self.state.lock().unwrap();
                if ok {
                    let matched = resp
                        .get("match_index")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(sent_last);
                    s.match_index.insert(pid, matched);
                    s.next_index.insert(pid, matched + 1);
                    acks += 1;
                } else {
                    s.next_index.insert(pid, prev_idx.max(1));
                }
            }
        }
        acks
    }
}

impl ReplicationHook for ClusterNode {
    fn is_leader(&self) -> bool {
        self.is_leader_flag.load(Ordering::Acquire)
    }

    fn replicate_write(&self, db: &str, sql: &str) -> Result<(), SqlError> {
        let (tx, rx) = oneshot::channel();
        self.rep_tx
            .send(ReplicateRequest {
                db: db.to_string(),
                sql: sql.to_string(),
                reply: tx,
            })
            .map_err(|_| SqlError::internal("Raft coordinator channel closed."))?;
        rx.blocking_recv()
            .map_err(|_| SqlError::internal("Raft replication response dropped."))?
    }
}

async fn handle_rpc_conn(
    stream: TcpStream,
    node: Arc<ClusterNode>,
    apply_tx: mpsc::UnboundedSender<ApplyItem>,
) -> std::io::Result<()> {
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
    let resp = match msg_type {
        "RequestVote" => {
            let term = msg.get("term").and_then(|v| v.as_u64()).unwrap_or(0);
            let cand_id = msg.get("candidate_id").and_then(|v| v.as_u64()).unwrap_or(0);
            let last_idx = msg.get("last_log_index").and_then(|v| v.as_u64()).unwrap_or(0);
            let last_term = msg.get("last_log_term").and_then(|v| v.as_u64()).unwrap_or(0);

            let mut s = node.state.lock().unwrap();
            if term > s.current_term {
                s.current_term = term;
                s.voted_for = None;
                s.role = ClusterRole::Follower;
                s.leader_id = None;
            }
            let up_to_date = (last_term, last_idx) >= (s.last_log_term(), s.last_log_index());
            let can_vote = s.voted_for.is_none() || s.voted_for == Some(cand_id);
            let grant = term >= s.current_term && can_vote && up_to_date;
            if grant {
                s.voted_for = Some(cand_id);
                s.last_heartbeat = Instant::now();
            }
            node.sync_atomics(&s);
            debug!(
                node_id = node.node_id,
                term = s.current_term,
                cand_id,
                grant,
                "Handled RequestVote"
            );
            json!({ "term": s.current_term, "vote_granted": grant })
        }
        "AppendEntries" => {
            let term = msg.get("term").and_then(|v| v.as_u64()).unwrap_or(0);
            let leader_id = msg.get("leader_id").and_then(|v| v.as_u64()).unwrap_or(0);
            let prev_idx = msg.get("prev_log_index").and_then(|v| v.as_u64()).unwrap_or(0);
            let prev_term = msg.get("prev_log_term").and_then(|v| v.as_u64()).unwrap_or(0);
            let leader_commit = msg.get("leader_commit").and_then(|v| v.as_u64()).unwrap_or(0);
            let entries = msg
                .get("entries")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();

            let (reply_term, success, match_idx, waiters) = {
                let mut s = node.state.lock().unwrap();
                if term < s.current_term {
                    (s.current_term, false, 0, Vec::new())
                } else {
                    if term > s.current_term || s.role != ClusterRole::Follower {
                        s.current_term = term;
                        s.voted_for = None;
                        s.role = ClusterRole::Follower;
                    }
                    s.leader_id = Some(leader_id);
                    s.last_heartbeat = Instant::now();

                    if prev_idx > s.last_log_index() || s.entry_term(prev_idx) != prev_term {
                        node.sync_atomics(&s);
                        (s.current_term, false, s.last_log_index(), Vec::new())
                    } else {
                        for ev in entries {
                            let idx = ev.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
                            let eterm = ev.get("term").and_then(|v| v.as_u64()).unwrap_or(0);
                            let db = ev
                                .get("db")
                                .and_then(|v| v.as_str())
                                .unwrap_or("master")
                                .to_string();
                            let sql = ev
                                .get("sql")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if idx > 0 {
                                let pos = (idx - 1) as usize;
                                if pos < s.log.len() {
                                    if s.log[pos].term != eterm {
                                        s.log.truncate(pos);
                                        s.log.push(LogEntry {
                                            term: eterm,
                                            index: idx,
                                            db,
                                            sql,
                                            applied_locally: false,
                                        });
                                    }
                                } else {
                                    s.log.push(LogEntry {
                                        term: eterm,
                                        index: idx,
                                        db,
                                        sql,
                                        applied_locally: false,
                                    });
                                }
                            }
                        }

                        if leader_commit > s.commit_index {
                            s.commit_index = leader_commit.min(s.last_log_index());
                        }
                        let mut waiters = Vec::new();
                        while s.last_applied < s.commit_index {
                            s.last_applied += 1;
                            let idx = s.last_applied;
                            if let Some(entry) = s.log.get((idx - 1) as usize).cloned()
                                && !entry.applied_locally
                            {
                                let (tx, rx) = oneshot::channel();
                                let _ = apply_tx.send(ApplyItem {
                                    index: entry.index,
                                    db: entry.db,
                                    sql: entry.sql,
                                    done: Some(tx),
                                });
                                waiters.push(rx);
                            }
                        }
                        node.sync_atomics(&s);
                        (s.current_term, true, s.last_log_index(), waiters)
                    }
                }
            };

            for rx in waiters {
                let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
            }
            json!({
                "term": reply_term,
                "success": success,
                "match_index": match_idx,
            })
        }
        _ => json!({ "error": "unknown" }),
    };

    let out = format!("{resp}\n");
    wh.write_all(out.as_bytes()).await?;
    Ok(())
}

async fn send_rpc(addr: SocketAddr, line_json: &str) -> Option<Value> {
    let Ok(Ok(mut stream)) =
        tokio::time::timeout(Duration::from_millis(200), TcpStream::connect(addr)).await
    else {
        return None;
    };
    let line = format!("{line_json}\n");
    if tokio::time::timeout(Duration::from_millis(300), stream.write_all(line.as_bytes()))
        .await
        .is_err()
    {
        return None;
    }
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    match tokio::time::timeout(Duration::from_millis(400), reader.read_line(&mut resp)).await {
        Ok(Ok(n)) if n > 0 => serde_json::from_str::<Value>(resp.trim()).ok(),
        _ => None,
    }
}
