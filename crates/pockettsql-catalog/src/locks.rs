use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use pockettsql_types::SqlError;
use parking_lot::{Condvar, Mutex};

/// Lightweight single-reader gate for compiled fast-path SELECTs.
///
/// The owning session publishes `reading = true` with `SeqCst` before checking
/// `LockManager::has_holders_seqcst()`, while DDL (`begin_schema_change`) publishes
/// `occupied = true` with `SeqCst` before draining each registered gate.
/// Aligned to 128 bytes so per-session gates never false-share cache lines on
/// multi-core Apple Silicon or x86_64 systems.
#[repr(align(128))]
#[derive(Default)]
pub struct ReaderGate {
    reading: AtomicBool,
    draining: AtomicUsize,
    mu: Mutex<()>,
    cv: Condvar,
}

pub struct ReaderGateGuard<'a> {
    gate: &'a ReaderGate,
}

impl ReaderGate {
    #[inline]
    pub fn read(&self) -> ReaderGateGuard<'_> {
        self.reading.store(true, Ordering::SeqCst);
        ReaderGateGuard { gate: self }
    }

    #[inline(always)]
    pub fn try_read(&self) -> Option<ReaderGateGuard<'_>> {
        if self.draining.load(Ordering::Relaxed) != 0 {
            return None;
        }
        self.reading.store(true, Ordering::SeqCst);
        Some(ReaderGateGuard { gate: self })
    }
    #[cold]
    #[inline(never)]
    fn notify_drain(&self) {
        let _mu = self.mu.lock();
        self.cv.notify_all();
    }
}

impl Drop for ReaderGateGuard<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        self.gate.reading.store(false, Ordering::Release);
        if self.gate.draining.load(Ordering::Relaxed) != 0 {
            self.gate.notify_drain();
        }
    }
}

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
    /// On a table, by a session that locks some of its rows.
    IntentShared,
    IntentExclusive,
    Shared,
    SharedIntentExclusive,
    Update,
    Exclusive,
    /// On the gap of a table, by a session that has added rows.
    Insert,
    /// Pre-bind wait only. Never retained as a transaction data lock.
    SchemaProbe,
    SchemaModification(usize),
}

impl LockMode {
    fn name(self) -> &'static str {
        match self {
            Self::IntentShared => "IS",
            Self::IntentExclusive => "IX",
            Self::Shared => "S",
            Self::SharedIntentExclusive => "SIX",
            Self::Update => "U",
            Self::Exclusive | Self::Insert => "X",
            Self::SchemaModification(_) => "Sch-M",
            Self::SchemaProbe => "Sch-S",
        }
    }

    fn compatible(a: Self, b: Self) -> bool {
        use LockMode::{Insert, IntentExclusive, IntentShared, Shared, SharedIntentExclusive, Update};
        matches!((a, b),
            (IntentShared, IntentShared | IntentExclusive | Shared | SharedIntentExclusive | Update)
            | (IntentExclusive | Shared | SharedIntentExclusive | Update, IntentShared)
            | (IntentExclusive, IntentExclusive)
            | (Shared, Shared | Update)
            | (Update, Shared)
            | (Insert, Insert))
    }

    fn strengthen(cur: Self, req: Self) -> Self {
        use LockMode::{Exclusive, Insert, IntentExclusive, IntentShared, SchemaModification, Shared, SharedIntentExclusive, Update};
        match (cur, req) {
            (SchemaModification(depth), _) | (_, SchemaModification(depth)) => SchemaModification(depth),
            (a, b) if a == b => a,
            (IntentShared, other) | (other, IntentShared) => other,
            (IntentExclusive | SharedIntentExclusive, Shared | IntentExclusive | SharedIntentExclusive)
            | (Shared, IntentExclusive | SharedIntentExclusive) => SharedIntentExclusive,
            (Shared, Update) | (Update, Shared) => Update,
            // A range that the session has locked and has added rows to.
            (Insert, _) | (_, Insert) => Exclusive,
            _ => Exclusive,
        }
    }

    /// The lock on the table that a lock on one of its rows needs.
    #[must_use]
    pub fn intent(self) -> Self {
        if self == Self::Shared { Self::IntentShared } else { Self::IntentExclusive }
    }
}

/// Every row that a statement scans.
const EVERY_ROW: &str = "*";
/// The space between the rows, where new rows go.
const GAP: &str = "+";
/// No object has this number. SQL Server has no such lock, so no view shows it.
const WRITER: i64 = i64::MIN + 1;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LockKey {
    pub db: String,
    pub table_oid: i64,
    pub row_key: Option<String>,
}

impl LockKey {
    // Object IDs cannot be resolved while the catalog itself is locked.
    // Reserve a separate namespace for name-based DDL coordination.
    pub fn schema(db: &str, schema: &str, table: &str) -> Self {
        Self::row(db, i64::MIN, format!("{}:{}{}", schema.len(),
            schema.to_ascii_lowercase(), table.to_ascii_lowercase()))
    }

