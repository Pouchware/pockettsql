//! A limit for statements that run on the thread of the connection.
//!
//! That thread cannot read an attention of the client while a statement runs,
//! and other connections can wait for it. A statement that takes longer stops
//! here and starts again on the general path, which can be cancelled.

use rusqlite::ffi;
use std::cell::{Cell, RefCell};
use std::ffi::{c_int, c_void};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_millis(50);
/// Instructions of SQLite between two looks at the clock (~20 us per check).
const STEPS: c_int = 4096;

const STATE_INACTIVE: u8 = 0;
const STATE_ARMED: u8 = 1;
const STATE_RUNNING: u8 = 2;
const STATE_SPENT: u8 = 3;

/// Per-connection budget state passed directly to `sqlite3_progress_handler` as `pArg`
/// so steady-state fast-path queries touch neither TLS nor FFI on start/drop.
/// Aligned to 128 bytes so per-session budget cells never false-share cache lines on
/// multi-core Apple Silicon or x86_64 systems.
#[repr(align(128))]
pub(crate) struct BudgetCell {
    state: Cell<u8>,
    end: Cell<Option<Instant>>,
}

/// Raw-pointer owner of a heap-allocated `BudgetCell`.
///
/// Using `NonNull<BudgetCell>` instead of `Box<BudgetCell>` avoids Stacked/Tree
/// Borrows `noalias` invalidation when `SessionConn` is moved into or out of
/// `ShardPooledConn` while SQLite still holds the raw `pArg` pointer.
pub(crate) struct BudgetHandle(NonNull<BudgetCell>);

// SAFETY: `SessionConn` is `!Sync` and only touches `BudgetCell` from the single
// thread that currently owns the connection; `uninstall(conn)` always detaches
// SQLite's progress handler before `BudgetHandle::free` deallocates the cell.
unsafe impl Send for BudgetHandle {}

impl BudgetHandle {
    fn new() -> Self {
        let ptr = Box::into_raw(Box::new(BudgetCell::new()));
        // SAFETY: `Box::into_raw` never returns null.
        Self(unsafe { NonNull::new_unchecked(ptr) })
    }

    #[inline(always)]
    pub(super) fn as_ptr(&self) -> *const BudgetCell {
        self.0.as_ptr().cast_const()
    }

    /// Deallocate the underlying `BudgetCell`.
    ///
    /// # Safety
    /// Caller must have already called `uninstall(conn)` (or never registered
    /// this cell with SQLite) so no live `sqlite3_progress_handler` or
    /// `InlineBudget` still references the cell.
    pub(super) unsafe fn free(self) {
        // SAFETY: `self.0` was allocated by `Box::into_raw` in `BudgetHandle::new`
        // and no aliases remain after `uninstall(conn)`.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

impl BudgetCell {
    fn new() -> Self {
        Self {
            state: Cell::new(STATE_INACTIVE),
            end: Cell::new(None),
        }
    }

    #[inline(always)]
    fn tick(&self) -> c_int {
        match self.state.get() {
            STATE_INACTIVE => 0,
            STATE_ARMED => {
                self.end.set(Some(Instant::now() + LIMIT));
                self.state.set(STATE_RUNNING);
                0
            }
            STATE_RUNNING => {
                if self.end.get().is_some_and(|end| Instant::now() >= end) {
                    self.state.set(STATE_SPENT);
                    1
                } else {
                    0
                }
            }
            _ => 1,
        }
    }
}

thread_local! {
    // Only armed while a statement that may invoke T-SQL UDFs (`must_stop`) runs on the fast path.
    static UDF_BUDGET: Cell<*const BudgetCell> = const { Cell::new(std::ptr::null()) };
    // SQLite forgets an interrupt that comes between two statements.
    static CANCELLED: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// The flag that the client sets for the session of this thread.
pub(super) fn watch(flag: &Arc<AtomicBool>) {
    CANCELLED.with_borrow_mut(|current| if !current.as_ref().is_some_and(|c| Arc::ptr_eq(c, flag)) {
        *current = Some(Arc::clone(flag));
    });
}

/// Detach the progress handler before dropping a connection or its `BudgetCell`.
pub(super) fn uninstall(conn: &rusqlite::Connection) {
    // SAFETY: `conn` is exclusively owned by the caller and stays open across this FFI call.
    let db = unsafe { conn.handle() };
    unsafe { ffi::sqlite3_progress_handler(db, 0, None, std::ptr::null_mut()) };
}

/// Not `Send`: the limit belongs to the thread that started it.
pub(super) struct InlineBudget {
    cell: *const BudgetCell,
    armed_udf: bool,
}

extern "C" fn stop(arg: *mut c_void) -> c_int {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if arg.is_null() {
            return 0;
        }
        // SAFETY: `arg` points to the heap-pinned `Box<BudgetCell>` owned by the
        // `SessionConn` / `ShardPooledConn` that installed this handler, which calls
        // `uninstall(conn)` before dropping either the connection or the `BudgetCell`.
        let cell = unsafe { &*arg.cast::<BudgetCell>() };
        cell.tick()
    }))
    .unwrap_or(1)
}

/// Whether a function that runs in a statement has to end. SQLite does not
/// count the work of a function, so the function looks at the clock itself.
pub(super) fn must_stop(conn: &rusqlite::Connection) -> bool {
    conn.is_interrupted()
        || CANCELLED.with_borrow(|flag| flag.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire)))
        || {
            let ptr = UDF_BUDGET.get();
            if ptr.is_null() {
                false
            } else {
                // SAFETY: `InlineBudget` clears `UDF_BUDGET` on Drop before `BudgetCell` can be freed.
                unsafe { &*ptr }.tick() != 0
            }
        }
}

#[cold]
#[inline(never)]
fn install_progress_handler(conn: &mut super::SessionConn) -> *const BudgetCell {
    let handle = BudgetHandle::new();
    let ptr = handle.as_ptr();
    // SAFETY: `handle` owns the `BudgetCell` via raw `NonNull` (no `Box` move
    // retagging) and `SessionConn::detach_budget` calls `uninstall(conn)` before
    // `handle.free()` on drop or replace.
    let db = unsafe { conn.handle() };
    unsafe { ffi::sqlite3_progress_handler(db, STEPS, Some(stop), ptr.cast_mut().cast::<c_void>()) };
    conn.budget = Some(handle);
    ptr
}

impl InlineBudget {
    #[inline(always)]
    pub(super) fn start(conn: &mut super::SessionConn, may_call_udf: bool) -> Self {
        let cell: *const BudgetCell = match conn.budget.as_ref() {
            Some(h) => h.as_ptr(),
            None => install_progress_handler(conn),
        };
        // SAFETY: `cell` belongs to `conn.budget`, which lives longer than `InlineBudget`.
        unsafe { &*cell }.state.set(STATE_ARMED);
        if may_call_udf {
            UDF_BUDGET.set(cell);
        }
        Self {
            cell,
            armed_udf: may_call_udf,
        }
    }

    /// Whether the statement was stopped because of its time. The error can
    /// also be one of a function that ran a statement of its own.
    #[inline(always)]
    pub(super) fn spent(&self) -> bool {
        // SAFETY: `self.cell` remains live while `InlineBudget` is active.
        unsafe { &*self.cell }.state.get() == STATE_SPENT
    }
}

impl Drop for InlineBudget {
    #[inline(always)]
    fn drop(&mut self) {
        // SAFETY: `self.cell` remains live while `InlineBudget` is active.
        unsafe { &*self.cell }.state.set(STATE_INACTIVE);
        if self.armed_udf {
            UDF_BUDGET.set(std::ptr::null());
        }
    }
}
