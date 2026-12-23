//! The locks of sp_getapplock, as measured on SQL Server 2022.
use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

/// The name of a resource is case-sensitive, and each principal has its own resources.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LockKey {
    database: String,
    principal: String,
    resource: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LockOwner {
    Transaction(u64),
    Session(u64),
}

impl LockOwner {
    fn session(self) -> u64 {
        match self {
            Self::Transaction(id) | Self::Session(id) => id,
        }
    }
}

const INTENT_SHARED: u8 = 1;
const SHARED: u8 = 2;
const UPDATE: u8 = 4;
const INTENT_EXCLUSIVE: u8 = 8;
const EXCLUSIVE: u8 = 16;

#[derive(Debug)]
struct Held {
    owner: LockOwner,
    /// Every mode that the owner has asked for. A release does not weaken it.
    modes: u8,
    /// The mode and the time of each request that is not released.
    requests: Vec<(u8, u64)>,
}

#[derive(Debug, Default)]
struct State {
    locks: HashMap<LockKey, Vec<Held>>,
    clock: u64,
    /// The time of each savepoint of a session.
    marks: HashMap<(u64, u64), u64>,
}

#[derive(Debug, Default)]
pub struct AppLockRegistry {
    state: Mutex<State>,
    cv: Condvar,
}

fn mode_bit(mode: &str) -> Option<u8> {
    Some(match mode.trim_end().to_ascii_lowercase().as_str() {
        "intentshared" => INTENT_SHARED,
        "shared" => SHARED,
        "update" => UPDATE,
        "intentexclusive" => INTENT_EXCLUSIVE,
        "exclusive" => EXCLUSIVE,
        _ => return None,
    })
}

fn mode_name(modes: u8) -> &'static str {
    let has = |mode| modes & mode != 0;
    if has(EXCLUSIVE) {
        "Exclusive"
    } else if has(INTENT_EXCLUSIVE) && has(UPDATE) {
        "UpdateIntentExclusive"
    } else if has(INTENT_EXCLUSIVE) && has(SHARED) {
        "SharedIntentExclusive"
    } else if has(UPDATE) {
        "Update"
    } else if has(INTENT_EXCLUSIVE) {
        "IntentExclusive"
    } else if has(SHARED) {
        "Shared"
    } else if has(INTENT_SHARED) {
        "IntentShared"
    } else {
        "NoLock"
    }
}

/// The modes that another session cannot hold together with this one.
fn conflicts(mode: u8) -> u8 {
    match mode {
        INTENT_SHARED => EXCLUSIVE,
        SHARED => INTENT_EXCLUSIVE | EXCLUSIVE,
        UPDATE => UPDATE | INTENT_EXCLUSIVE | EXCLUSIVE,
        INTENT_EXCLUSIVE => SHARED | UPDATE | EXCLUSIVE,
        _ => INTENT_SHARED | SHARED | UPDATE | INTENT_EXCLUSIVE | EXCLUSIVE,
    }
}

impl State {
    fn grants(&self, key: &LockKey, mode: u8, owner: LockOwner) -> bool {
        self.locks.get(key).is_none_or(|held| held.iter()
            .all(|h| h.owner.session() == owner.session() || h.modes & conflicts(mode) == 0))
    }

    /// Whether something was released.
    fn drop_requests(&mut self, mut lost: impl FnMut(&Held, u64) -> bool) -> bool {
        let mut changed = false;
        self.locks.retain(|_, held| {
            held.retain_mut(|h| {
                let before = h.requests.len();
                let mut requests = std::mem::take(&mut h.requests);
                requests.retain(|&(_, time)| !lost(h, time));
                if requests.len() != before {
                    changed = true;
                    h.modes = requests.iter().fold(0, |modes, (mode, _)| modes | mode);
                }
                h.requests = requests;
                !h.requests.is_empty()
            });
            !held.is_empty()
        });
        changed
    }
}