    pub fn table(db: &str, table_oid: i64) -> Self {
        Self {
            db: db.to_ascii_lowercase(),
            table_oid,
            row_key: None,
        }
    }

    /// The only writer that SQLite admits to the file of a database.
    pub fn writer(db: &str) -> Self {
        Self::table(db, WRITER)
    }

    pub fn every_row(db: &str, table_oid: i64) -> Self {
        Self::row(db, table_oid, EVERY_ROW)
    }

    /// Without the space between two rows, a lock on a range is a lock on all
    /// of the gaps of its table.
    pub fn gap(db: &str, table_oid: i64) -> Self {
        Self::row(db, table_oid, GAP)
    }

    pub fn row(db: &str, table_oid: i64, row_key: impl Into<String>) -> Self {
        Self {
            db: db.to_ascii_lowercase(),
            table_oid,
            row_key: Some(row_key.into()),
        }
    }
}

struct Waiter {
    blockers: HashSet<u64>,
    key: LockKey,
    mode: LockMode,
    since: Instant,
    gives_way: bool,
}

/// The rows that READPAST does not read.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LockedRows {
    pub every: bool,
    pub rows: HashSet<i64>,
}

/// A lock that a session has or waits for.
#[derive(Debug, Clone)]
pub struct LockRequest {
    pub session: u64,
    pub database: String,
    /// Unknown for the name of an object that does not exist yet.
    pub object: Option<i64>,
    pub row: Option<String>,
    pub mode: &'static str,
    /// How long it has waited, or `None` for a lock that is held.
    pub waited: Option<Duration>,
    pub blocker: u64,
    pub blocker_mode: &'static str,
}

impl LockRequest {
    /// SQL Server shows a hash of the key in this form.
    pub fn description(&self) -> String {
        let Some(row) = &self.row else { return String::new() };
        let hash = row.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte|
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3));
        format!("({:012x})", hash >> 16)
    }
}

#[derive(Default)]
struct LockState {
    holders: HashMap<LockKey, HashMap<u64, LockMode>>,
    // Only active schema changes need a name-to-object mapping. Ordinary
    // row requests never scan the full set of held row locks.
    schema_objects: HashMap<LockKey, i64>,
    read_gates: HashMap<LockKey, Vec<std::sync::Weak<ReaderGate>>>,
    wait_for: HashMap<u64, Waiter>,
    priorities: HashMap<u64, i8>,
    victims: HashSet<u64>,
}

impl LockState {
    fn describe(&self, session: u64, key: &LockKey, mode: LockMode) -> LockRequest {
        // The key of a name has the lowest number and the name as its row.
        let (object, row) = if key.table_oid == i64::MIN {
            (self.schema_objects.get(key).copied(), None)
        } else {
            (Some(key.table_oid), key.row_key.clone())
        };
        LockRequest { session, database: key.db.clone(), object, row, mode: mode.name(), waited: None, blocker: 0, blocker_mode: "" }
    }

    fn prune_schema_objects(&mut self) {
        self.schema_objects.retain(|key, _| self.holders.contains_key(key));
    }

