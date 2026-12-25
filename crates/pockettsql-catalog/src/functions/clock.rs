use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use chrono::{DateTime, NaiveDateTime, Utc};

thread_local! {
    static CHANGING: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Called when a value is read that can differ between two rows, such as the
/// time or a random number.
pub fn note_changing_value() {
    CHANGING.with(|count| count.set(count.get() + 1));
}

/// How often this thread has read such a value.
pub fn changing_values() -> u64 {
    CHANGING.with(std::cell::Cell::get)
}

/// No statement holds the clock, so every reading is new.
const RUNNING: i64 = 0;
/// A statement holds the clock but has not read it yet.
const UNREAD: i64 = -1;

/// SQL Server reads the clock once per statement, and once per transaction for
/// the period columns of temporal tables. Values are nanoseconds since 1970.
#[derive(Debug, Default)]
pub struct SessionClock {
    statement: AtomicI64,
    /// Identifies the statement that runs, and the last number given.
    id: AtomicU64,
    last_id: AtomicU64,
    /// Identifies the attempt of a statement that only reads, or is zero.
    reads: AtomicU64,
    transaction: AtomicI64,
}

/// Restores `reads` of the enclosing statement.
pub struct ReadScope {
    clock: Arc<SessionClock>,
    previous: u64,
}

impl Drop for ReadScope {
    fn drop(&mut self) {
        self.clock.reads.store(self.previous, Ordering::Relaxed);
    }
}

/// Restores the reading of the enclosing statement.
pub struct ClockScope {
    clock: Arc<SessionClock>,
    previous: i64,
    previous_id: u64,
}

impl Drop for ClockScope {
    fn drop(&mut self) {
        self.clock.statement.store(self.previous, Ordering::Relaxed);
        self.clock.id.store(self.previous_id, Ordering::Relaxed);
    }
}

fn wall() -> i64 {
    note_changing_value();
    // datetime2 counts units of 100 ns.
    Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX) / 100 * 100
}

fn instant(nanos: i64) -> NaiveDateTime {
    DateTime::from_timestamp_nanos(nanos).naive_utc()
}

impl SessionClock {
    /// Hold one reading for a statement. Control flow and function bodies do
    /// not hold it, because their statements and loops read it again.
    pub fn enter(self: &Arc<Self>, hold: bool) -> ClockScope {
        let next = if hold { UNREAD } else { RUNNING };
        let id = self.last_id.fetch_add(1, Ordering::Relaxed) + 1;
        ClockScope { previous: self.statement.swap(next, Ordering::Relaxed),
            previous_id: self.id.swap(id, Ordering::Relaxed), clock: Arc::clone(self) }
    }

    /// Tell functions whether the same arguments give the same result until
    /// the scope ends.
    pub fn attempt(self: &Arc<Self>, only_reads: bool) -> ReadScope {
        let id = if only_reads { self.last_id.fetch_add(1, Ordering::Relaxed) + 1 } else { 0 };
        ReadScope { previous: self.reads.swap(id, Ordering::Relaxed), clock: Arc::clone(self) }
    }

    pub fn read_id(&self) -> Option<u64> {
        Some(self.reads.load(Ordering::Relaxed)).filter(|id| *id != 0)
    }

    /// Differs between two executions, also of the same text.
    pub fn statement_id(&self) -> u64 {
        self.id.load(Ordering::Relaxed)
    }

    pub fn begin_transaction(&self) {
        self.transaction.store(wall(), Ordering::Relaxed);
    }

    pub fn end_transaction(&self) {
        self.transaction.store(RUNNING, Ordering::Relaxed);
    }

    fn statement_nanos(&self) -> i64 {
        match self.statement.load(Ordering::Relaxed) {
            RUNNING => wall(),
            UNREAD => {
                let now = wall();
                self.statement.store(now, Ordering::Relaxed);
                now
            }
            held => held,
        }
    }

    pub fn statement_time(&self) -> NaiveDateTime {
        instant(self.statement_nanos())
    }

    pub fn transaction_time(&self) -> NaiveDateTime {
        let begun = self.transaction.load(Ordering::Relaxed);
        if begun != RUNNING {
            return instant(begun);
        }
        let held = self.statement.load(Ordering::Relaxed) != RUNNING;
        let now = self.statement_nanos();
        if held {
            self.transaction.store(now, Ordering::Relaxed);
        }
        instant(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tick() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }

    #[test]
    fn a_statement_reads_the_clock_once() {
        let clock = Arc::new(SessionClock::default());
        let outer = clock.enter(true);
        let first = clock.statement_time();
        tick();
        {
            let _body = clock.enter(false);
            let inner = clock.statement_time();
            tick();
            assert!(first < inner && inner < clock.statement_time());
        }
        assert_eq!(clock.statement_time(), first);
        drop(outer);
        assert!(clock.statement_time() > first);
    }

    #[test]
    fn a_transaction_keeps_its_start() {
        let clock = Arc::new(SessionClock::default());
        clock.begin_transaction();
        let start = clock.transaction_time();
        tick();
        let _statement = clock.enter(true);
        assert!(clock.statement_time() > start);
        assert_eq!(clock.transaction_time(), start);
        clock.end_transaction();
        assert_eq!(clock.transaction_time(), clock.statement_time());
    }
}
