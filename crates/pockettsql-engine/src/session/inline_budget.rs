//! A limit for statements that run on the thread of the connection.
//!
//! That thread cannot read an attention of the client while a statement runs,
//! and other connections can wait for it. A statement that takes longer stops
//! here and starts again on the general path, which can be cancelled.

use rusqlite::ffi;
use std::cell::{Cell, RefCell};
use std::ffi::{c_int, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_millis(50);
/// Instructions of SQLite between two looks at the clock.
const STEPS: c_int = 1000;

thread_local! {
    // The statement runs on one thread from start to end. This path does not
    // allocate memory for a statement.
    static END: Cell<Option<Instant>> = const { Cell::new(None) };
    static SPENT: Cell<bool> = const { Cell::new(false) };
    // SQLite forgets an interrupt that comes between two statements.
    static CANCELLED: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// The flag that the client sets for the session of this thread.
pub(super) fn watch(flag: &Arc<AtomicBool>) {
    CANCELLED.with_borrow_mut(|current| if !current.as_ref().is_some_and(|c| Arc::ptr_eq(c, flag)) {
        *current = Some(Arc::clone(flag));
    });
}

/// Not `Send`: the limit belongs to the thread that started it.
pub(super) struct InlineBudget {
    db: *mut ffi::sqlite3,
}

extern "C" fn stop(_: *mut c_void) -> c_int {
    let over = END.get().is_some_and(|end| Instant::now() >= end);
    if over {
        SPENT.set(true);
    }
    c_int::from(over)
}

/// Whether a function that runs in a statement has to end. SQLite does not
/// count the work of a function, so the function looks at the clock itself.
pub(super) fn must_stop(conn: &rusqlite::Connection) -> bool {
    conn.is_interrupted()
        || CANCELLED.with_borrow(|flag| flag.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire)))
        || stop(std::ptr::null_mut()) != 0
}

impl InlineBudget {
    pub(super) fn start(conn: &rusqlite::Connection) -> Self {
        END.set(Some(Instant::now() + LIMIT));
        SPENT.set(false);
        // SAFETY: the handle is only used while the session owns the connection.
        let db = unsafe { conn.handle() };
        // SAFETY: the handler has no argument, and `drop` removes it.
        unsafe { ffi::sqlite3_progress_handler(db, STEPS, Some(stop), std::ptr::null_mut()) };
        Self { db }
    }

    /// Whether the statement was stopped because of its time. The error can
    /// also be one of a function that ran a statement of its own.
    pub(super) fn spent(&self) -> bool {
        SPENT.get()
    }
}

impl Drop for InlineBudget {
    fn drop(&mut self) {
        END.set(None);
        // SAFETY: the budget does not outlive the connection of its session.
        unsafe { ffi::sqlite3_progress_handler(self.db, 0, None, std::ptr::null_mut()) };
    }
}