    // A row has an intent lock on its table, so a table request does not look
    // at rows. A scan overlaps every row. Use the same test after a timeout.
    fn blockers(&self, tx_id: u64, key: &LockKey, mode: LockMode, schema_oid: Option<i64>) -> Vec<u64> {
        let mut owners = Vec::new();
        let mut visit = |bucket: &HashMap<u64, LockMode>| {
            for (&owner, &held) in bucket {
                if owner != tx_id && !LockMode::compatible(held, mode) {
                    owners.push(owner);
                }
            }
        };
        if let Some(bucket) = self.holders.get(key) {
            visit(bucket);
        }
        match key.row_key.as_deref() {
            None | Some(GAP) => {}
            Some(EVERY_ROW) => for (held, bucket) in &self.holders {
                if held.table_oid != key.table_oid || held.db != key.db {
                    continue;
                }
                match held.row_key.as_deref() {
                    None | Some(EVERY_ROW) => {}
                    // A locked gap stops only new rows. A scan stops at rows
                    // that another session has added.
                    Some(GAP) => {
                        let added = bucket.iter().filter(|(_, held)| matches!(held, LockMode::Insert | LockMode::Exclusive))
                            .map(|(&owner, _)| (owner, LockMode::Exclusive)).collect();
                        visit(&added);
                    }
                    Some(_) => visit(bucket),
                }
            },
            Some(_) => if let Some(bucket) = self.holders.get(&LockKey::every_row(&key.db, key.table_oid)) {
                visit(bucket);
            },
        }
        if let Some(oid) = schema_oid {
            // Sch-M conflicts with data locks even when only one row is held.
            for (held, bucket) in &self.holders {
                if held.db == key.db && held.table_oid == oid {
                    visit(bucket);
                }
            }
        } else if !self.schema_objects.is_empty() {
            // A DDL request may have won the race after the name probe.
            for (name, oid) in &self.schema_objects {
                if name.db == key.db && *oid == key.table_oid {
                    visit(&self.holders[name]);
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
                for &nxt in &nexts.blockers {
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

    fn pick_deadlock_victim(&self, requester: u64, gives_way: bool, cycle: &[u64]) -> u64 {
        if gives_way {
            return requester;
        }
        if let Some(&session) = cycle.iter().find(|session| self.wait_for.get(session).is_some_and(|w| w.gives_way)) {
            return session;
        }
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

/// One deadline covers both logical locks and active compiled readers.
/// Cancellation is independent of SQLite's interrupt mechanism.
#[derive(Clone, Copy)]
pub struct LockWait<'a> {
    deadline: Option<Instant>,
    cancel: Option<&'a AtomicBool>,
    gives_way: bool,
}

impl From<i64> for LockWait<'_> {
    fn from(ms: i64) -> Self {
        Self {
            deadline: (ms >= 0).then(|| Instant::now() + Duration::from_millis(ms as u64)),
            cancel: None,
            gives_way: false,
        }
    }
}

impl<'a> LockWait<'a> {
    pub fn interruptible(ms: i64, cancel: &'a AtomicBool) -> Self {
        Self { cancel: Some(cancel), ..Self::from(ms) }
    }

    /// The session can go on after a deadlock without an error for the client,
    /// so it is the first victim.
    #[must_use]
    pub fn giving_way(self, gives_way: bool) -> Self {
        Self { gives_way, ..self }
    }

    fn cancelled(self) -> bool {
        self.cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn expired(self) -> bool {
        self.deadline.is_some_and(|at| Instant::now() >= at)
    }

    // External interrupt handles can set the flag without notifying the CV.
    // Only blocked interruptible requests need periodic wakeups.
    fn next_wait(self) -> Option<Duration> {
        let left = self.deadline.map(|at| at.saturating_duration_since(Instant::now()));
        if self.cancel.is_some() {
            let poll = Duration::from_millis(10);
            Some(left.map_or(poll, |d| d.min(poll)))
        } else {
            left
        }
    }

    fn drain(self, gate: &ReaderGate) -> Result<(), SqlError> {
        struct DrainGuard<'a>(&'a ReaderGate);
        impl Drop for DrainGuard<'_> {
            fn drop(&mut self) {
                self.0.draining.fetch_sub(1, Ordering::Release);
            }
        }
        gate.draining.fetch_add(1, Ordering::SeqCst);
        let _dg = DrainGuard(gate);
        if !gate.reading.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut mu = gate.mu.lock();
        loop {
            if !gate.reading.load(Ordering::SeqCst) {
                return Ok(());
            }
            if self.cancelled() {
                return Err(SqlError::cancelled());
            }
            if let Some(delay) = self.next_wait() {
                if delay.is_zero() || self.expired() {
                    return Err(SqlError::lock_timeout(true)
                        .with_origin(pockettsql_types::error::ErrorOrigin::SchemaChangeTimeout));
                }
                gate.cv.wait_for(&mut mu, delay.min(Duration::from_micros(50)));
                if !gate.reading.load(Ordering::SeqCst) {
                    return Ok(());
                }
                if self.expired() {
                    return Err(SqlError::lock_timeout(true)
                        .with_origin(pockettsql_types::error::ErrorOrigin::SchemaChangeTimeout));
                }
            } else {
                gate.cv.wait_for(&mut mu, Duration::from_micros(50));
            }
        }
    }
}

pub struct LockManager {
    occupied: AtomicBool,
    releases: AtomicU64,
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
            releases: AtomicU64::new(0),
            state: Mutex::new(LockState::default()),
            cv: Condvar::new(),
        }
    }

    #[inline]
    pub fn has_holders(&self) -> bool {
        self.occupied.load(Ordering::Acquire)
    }

    #[inline]
    pub fn has_holders_seqcst(&self) -> bool {
        self.occupied.load(Ordering::SeqCst)
    }

    /// Changes when a session gives its locks back. Rows that were read before
    /// can be others since then.
    pub fn releases(&self) -> u64 {
        self.releases.load(Ordering::Acquire)
    }

    pub fn set_session_priority(&self, session_id: u64, priority: i8) {
        self.state.lock().priorities.insert(session_id, priority);
    }

    pub fn clear_session(&self, session_id: u64) {
        let mut st = self.state.lock();
        st.priorities.remove(&session_id);
        st.victims.remove(&session_id);
    }

    pub fn acquire<'a>(
        &self,
        tx_id: u64,
        key: LockKey,
        mode: LockMode,
        wait: impl Into<LockWait<'a>>,
    ) -> Result<(), SqlError> {
        self.acquire_new(tx_id, key, mode, wait.into(), None, mode != LockMode::SchemaProbe).map(|_| ())
    }

    /// Wait until the lock is possible, but do not keep it. Return whether
    /// another session was in the way.
    pub fn pass<'a>(&self, tx_id: u64, key: LockKey, mode: LockMode, wait: impl Into<LockWait<'a>>) -> Result<bool, SqlError> {
        self.request(tx_id, key, mode, wait.into(), None, false).map(|(_, waited)| waited)
    }

