use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct BrokerRegistry {
    generations: Mutex<HashMap<String, u64>>,
    cvar: Condvar,
}

impl Default for BrokerRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl BrokerRegistry {
    pub fn new() -> Self {
        Self {
            generations: Mutex::new(HashMap::new()),
            cvar: Condvar::new(),
        }
    }

    pub fn current_gen(&self, key: &str) -> u64 {
        let g = self.generations.lock().unwrap();
        g.get(&key.to_ascii_lowercase()).copied().unwrap_or(0)
    }

    pub fn notify(&self, key: &str) {
        let mut g = self.generations.lock().unwrap();
        let entry = g.entry(key.to_ascii_lowercase()).or_insert(0);
        *entry += 1;
        self.cvar.notify_all();
    }

    /// Wait up to `timeout_ms` for queue generation to advance beyond `seen_gen`.
    /// Returns `true` if notified (new message likely available), `false` on timeout/cancel.
    pub fn wait_for_change(
        &self,
        key: &str,
        seen_gen: u64,
        timeout_ms: Option<u64>,
        cancel_flag: &AtomicBool,
    ) -> bool {
        let k = key.to_ascii_lowercase();
        let deadline = timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
        let mut guard = self.generations.lock().unwrap();
        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                return false;
            }
            if guard.get(&k).copied().unwrap_or(0) > seen_gen {
                return true;
            }
            let step = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return false;
                    }
                    (dl - now).min(Duration::from_millis(50))
                }
                None => Duration::from_millis(50),
            };
            let (new_guard, _) = self.cvar.wait_timeout(guard, step).unwrap();
            guard = new_guard;
        }
    }
}
