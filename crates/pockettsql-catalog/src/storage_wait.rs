//! How long a statement waits for another writer of the same file.
//!
//! SQLite admits one writer per file. For a client this is a wait for a lock,
//! so it ends with `SET LOCK_TIMEOUT` and when the client cancels.
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Without a statement, as when a database opens.
const DEFAULT: Duration = Duration::from_secs(15);
/// A commit of another session is no lock that the client could know of.
const SHORTEST: Duration = Duration::from_millis(200);

struct Wait {
    left: Duration,
    cancel: Arc<AtomicBool>,
}

thread_local! {
    static CURRENT: RefCell<Option<Wait>> = const { RefCell::new(None) };
}

/// The statement that this thread runs. Its waits share one limit.
pub struct StorageWait(Option<Wait>);

impl StorageWait {
    #[must_use]
    pub fn enter(limit: Duration, cancel: &Arc<AtomicBool>) -> Self {
        let wait = Wait { left: limit.max(SHORTEST), cancel: Arc::clone(cancel) };
        Self(CURRENT.with(|current| current.borrow_mut().replace(wait)))
    }

    /// What is left of the limit.
    pub fn left() -> Duration {
        CURRENT.with(|current| current.borrow().as_ref().map_or(DEFAULT, |wait| wait.left))
    }

    /// Wait once. Return false when the statement cannot wait any longer.
    pub fn pause(attempt: i32) -> bool {
        let delay = Duration::from_millis(1 << attempt.clamp(0, 4));
        let go = CURRENT.with(|current| match current.borrow_mut().as_mut() {
            Some(wait) if wait.left.is_zero() || wait.cancel.load(Ordering::Acquire) => false,
            Some(wait) => {
                wait.left = wait.left.saturating_sub(delay);
                true
            }
            None => u128::from(attempt.unsigned_abs()) * 16 < DEFAULT.as_millis(),
        });
        if go {
            std::thread::sleep(delay);
        }
        go
    }
}

impl Drop for StorageWait {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = self.0.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_statement_waits_within_its_limit_until_it_is_cancelled() {
        let cancel = Arc::new(AtomicBool::new(false));
        let pauses = || (0..).take_while(|&n| StorageWait::pause(n)).count();
        let outer = StorageWait::enter(Duration::from_secs(9), &cancel);
        {
            let _inner = StorageWait::enter(Duration::ZERO, &cancel);
            assert!((10..=20).contains(&pauses()));
            assert_eq!((pauses(), StorageWait::left()), (0, Duration::ZERO));
        }
        assert_eq!(StorageWait::left(), Duration::from_secs(9));
        cancel.store(true, Ordering::Release);
        assert_eq!(pauses(), 0);
        drop(outer);
        assert_eq!(StorageWait::left(), DEFAULT);
    }
}