    /// Keep the lock. Return whether another session was in the way.
    pub fn hold<'a>(&self, tx_id: u64, key: LockKey, mode: LockMode, wait: impl Into<LockWait<'a>>) -> Result<bool, SqlError> {
        self.request(tx_id, key, mode, wait.into(), None, true).map(|(_, waited)| waited)
    }

    pub fn has(&self, session: u64, key: &LockKey) -> bool {
        self.state.lock().holders.get(key).is_some_and(|bucket| bucket.contains_key(&session))
    }

    pub fn others_have_locks(&self, session: u64) -> bool {
        self.has_holders() && self.state.lock().holders.values().any(|bucket| bucket.keys().any(|&owner| owner != session))
    }

    pub fn release(&self, session: u64, key: &LockKey) {
        let mut state = self.state.lock();
        if let Some(bucket) = state.holders.get_mut(key) {
            bucket.remove(&session);
            if bucket.is_empty() {
                state.holders.remove(key);
            }
        }
        // The others have not looked again yet, and must not seem to wait.
        for waiter in state.wait_for.values_mut().filter(|w| w.key == *key) {
            waiter.blockers.remove(&session);
        }
        self.occupied.store(!state.holders.is_empty(), Ordering::Release);
        self.cv.notify_all();
    }

    /// The rows of a table that a session cannot lock now.
    pub fn locked_rows(&self, tx_id: u64, db: &str, table_oid: i64, mode: LockMode) -> LockedRows {
        let state = self.state.lock();
        let mut found = LockedRows::default();
        for (key, bucket) in &state.holders {
            if key.table_oid != table_oid || !key.db.eq_ignore_ascii_case(db)
                || bucket.iter().all(|(&owner, &held)| owner == tx_id || LockMode::compatible(held, mode))
            {
                continue;
            }
            match key.row_key.as_deref() {
                Some(EVERY_ROW) => found.every = true,
                Some(row) => found.rows.extend(row.parse::<i64>().ok()),
                None => {}
            }
        }
        found
    }

    /// A session-local cached statement owns one gate across all its
    /// dependencies. Readers never compete on a shared table cache line.
    pub fn register_reader(&self, keys: &[LockKey]) -> Option<Arc<ReaderGate>> {
        if keys.is_empty() {
            return None;
        }
        let gate = Arc::new(ReaderGate::default());
        let mut state = self.state.lock();
        let map = &mut state.read_gates;
        if map.len() >= 1024 && map.len() == map.capacity() {
            map.retain(|_, readers| readers.iter().any(|g| g.strong_count() > 0));
        }
        for key in keys {
            let readers = map.entry(key.clone()).or_default();
            if readers.len() == readers.capacity() {
                readers.retain(|g| g.strong_count() > 0);
            }
            readers.push(Arc::downgrade(&gate));
        }
        Some(gate)
    }

    /// Returns a release token only for a newly acquired name. A failed
    /// nested DDL must never unlock a prior change by the same transaction.
    pub fn begin_schema_change<'a>(
        &self, tx_id: u64, key: LockKey, depth: usize, wait: impl Into<LockWait<'a>>, schema_oid: Option<i64>,
    ) -> Result<Option<LockKey>, SqlError> {
        let wait = wait.into();
        let new = self.acquire_new(tx_id, key.clone(), LockMode::SchemaModification(depth), wait, schema_oid, true)?;
        if !new {
            return Ok(None);
        }
        // Publishing ownership first bars new compiled readers. Drain prior
        // executions without holding the lock manager mutex. Both waits
        // consume the same timeout budget.
        let readers: Vec<_> = self.state.lock().read_gates.get(&key)
            .into_iter().flatten().filter_map(std::sync::Weak::upgrade).collect();
        for gate in readers {
            if let Err(error) = wait.drain(&gate) {
                self.release_schema_change(tx_id, key);
                return Err(error);
            }
        }
        Ok(Some(key))
    }

    pub fn release_schema_change(&self, tx_id: u64, key: LockKey) {
        let mut st = self.state.lock();
        if let Some(bucket) = st.holders.get_mut(&key)
            && matches!(bucket.get(&tx_id), Some(LockMode::SchemaModification(_)))
        {
            bucket.remove(&tx_id);
            if bucket.is_empty() {
                st.holders.remove(&key);
                st.schema_objects.remove(&key);
            }
            self.occupied.store(!st.holders.is_empty(), Ordering::Release);
            self.cv.notify_all();
        }
    }

    fn acquire_new(
        &self, tx_id: u64, key: LockKey, mode: LockMode, wait: LockWait<'_>, schema_oid: Option<i64>, keep: bool,
    ) -> Result<bool, SqlError> {
        self.request(tx_id, key, mode, wait, schema_oid, keep).map(|(new, _)| new)
    }

    /// Whether the session did not have the lock, and whether it had to wait.
    fn request(
        &self, tx_id: u64, key: LockKey, mode: LockMode, wait: LockWait<'_>, schema_oid: Option<i64>, keep: bool,
    ) -> Result<(bool, bool), SqlError> {
        let schema = matches!(mode, LockMode::SchemaProbe | LockMode::SchemaModification(_));
        let mut waited = false;
        let mut st = self.state.lock();
        loop {
            if wait.cancelled() {
                st.wait_for.remove(&tx_id);
                st.victims.remove(&tx_id);
                let error = SqlError::cancelled();
                return Err(if mode == LockMode::SchemaProbe {
                    error.with_origin(pockettsql_types::error::ErrorOrigin::SchemaAttention)
                } else {
                    error
                });
            }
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
            let blockers = st.blockers(tx_id, &key, mode, schema_oid);
            if blockers.is_empty() {
                st.wait_for.remove(&tx_id);
                if !keep {
                    return Ok((false, waited));
                }
                if let Some(oid) = schema_oid {
                    st.schema_objects.insert(key.clone(), oid);
                }
                let bucket = st.holders.entry(key).or_default();
                let new_mode = bucket
                    .get(&tx_id)
                    .map(|&cur| LockMode::strengthen(cur, mode))
                    .unwrap_or(mode);
                let new = bucket.insert(tx_id, new_mode).is_none();
                self.occupied.store(true, Ordering::SeqCst);
                return Ok((new, waited));
            }

            if let Some(cycle) = st.deadlock_cycle_participants(tx_id, &blockers) {
                let victim = st.pick_deadlock_victim(tx_id, wait.gives_way, &cycle);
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

            waited = true;
            let blockers = blockers.into_iter().collect();
            match st.wait_for.get_mut(&tx_id) {
                Some(waiter) => waiter.blockers = blockers,
                None => {
                    st.wait_for.insert(tx_id, Waiter { blockers, key: key.clone(), mode, since: Instant::now(), gives_way: wait.gives_way });
                }
            }

            if wait.expired() {
                st.wait_for.remove(&tx_id);
                let err = SqlError::lock_timeout(schema);
                use pockettsql_types::error::ErrorOrigin;
                return Err(match mode {
                    LockMode::SchemaProbe => err.with_origin(ErrorOrigin::SchemaProbeTimeout { local_binding: true }),
                    LockMode::SchemaModification(_) => err.with_origin(ErrorOrigin::SchemaChangeTimeout),
                    _ => err,
                });
            }
            if let Some(delay) = wait.next_wait() {
                self.cv.wait_for(&mut st, delay);
            } else {
                self.cv.wait(&mut st);
            }
        }
    }

    pub fn rollback_schema_locks(&self, tx_id: u64, slot: usize) {
        let mut st = self.state.lock();
        st.holders.retain(|_, bucket| {
            if matches!(bucket.get(&tx_id), Some(LockMode::SchemaModification(depth)) if *depth > slot) {
                bucket.remove(&tx_id);
            }
            !bucket.is_empty()
        });
        st.prune_schema_objects();
        self.occupied.store(!st.holders.is_empty(), Ordering::Release);
        self.cv.notify_all();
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
        st.prune_schema_objects();
        self.occupied.store(!st.holders.is_empty(), Ordering::Release);
        for waiter in st.wait_for.values_mut() {
            if waiter.blockers.remove(&tx_id) {
                changed = true;
            }
        }
        if changed {
            self.releases.fetch_add(1, Ordering::AcqRel);
            self.cv.notify_all();
        }
    }

    /// The locks that are held.
    pub fn held(&self) -> Vec<LockRequest> {
        let state = self.state.lock();
        let mut found: Vec<_> = state.holders.iter().filter(|(key, _)| key.table_oid != WRITER)
            .flat_map(|(key, holders)| holders.iter().map(|(&session, &mode)| state.describe(session, key, mode)))
            .collect();
        found.sort_by_key(|lock| (lock.session, lock.object, lock.row.is_some()));
        found
    }

    /// The locks that sessions wait for.
    pub fn waiting(&self) -> Vec<LockRequest> {
        let state = self.state.lock();
        state.wait_for.iter().filter(|(_, waiter)| waiter.key.table_oid != WRITER).filter_map(|(&session, waiter)| {
            let mut lock = state.describe(session, &waiter.key, waiter.mode);
            lock.waited = Some(waiter.since.elapsed());
            lock.blocker = waiter.blockers.iter().copied().min()?;
            let holds = |key: &LockKey| state.holders.get(key).and_then(|bucket| bucket.get(&lock.blocker));
            lock.blocker_mode = holds(&waiter.key)
                .or_else(|| holds(&LockKey::every_row(&waiter.key.db, waiter.key.table_oid)))
                .or_else(|| holds(&LockKey::table(&waiter.key.db, waiter.key.table_oid)))
                .map_or("X", |mode| mode.name());
            Some(lock)
        }).collect()
    }

    pub fn active_locks_snapshot(&self) -> Vec<(u64, String, i64, Option<String>, &'static str)> {
        let st = self.state.lock();
        let mut out = Vec::new();
        for (key, holders) in &st.holders {
            for (&tx_id, &mode) in holders {
                out.push((
                    tx_id,
                    key.db.clone(),
                    key.table_oid,
                    key.row_key.clone(),
                    mode.name(),
                ));
            }
        }
        out
    }
}

