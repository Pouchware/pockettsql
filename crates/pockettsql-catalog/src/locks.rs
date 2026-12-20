use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use pockettsql_types::SqlError;
use parking_lot::{Condvar, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IsolationLevel {
    ReadUncommitted,
    #[default]
    ReadCommitted,
    ReadCommittedSnapshot,
    RepeatableRead,
    Serializable,
    Snapshot,
}

impl IsolationLevel {
    pub fn parse_tsql(raw: &str) -> Option<Self> {
        let norm = raw
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_uppercase();
        match norm.as_str() {
            "READ UNCOMMITTED" | "READUNCOMMITTED" => Some(Self::ReadUncommitted),
            "READ COMMITTED" | "READCOMMITTED" => Some(Self::ReadCommitted),
            "REPEATABLE READ" | "REPEATABLEREAD" => Some(Self::RepeatableRead),
            "SERIALIZABLE" => Some(Self::Serializable),
            "SNAPSHOT" => Some(Self::Snapshot),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    Shared,
    Update,
    Exclusive,
}

impl LockMode {
    fn compatible(a: Self, b: Self) -> bool {
        matches!(
            (a, b),
            (Self::Shared, Self::Shared)
                | (Self::Shared, Self::Update)
                | (Self::Update, Self::Shared)
        )
    }

    fn strengthen(cur: Self, req: Self) -> Self {
        match (cur, req) {
            (Self::Exclusive, _) | (_, Self::Exclusive) => Self::Exclusive,
            (Self::Update, _) | (_, Self::Update) => Self::Update,
            _ => Self::Shared,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LockKey {
    pub db: String,
    pub table_oid: i64,
    pub row_key: Option<String>,
}

impl LockKey {
    pub fn table(db: &str, table_oid: i64) -> Self {
        Self {
            db: db.to_ascii_lowercase(),
            table_oid,
            row_key: None,
        }
    }

    pub fn row(db: &str, table_oid: i64, row_key: impl Into<String>) -> Self {
        Self {
            db: db.to_ascii_lowercase(),
            table_oid,
            row_key: Some(row_key.into()),
        }
    }
}

#[derive(Default)]
struct LockState {
    holders: HashMap<LockKey, HashMap<u64, LockMode>>,
    wait_for: HashMap<u64, HashSet<u64>>,
    priorities: HashMap<u64, i8>,
    victims: HashSet<u64>,
}

impl LockState {
    // A table request overlaps every row. A row request overlaps only the
    // same row and its enclosing table. Use the same test after a timeout.
    fn blockers(&self, tx_id: u64, key: &LockKey, mode: LockMode) -> Vec<u64> {
        let mut owners = Vec::new();
        let mut visit = |bucket: &HashMap<u64, LockMode>| {
            for (&owner, &held) in bucket {
                if owner != tx_id && !LockMode::compatible(held, mode) {
                    owners.push(owner);
                }
            }
        };
        if key.row_key.is_some() {
            if let Some(bucket) = self.holders.get(key) {
                visit(bucket);
            }
            if let Some(bucket) = self.holders.get(&LockKey::table(&key.db, key.table_oid)) {
                visit(bucket);
            }
        } else {
            for (held, bucket) in &self.holders {
                if held.table_oid == key.table_oid && held.db == key.db {
                    visit(bucket);
                }
            }
        }
        owners
    }


    fn deadlock_cycle_participants(&self, requester: u64, blockers: &[u64]) -> Option<Vec<u64>> {
        // BFS from blockers to see if `requester` is reachable; reconstruct cycle participants.
        let mut parent: HashMap<u64, u64> = HashMap::new();
        let mut queue: std::collections::VecDeque<u64> = std::collections::VecDeque::new();
        for &b in blockers {
            if b == requester {
                return Some(vec![requester]);
            }
            if let std::collections::hash_map::Entry::Vacant(e) = parent.entry(b) {
                e.insert(requester);
                queue.push_back(b);
            }
        }
        while let Some(cur) = queue.pop_front() {
            if let Some(nexts) = self.wait_for.get(&cur) {
                for &nxt in nexts {
                    if nxt == requester {
                        let mut cycle = vec![requester];
                        let mut trace = cur;
                        while trace != requester {
                            cycle.push(trace);
                            match parent.get(&trace) {
                                Some(&p) => trace = p,
                                None => break,
                            }
                        }
                        return Some(cycle);
                    }
                    if let std::collections::hash_map::Entry::Vacant(e) = parent.entry(nxt) {
                        e.insert(cur);
                        queue.push_back(nxt);
                    }
                }
            }
        }
        None
    }

    fn pick_deadlock_victim(&self, requester: u64, cycle: &[u64]) -> u64 {
        let req_prio = self.priorities.get(&requester).copied().unwrap_or(0);
        let mut victim = requester;
        let mut lowest = req_prio;
        for &sid in cycle {
            let p = self.priorities.get(&sid).copied().unwrap_or(0);
            if p < lowest {
                lowest = p;
                victim = sid;
            }
        }
        victim
    }
}

pub struct LockManager {
    occupied: AtomicBool,
    state: Mutex<LockState>,
    cv: Condvar,
}

impl Default for LockManager {
    fn default() -> Self {
        Self::new()
    }
}

impl LockManager {
    pub fn new() -> Self {
        Self {
            occupied: AtomicBool::new(false),
            state: Mutex::new(LockState::default()),
            cv: Condvar::new(),
        }
    }

    pub fn has_holders(&self) -> bool {
        self.occupied.load(Ordering::Acquire)
    }

    pub fn set_session_priority(&self, session_id: u64, priority: i8) {
        self.state.lock().priorities.insert(session_id, priority);
    }

    pub fn clear_session(&self, session_id: u64) {
        let mut st = self.state.lock();
        st.priorities.remove(&session_id);
        st.victims.remove(&session_id);
    }

    pub fn acquire(
        &self,
        tx_id: u64,
        key: LockKey,
        mode: LockMode,
        timeout_ms: i64,
    ) -> Result<(), SqlError> {
        let deadline = if timeout_ms < 0 {
            None
        } else {
            Some(Instant::now() + Duration::from_millis(timeout_ms as u64))
        };

        let mut st = self.state.lock();
        loop {
            if st.victims.remove(&tx_id) {
                st.wait_for.remove(&tx_id);
                self.cv.notify_all();
                return Err(SqlError::new(
                    1205,
                    13,
                    51,
                    format!(
                        "Transaction (Process ID {tx_id}) was deadlocked on lock resources with another process and has been chosen as the deadlock victim. Rerun the transaction."
                    ),
                ));
            }
            let blockers = st.blockers(tx_id, &key, mode);
            if blockers.is_empty() {
                st.wait_for.remove(&tx_id);
                let bucket = st.holders.entry(key).or_default();
                let new_mode = bucket
                    .get(&tx_id)
                    .map(|&cur| LockMode::strengthen(cur, mode))
                    .unwrap_or(mode);
                bucket.insert(tx_id, new_mode);
                self.occupied.store(true, Ordering::Release);
                return Ok(());
            }

            if let Some(cycle) = st.deadlock_cycle_participants(tx_id, &blockers) {
                let victim = st.pick_deadlock_victim(tx_id, &cycle);
                if victim == tx_id {
                    st.wait_for.remove(&tx_id);
                    self.cv.notify_all();
                    return Err(SqlError::new(
                        1205,
                        13,
                        51,
                        format!(
                            "Transaction (Process ID {tx_id}) was deadlocked on lock resources with another process and has been chosen as the deadlock victim. Rerun the transaction."
                        ),
                    ));
                }
                st.victims.insert(victim);
                st.wait_for.remove(&victim);
                self.cv.notify_all();
            }

            st.wait_for.insert(tx_id, blockers.into_iter().collect());

            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    st.wait_for.remove(&tx_id);
                    return Err(SqlError::new(
                        1222,
                        16,
                        51,
                        "Lock request time out period exceeded.",
                    ));
                }
                let res = self.cv.wait_until(&mut st, dl);
                if res.timed_out() {
                    if st.victims.remove(&tx_id) {
                        st.wait_for.remove(&tx_id);
                        self.cv.notify_all();
                        return Err(SqlError::new(
                            1205,
                            13,
                            51,
                            format!(
                                "Transaction (Process ID {tx_id}) was deadlocked on lock resources with another process and has been chosen as the deadlock victim. Rerun the transaction."
                            ),
                        ));
                    }
                    if !st.blockers(tx_id, &key, mode).is_empty() {
                        st.wait_for.remove(&tx_id);
                        return Err(SqlError::new(
                            1222,
                            16,
                            51,
                            "Lock request time out period exceeded.",
                        ));
                    }
                }
            } else {
                self.cv.wait(&mut st);
            }
        }
    }

    pub fn release_all(&self, tx_id: u64) {
        let mut st = self.state.lock();
        let mut changed = st.wait_for.remove(&tx_id).is_some();
        st.victims.remove(&tx_id);
        st.holders.retain(|_, bucket| {
            if bucket.remove(&tx_id).is_some() {
                changed = true;
            }
            !bucket.is_empty()
        });
        self.occupied.store(!st.holders.is_empty(), Ordering::Release);
        for edge_set in st.wait_for.values_mut() {
            if edge_set.remove(&tx_id) {
                changed = true;
            }
        }
        if changed {
            self.cv.notify_all();
        }
    }

    pub fn active_locks_snapshot(&self) -> Vec<(u64, String, i64, Option<String>, &'static str)> {
        let st = self.state.lock();
        let mut out = Vec::new();
        for (key, holders) in &st.holders {
            for (&tx_id, &mode) in holders {
                let mstr = match mode {
                    LockMode::Shared => "S",
                    LockMode::Update => "U",
                    LockMode::Exclusive => "X",
                };
                out.push((
                    tx_id,
                    key.db.clone(),
                    key.table_oid,
                    key.row_key.clone(),
                    mstr,
                ));
            }
        }
        out
    }
}

pub struct SnapshotManager {
    commit_seq: AtomicU64,
    any_snapshot_enabled: AtomicBool,
    /// Set to `true` only once a session actually starts a snapshot/RCSI transaction via
    /// `begin_snapshot`. While `false`, autocommit `UPDATE`/`DELETE` statements can safely use
    /// the batched `WriteCoordinator` (Natural Group Commit) without bypassing it on `master`/
    /// `msdb` (which default to `ALLOW_SNAPSHOT_ISOLATION = ON`).
    snapshot_tx_used: AtomicBool,
    db_commit_versions: Mutex<HashMap<String, u64>>,
    row_versions: Mutex<HashMap<(String, i64, String), u64>>,
    db_flags: Mutex<HashMap<String, (bool, bool)>>,
}

impl Default for SnapshotManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapshotManager {
    pub fn new() -> Self {
        Self {
            commit_seq: AtomicU64::new(1),
            any_snapshot_enabled: AtomicBool::new(false),
            snapshot_tx_used: AtomicBool::new(false),
            db_commit_versions: Mutex::new(HashMap::new()),
            row_versions: Mutex::new(HashMap::new()),
            db_flags: Mutex::new(HashMap::new()),
        }
    }

    /// Returns `true` if any session has started a snapshot/RCSI transaction in this instance.
    #[inline]
    pub fn has_snapshot_activity(&self) -> bool {
        self.snapshot_tx_used.load(Ordering::Relaxed)
    }

    pub fn set_db_flags(&self, db: &str, allow_snapshot: Option<bool>, rcsi: Option<bool>) {
        self.any_snapshot_enabled.store(true, Ordering::Release);
        let key = db.to_ascii_lowercase();
        let default_flags = if key == "master" || key == "msdb" {
            (true, false)
        } else {
            (false, false)
        };
        let mut guard = self.db_flags.lock();
        let entry = guard.entry(key).or_insert(default_flags);
        if let Some(a) = allow_snapshot {
            entry.0 = a;
        }
        if let Some(r) = rcsi {
            entry.1 = r;
        }
    }

    pub fn db_flags(&self, db: &str) -> (bool, bool) {
        let default_allow = db.eq_ignore_ascii_case("master") || db.eq_ignore_ascii_case("msdb");
        if !self.any_snapshot_enabled.load(Ordering::Relaxed) {
            return (default_allow, false);
        }
        self.db_flags
            .lock()
            .get(&db.to_ascii_lowercase())
            .copied()
            .unwrap_or((default_allow, false))
    }

    pub fn begin_snapshot(&self, db: &str) -> u64 {
        self.any_snapshot_enabled.store(true, Ordering::Release);
        self.snapshot_tx_used.store(true, Ordering::Release);
        let key = db.to_ascii_lowercase();
        *self
            .db_commit_versions
            .lock()
            .entry(key)
            .or_insert_with(|| self.commit_seq.load(Ordering::Acquire))
    }

    pub fn check_write_conflict(
        &self,
        db: &str,
        table_oid: i64,
        row_key: &str,
        tx_snapshot_ver: u64,
        table_name: &str,
    ) -> Result<(), SqlError> {
        let key = (db.to_ascii_lowercase(), table_oid, row_key.to_string());
        if let Some(&last_ver) = self.row_versions.lock().get(&key)
            && last_ver > tx_snapshot_ver
        {
            return Err(SqlError::new(
                3960,
                16,
                2,
                format!(
                    "Snapshot isolation transaction aborted due to update conflict. You cannot use snapshot isolation to access table '{table_name}' directly or indirectly in database '{db}' to update, delete, or modify the row that has been modified or deleted by another transaction. Retry the transaction."
                ),
            ));
        }
        Ok(())
    }

    pub fn record_commit(&self, db: &str, touched_rows: &[(i64, String)]) -> u64 {
        if !self.any_snapshot_enabled.load(Ordering::Relaxed) {
            return self.commit_seq.fetch_add(1, Ordering::Relaxed) + 1;
        }
        let ver = self.commit_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let db_key = db.to_ascii_lowercase();
        self.db_commit_versions.lock().insert(db_key.clone(), ver);
        if !touched_rows.is_empty() {
            let mut rv = self.row_versions.lock();
            if rv.len() > 200_000 {
                rv.clear();
            }
            for (oid, rk) in touched_rows {
                rv.insert((db_key.clone(), *oid, rk.clone()), ver);
            }
        }
        ver
    }
}
