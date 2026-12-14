use std::collections::HashMap;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LockKey {
    database: String,
    resource: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockOwner {
    Transaction(u64),
    Session(u64),
}

#[derive(Debug, Clone)]
struct LockEntry {
    mode: String,
    owners: Vec<(LockOwner, usize)>,
}

#[derive(Debug)]
pub struct AppLockRegistry {
    state: Mutex<HashMap<LockKey, LockEntry>>,
    cv: Condvar,
}

fn normalize_applock_mode(mode: &str) -> &'static str {
    match mode.trim().to_ascii_lowercase().as_str() {
        "shared" | "s" => "Shared",
        "exclusive" | "x" => "Exclusive",
        "update" | "u" => "Update",
        "intentshared" | "is" => "IntentShared",
        "intentexclusive" | "ix" => "IntentExclusive",
        "sharedintentexclusive" | "six" => "SharedIntentExclusive",
        _ => "Exclusive",
    }
}

fn applock_modes_compatible(held: &str, req: &str) -> bool {
    match (held, req) {
        ("IntentShared", "Exclusive") | ("Exclusive", "IntentShared") => false,
        ("IntentShared", _) | (_, "IntentShared") => true,
        ("Shared", "Shared") | ("Shared", "Update") | ("Update", "Shared") => true,
        ("IntentExclusive", "IntentExclusive") => true,
        _ => false,
    }
}

impl Default for AppLockRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AppLockRegistry {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
            cv: Condvar::new(),
        }
    }

    pub fn acquire(
        &self,
        database: &str,
        resource: &str,
        mode: &str,
        owner: LockOwner,
        timeout_ms: i64,
    ) -> i32 {
        let key = LockKey {
            database: database.to_ascii_lowercase(),
            resource: resource.to_ascii_lowercase(),
        };
        let norm_mode = normalize_applock_mode(mode).to_string();
        let deadline = if timeout_ms < 0 {
            None
        } else {
            Some(Instant::now() + Duration::from_millis(timeout_ms as u64))
        };

        let mut map = self.state.lock();
        loop {
            let can_grant = match map.get(&key) {
                None => true,
                Some(entry) => {
                    let only_self = entry.owners.iter().all(|(o, _)| *o == owner);
                    let compat = applock_modes_compatible(&entry.mode, &norm_mode);
                    only_self || compat
                }
            };

            if can_grant {
                let entry = map.entry(key).or_insert_with(|| LockEntry {
                    mode: norm_mode.clone(),
                    owners: Vec::new(),
                });
                if entry.owners.iter().all(|(o, _)| *o == owner) {
                    entry.mode = norm_mode;
                }
                if let Some((_, count)) = entry.owners.iter_mut().find(|(o, _)| *o == owner) {
                    *count += 1;
                } else {
                    entry.owners.push((owner, 1));
                }
                return 0;
            }

            if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    return -1;
                }
                let res = self.cv.wait_until(&mut map, dl);
                if res.timed_out() {
                    // Re-check once after wakeup, otherwise timeout
                    let can_now = match map.get(&key) {
                        None => true,
                        Some(entry) => entry.owners.iter().all(|(o, _)| *o == owner),
                    };
                    if !can_now {
                        return -1;
                    }
                }
            } else {
                self.cv.wait(&mut map);
            }
        }
    }

    pub fn release(&self, database: &str, resource: &str, owner: LockOwner) -> i32 {
        let key = LockKey {
            database: database.to_ascii_lowercase(),
            resource: resource.to_ascii_lowercase(),
        };
        let mut map = self.state.lock();
        let Some(entry) = map.get_mut(&key) else {
            return -999;
        };
        let Some(idx) = entry.owners.iter().position(|(o, _)| *o == owner) else {
            return -999;
        };
        if entry.owners[idx].1 > 1 {
            entry.owners[idx].1 -= 1;
        } else {
            entry.owners.remove(idx);
        }
        if entry.owners.is_empty() {
            map.remove(&key);
        }
        self.cv.notify_all();
        0
    }

    pub fn release_all_for_owner(&self, owner: LockOwner) {
        let mut map = self.state.lock();
        let mut changed = false;
        map.retain(|_, entry| {
            let before = entry.owners.len();
            entry.owners.retain(|(o, _)| *o != owner);
            if entry.owners.len() != before {
                changed = true;
            }
            !entry.owners.is_empty()
        });
        if changed {
            self.cv.notify_all();
        }
    }

    pub fn applock_mode(&self, database: &str, resource: &str, owner: LockOwner) -> &'static str {
        let key = LockKey {
            database: database.to_ascii_lowercase(),
            resource: resource.to_ascii_lowercase(),
        };
        let map = self.state.lock();
        let Some(entry) = map.get(&key) else {
            return "NoLock";
        };
        if entry.owners.iter().any(|(o, _)| *o == owner) {
            normalize_applock_mode(&entry.mode)
        } else {
            "NoLock"
        }
    }

    pub fn applock_test(
        &self,
        database: &str,
        resource: &str,
        mode: &str,
        owner: LockOwner,
    ) -> bool {
        let key = LockKey {
            database: database.to_ascii_lowercase(),
            resource: resource.to_ascii_lowercase(),
        };
        let norm_req = normalize_applock_mode(mode);
        let map = self.state.lock();
        match map.get(&key) {
            None => true,
            Some(entry) => {
                entry.owners.iter().all(|(o, _)| *o == owner)
                    || applock_modes_compatible(&entry.mode, norm_req)
            }
        }
    }
}