impl AppLockRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_mode(mode: &str) -> bool {
        mode_bit(mode).is_some()
    }

    fn key(database: &str, principal: &str, resource: &str) -> LockKey {
        LockKey {
            database: database.to_ascii_lowercase(),
            principal: principal.to_ascii_lowercase(),
            // The server keeps this many characters, and drops the spaces at the end.
            resource: resource.chars().take(255).collect::<String>().trim_end().to_owned(),
        }
    }

    /// 0 when it has the lock, 1 when it had to wait, and -1 after the timeout.
    pub fn acquire(&self, database: &str, principal: &str, resource: &str, mode: &str, owner: LockOwner, timeout_ms: i64) -> i32 {
        let Some(mode) = mode_bit(mode) else { return -999 };
        let key = Self::key(database, principal, resource);
        let deadline = u64::try_from(timeout_ms).ok().map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut state = self.state.lock();
        let mut waited = 0;
        while !state.grants(&key, mode, owner) {
            waited = 1;
            match deadline {
                Some(end) if Instant::now() >= end => return -1,
                Some(end) => {
                    self.cv.wait_until(&mut state, end);
                }
                None => self.cv.wait(&mut state),
            }
        }
        state.clock += 1;
        let time = state.clock;
        let held = state.locks.entry(key).or_default();
        match held.iter_mut().find(|h| h.owner == owner) {
            Some(h) => {
                h.modes |= mode;
                h.requests.push((mode, time));
            }
            None => held.push(Held { owner, modes: mode, requests: vec![(mode, time)] }),
        }
        waited
    }

    /// Whether the owner had the lock.
    pub fn release(&self, database: &str, principal: &str, resource: &str, owner: LockOwner) -> bool {
        let key = Self::key(database, principal, resource);
        let mut state = self.state.lock();
        let Some(held) = state.locks.get_mut(&key) else { return false };
        let Some(at) = held.iter().position(|h| h.owner == owner) else { return false };
        held[at].requests.pop();
        if held[at].requests.is_empty() {
            held.remove(at);
        }
        if held.is_empty() {
            state.locks.remove(&key);
        }
        self.cv.notify_all();
        true
    }

    pub fn release_all_for_owner(&self, owner: LockOwner) {
        let mut state = self.state.lock();
        if let LockOwner::Transaction(session) = owner {
            state.marks.retain(|(marked, _), _| *marked != session);
        }
        if state.drop_requests(|held, _| held.owner == owner) {
            self.cv.notify_all();
        }
    }

    pub fn mark_savepoint(&self, session: u64, savepoint: u64) {
        let mut state = self.state.lock();
        let time = state.clock;
        state.marks.insert((session, savepoint), time);
    }

    /// Release what the transaction has locked after the savepoint.
    pub fn rollback_savepoint(&self, session: u64, savepoint: u64) {
        let mut state = self.state.lock();
        let Some(&mark) = state.marks.get(&(session, savepoint)) else { return };
        if state.drop_requests(|held, time| held.owner == LockOwner::Transaction(session) && time > mark) {
            self.cv.notify_all();
        }
    }

    pub fn applock_mode(&self, database: &str, principal: &str, resource: &str, owner: LockOwner) -> &'static str {
        let state = self.state.lock();
        state.locks.get(&Self::key(database, principal, resource))
            .and_then(|held| held.iter().find(|h| h.owner == owner))
            .map_or("NoLock", |h| mode_name(h.modes))
    }

    /// `None` when there is no such mode.
    pub fn applock_test(&self, database: &str, principal: &str, resource: &str, mode: &str, owner: LockOwner) -> Option<bool> {
        let mode = mode_bit(mode)?;
        Some(self.state.lock().grants(&Self::key(database, principal, resource), mode, owner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: LockOwner = LockOwner::Session(1);
    const B: LockOwner = LockOwner::Session(2);
    const C: LockOwner = LockOwner::Session(3);

    #[test]
    fn a_weaker_request_keeps_the_mode() {
        let locks = AppLockRegistry::new();
        let get = |mode, owner| locks.acquire("db", "public", "r", mode, owner, 0);
        assert_eq!(get("Exclusive", A), 0);
        assert_eq!(get("Shared", A), 0);
        assert_eq!(get("Shared", LockOwner::Transaction(1)), 0);
        assert_eq!(locks.applock_mode("db", "public", "r", A), "Exclusive");
        assert_eq!(get("Shared", B), -1);
        assert!(locks.release("db", "public", "r", A));
        assert_eq!(get("Shared", B), -1);
        assert!(locks.release("db", "public", "r", A));
        assert!(!locks.release("db", "public", "r", A));
        assert_eq!(get("Shared", B), 0);
    }

    #[test]
    fn only_one_session_has_the_update_lock() {
        let locks = AppLockRegistry::new();
        let get = |mode, owner| locks.acquire("db", "public", "r", mode, owner, 0);
        assert_eq!(get("Shared", A), 0);
        assert_eq!(get("Update", B), 0);
        assert_eq!(get("Update", C), -1);
        assert_eq!(get("Shared", C), 0);
        assert_eq!(get("Exclusive", B), -1);
        assert_eq!(get("IntentExclusive", B), -1);
    }

    #[test]
    fn names_are_case_sensitive_and_savepoints_release() {
        let locks = AppLockRegistry::new();
        let tx = LockOwner::Transaction(1);
        assert_eq!(locks.acquire("db", "public", "r", "Exclusive", tx, 0), 0);
        locks.mark_savepoint(1, 7);
        assert_eq!(locks.acquire("db", "public", "R", "Exclusive", tx, 0), 0);
        assert_eq!(locks.applock_mode("DB", "Public", "R", tx), "Exclusive");
        locks.rollback_savepoint(1, 7);
        assert_eq!(locks.applock_mode("db", "public", "R", tx), "NoLock");
        assert_eq!(locks.applock_mode("db", "public", "r", tx), "Exclusive");
        assert_eq!(locks.applock_test("db", "public", "r", "Shared", B), Some(false));
        assert_eq!(locks.applock_test("db", "public", "r", "S", B), None);
    }
}
