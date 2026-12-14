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
}

impl LockState {
    fn would_deadlock(&self, requester: u64, blockers: &[u64]) -> bool {
        let mut stack: Vec<u64> = blockers.to_vec();
        let mut visited: HashSet<u64> = HashSet::new();
        while let Some(cur) = stack.pop() {
            if cur == requester {
                return true;
            }
            if !visited.insert(cur) {
                continue;
            }
            if let Some(nexts) = self.wait_for.get(&cur) {
                for &nxt in nexts {
                    if !visited.contains(&nxt) {
                        stack.push(nxt);
                    }
                }
            }
        }
        false
    }
}

pub struct LockManager {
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
            state: Mutex::new(LockState::default()),
            cv: Condvar::new(),
        }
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
            let blockers: Vec<u64> = st
                .holders
                .get(&key)
                .map(|m| {
                    m.iter()
                        .filter(|&(&owner, &held_mode)| {
                            owner != tx_id && !LockMode::compatible(held_mode, mode)
                        })
                        .map(|(&owner, _)| owner)
                        .collect()
                })
                .unwrap_or_default();

            if blockers.is_empty() {
                st.wait_for.remove(&tx_id);
                let bucket = st.holders.entry(key).or_default();
                let new_mode = bucket
                    .get(&tx_id)
                    .map(|&cur| LockMode::strengthen(cur, mode))
                    .unwrap_or(mode);
                bucket.insert(tx_id, new_mode);
                return Ok(());
            }

            if st.would_deadlock(tx_id, &blockers) {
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
                    let still_blocked = st
                        .holders
                        .get(&key)
                        .map(|m| {
                            m.iter()
                                .any(|(&owner, &held)| owner != tx_id && !LockMode::compatible(held, mode))
                        })
                        .unwrap_or(false);
                    if still_blocked {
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
        st.holders.retain(|_, bucket| {
            if bucket.remove(&tx_id).is_some() {
                changed = true;
            }
            !bucket.is_empty()
        });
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
            db_commit_versions: Mutex::new(HashMap::new()),
            row_versions: Mutex::new(HashMap::new()),
            db_flags: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_db_flags(&self, db: &str, allow_snapshot: Option<bool>, rcsi: Option<bool>) {
        if allow_snapshot == Some(true) || rcsi == Some(true) {
            self.any_snapshot_enabled.store(true, Ordering::Release);
        }
        let key = db.to_ascii_lowercase();
        let mut guard = self.db_flags.lock();
        let entry = guard.entry(key).or_insert((false, false));
        if let Some(a) = allow_snapshot {
            entry.0 = a;
        }
        if let Some(r) = rcsi {
            entry.1 = r;
        }
    }

    pub fn db_flags(&self, db: &str) -> (bool, bool) {
        if !self.any_snapshot_enabled.load(Ordering::Relaxed) {
            return (false, false);
        }
        self.db_flags
            .lock()
            .get(&db.to_ascii_lowercase())
            .copied()
            .unwrap_or((false, false))
    }

    pub fn begin_snapshot(&self, db: &str) -> u64 {
        self.any_snapshot_enabled.store(true, Ordering::Release);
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