#[derive(Default)]
struct VersionHistory {
    readers: BTreeMap<u64, usize>,
    rows: HashMap<(String, i64, String), u64>,
    pruned_through: u64,
}

// A snapshot owns its retention pin. Dropping a disconnected session
// releases it even if the client never sent COMMIT or ROLLBACK.
pub struct SnapshotPin {
    version: u64,
    active: Arc<AtomicBool>,
    history: Arc<Mutex<VersionHistory>>,
}

impl Drop for SnapshotPin {
    fn drop(&mut self) {
        let mut history = self.history.lock();
        let count = history.readers.get_mut(&self.version).expect("registered snapshot");
        *count -= 1;
        if *count == 0 {
            history.readers.remove(&self.version);
        }
        if history.readers.is_empty() {
            history.rows = HashMap::new();
            self.active.store(false, Ordering::Release);
        }
    }
}

pub struct SnapshotManager {
    commit_seq: AtomicU64,
    any_snapshot_enabled: AtomicBool,
    snapshot_tx_used: Arc<AtomicBool>,
    history: Arc<Mutex<VersionHistory>>,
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
            snapshot_tx_used: Arc::default(),
            history: Arc::default(),
            db_flags: Mutex::new(HashMap::new()),
        }
    }

    /// Returns `true` while a snapshot/RCSI transaction holds a pin in this instance.
    #[inline]
    pub fn has_snapshot_activity(&self) -> bool {
        self.snapshot_tx_used.load(Ordering::Acquire)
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

    pub(crate) fn retire_database(&self, old: &str, new: Option<String>) {
        let mut flags = self.db_flags.lock();
        if let Some(options) = flags.remove(old)
            && let Some(key) = new
        {
            flags.insert(key, options);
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

    pub fn begin_snapshot(&self, _db: &str) -> SnapshotPin {
        let mut history = self.history.lock();
        self.any_snapshot_enabled.store(true, Ordering::Release);
        self.snapshot_tx_used.store(true, Ordering::Release);
        let version = self.commit_seq.load(Ordering::Acquire);
        *history.readers.entry(version).or_default() += 1;
        SnapshotPin { version, active: Arc::clone(&self.snapshot_tx_used), history: Arc::clone(&self.history) }
    }

    pub fn check_write_conflict(
        &self,
        db: &str,
        table_oid: i64,
        row_key: &str,
        snapshot: &SnapshotPin,
        table_name: &str,
    ) -> Result<(), SqlError> {
        let key = (db.to_ascii_lowercase(), table_oid, row_key.to_string());
        if let Some(&last_ver) = self.history.lock().rows.get(&key)
            && last_ver > snapshot.version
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
        let mut history = self.history.lock();
        let ver = self.commit_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let Some(&oldest) = history.readers.keys().next() else { return ver };
        // A size threshold may trigger collection, never expiry. Avoid
        // rescanning a large history repeatedly under a long-running reader.
        if history.rows.len() > 200_000 && oldest > history.pruned_through {
            history.rows.retain(|_, changed| *changed > oldest);
            history.pruned_through = oldest;
        }
        let db_key = db.to_ascii_lowercase();
        for (oid, rk) in touched_rows {
            history.rows.insert((db_key.clone(), *oid, rk.clone()), ver);
        }
        ver
    }
}

#[cfg(test)]
mod version_tests {
    use super::*;

    #[test]
    fn collection_keeps_conflicts_visible_to_all_pinned_readers() {
        let manager = SnapshotManager::new();
        let first = manager.begin_snapshot("db");
        let peer = manager.begin_snapshot("db");
        manager.record_commit("DB", &[(1, "early".into())]);
        let later = manager.begin_snapshot("db");
        drop(first);
        let rows = (0..200_001).map(|n| (1, n.to_string())).collect::<Vec<_>>();
        manager.record_commit("db", &rows);
        manager.record_commit("db", &[(1, "late".into())]);
        let check = |pin: &SnapshotPin, key| manager.check_write_conflict("db", 1, key, pin, "T");
        assert_eq!(check(&peer, "early").unwrap_err().number, 3960);
        check(&later, "early").unwrap();
        drop(peer);
        assert!(manager.has_snapshot_activity());
        manager.record_commit("db", &[]);
        assert_eq!(check(&later, "0").unwrap_err().number, 3960);
        assert!(!manager.history.lock().rows.contains_key(&("db".into(), 1, "early".into())));
        drop(later);
        assert!(!manager.has_snapshot_activity());
        assert!(manager.history.lock().rows.is_empty());
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;

    #[test]
    fn attention_stops_unbounded_waits_and_removes_wait_edges() {
        let locks = LockManager::new();
        let cancel = AtomicBool::new(false);
        let key = LockKey::table("db", 12);
        locks.acquire(1, key.clone(), LockMode::Shared, 0).unwrap();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| locks.acquire(
                2, key.clone(), LockMode::Exclusive, LockWait::interruptible(-1, &cancel),
            ));
            let deadline = Instant::now() + Duration::from_secs(2);
            while !locks.state.lock().wait_for.contains_key(&2) && Instant::now() < deadline {
                std::thread::yield_now();
            }
            let waiting = locks.state.lock().wait_for.contains_key(&2);
            cancel.store(true, Ordering::Release);
            // Bound the test even if the waiter ignores cancellation.
            let deadline = Instant::now() + Duration::from_secs(2);
            while !waiter.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(2));
            }
            let cancelled_before_unlock = waiter.is_finished();
            locks.release_all(1);
            assert!(waiting && cancelled_before_unlock);
            assert!(waiter.join().unwrap().unwrap_err().is_attention());
        });
        assert!(locks.state.lock().wait_for.is_empty());
        assert!(!locks.has_holders());
        assert!(locks.acquire(2, key, LockMode::Exclusive,
            LockWait::interruptible(0, &cancel)).unwrap_err().is_attention());
        assert!(!locks.has_holders());
    }

    #[test]
    fn attention_during_reader_drain_releases_schema_ownership() {
        let locks = LockManager::new();
        let cancel = AtomicBool::new(false);
        let key = LockKey::schema("db", "dbo", "t");
        let gate = locks.register_reader(std::slice::from_ref(&key)).unwrap();
        let guard = gate.read();
        std::thread::scope(|scope| {
            let ddl = scope.spawn(|| locks.begin_schema_change(
                2, key.clone(), 0, LockWait::interruptible(2000, &cancel), Some(12),
            ));
            let deadline = Instant::now() + Duration::from_secs(2);
            while !locks.has_holders() && Instant::now() < deadline {
                std::thread::yield_now();
            }
            assert!(locks.has_holders());
            cancel.store(true, Ordering::Release);
            assert!(ddl.join().unwrap().unwrap_err().is_attention());
        });
        assert!(!locks.has_holders());
        assert!(locks.state.lock().schema_objects.is_empty());
        drop(guard);
        assert!(locks.begin_schema_change(2, key, 0, 0, Some(12)).unwrap().is_some());
    }

    #[test]
    fn schema_changes_wait_for_every_reader_of_a_join() {
        let locks = LockManager::new();
        let a = LockKey::schema("db", "dbo", "a");
        let b = LockKey::schema("db", "dbo", "b");
        let first = locks.register_reader(std::slice::from_ref(&a)).unwrap();
        let second = locks.register_reader(&[a.clone(), b.clone()]).unwrap();
        let change = |key| locks.begin_schema_change(2, key, 0, 0, None);
        let a_read = first.read();
        let join_read = second.read();
        drop(a_read);
        assert_eq!(change(a.clone()).unwrap_err().state, 56);
        assert_eq!(change(b.clone()).unwrap_err().state, 56);
        assert!(!locks.has_holders());
        drop(join_read);
        let _a_read = first.read();
        let token = change(b).unwrap().unwrap();
        locks.release_schema_change(2, token);
        assert_eq!(change(a).unwrap_err().state, 56);
    }

    #[test]
    fn read_committed_waits_without_retaining_or_downgrading_locks() {
        let locks = LockManager::new();
        let row = LockKey::row("db", 42, "9");
        let probe = |id| locks.pass(id, row.clone(), LockMode::Shared, 0);
        probe(1).unwrap();
        assert!(!locks.has_holders());
        locks.acquire(1, row.clone(), LockMode::Update, 0).unwrap();
        probe(2).unwrap();
        locks.acquire(1, row.clone(), LockMode::Exclusive, 0).unwrap();
        probe(1).unwrap();
        let err = probe(2).unwrap_err();
        assert_eq!((err.number, err.state), (1222, 51));
        locks.acquire(2, LockKey::row("db", 42, "10"), LockMode::Shared, 0).unwrap();
        locks.release_all(1);
        locks.release_all(2);
        assert!(!probe(2).unwrap());
        assert!(!locks.has_holders());
    }

    #[test]
    fn scans_gaps_and_tables_meet_the_locks_of_rows() {
        let locks = LockManager::new();
        let table = LockKey::table("db", 42);
        let (one, all, gap) = (LockKey::row("db", 42, "1"), LockKey::every_row("db", 42), LockKey::gap("db", 42));
        let free = |key: &LockKey, mode| locks.pass(2, key.clone(), mode, 0).is_ok();
        let hold = |key: &LockKey, mode: LockMode| {
            locks.acquire(1, table.clone(), mode.intent(), 0).unwrap();
            locks.acquire(1, key.clone(), mode, 0).unwrap();
        };
        hold(&one, LockMode::Update);
        assert!(free(&all, LockMode::Shared) && !free(&all, LockMode::Update) && free(&gap, LockMode::Insert));
        assert!(!free(&table, LockMode::Shared) && free(&table, LockMode::IntentExclusive));
        assert_eq!(locks.locked_rows(2, "DB", 42, LockMode::Update), LockedRows { every: false, rows: HashSet::from([1]) });
        assert_eq!(locks.locked_rows(2, "db", 42, LockMode::Shared), LockedRows::default());
        locks.release_all(1);
        // Two sessions can add rows, but neither can lock the range of the other.
        hold(&gap, LockMode::Insert);
        assert!(free(&gap, LockMode::Insert) && !free(&gap, LockMode::Shared));
        assert!(!free(&all, LockMode::Shared) && free(&one, LockMode::Shared));
        locks.release_all(1);
        hold(&gap, LockMode::Shared);
        assert!(!free(&gap, LockMode::Insert) && free(&gap, LockMode::Shared) && free(&all, LockMode::Update));
        hold(&all, LockMode::Shared);
        assert!(free(&one, LockMode::Update) && !free(&one, LockMode::Exclusive));
        assert!(free(&table, LockMode::Shared) && !free(&table, LockMode::Exclusive));
        locks.acquire(1, table.clone(), LockMode::Shared, 0).unwrap();
        locks.acquire(1, table.clone(), LockMode::IntentExclusive, 0).unwrap();
        assert!(free(&table, LockMode::IntentShared) && !free(&table, LockMode::Shared));
        assert!(!free(&table, LockMode::IntentExclusive));
    }

    #[test]
    fn schema_and_row_requests_conflict_in_both_orders() {
        let locks = LockManager::new();
        let name = LockKey::schema("db", "dbo", "items");
        let row = LockKey::row("db", 42, "9");
        locks.acquire(1, row.clone(), LockMode::Shared, 0).unwrap();
        let change = || locks.begin_schema_change(2, name.clone(), 0, 0, Some(42));
        assert_eq!(change().unwrap_err().state, 56);
        locks.release_all(1);
        let token = change().unwrap().unwrap();
        locks.acquire(1, LockKey::row("other", 42, "9"), LockMode::Shared, 0).unwrap();
        assert_eq!(locks.acquire(1, row.clone(), LockMode::Shared, 0).unwrap_err().number, 1222);
        locks.release_schema_change(2, token);
        locks.acquire(1, row, LockMode::Shared, 0).unwrap();
    }

    #[test]
    fn schema_waits_preserve_outer_changes_and_data_locks() {
        let locks = LockManager::new();
        let a = LockKey::schema("db", "dbo", "a");
        let b = LockKey::schema("db", "dbo", "b");
        let data = LockKey::row("db", 42, "1");
        locks.acquire(1, data.clone(), LockMode::Exclusive, 0).unwrap();
        let token = locks.begin_schema_change(1, a.clone(), 0, 0, Some(12)).unwrap().unwrap();
        assert!(locks.begin_schema_change(1, a.clone(), 1, 0, Some(12)).unwrap().is_none());
        locks.begin_schema_change(1, b.clone(), 1, 0, Some(13)).unwrap().unwrap();
        let check = |key| locks.acquire(2, key, LockMode::SchemaProbe, 0);
        assert_eq!(check(b.clone()).unwrap_err().state, 56);
        locks.rollback_schema_locks(1, 0);
        check(b).unwrap();
        assert_eq!(check(a.clone()).unwrap_err().state, 56);
        locks.release_schema_change(1, token);
        check(a).unwrap();
        assert_eq!(locks.acquire(2, data, LockMode::Shared, 0).unwrap_err().state, 51);
        locks.release_all(1);
        assert!(!locks.has_holders());
    }
}
