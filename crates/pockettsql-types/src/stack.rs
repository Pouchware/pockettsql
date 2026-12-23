//! Statements can nest deeper than the stack of a thread. The server refuses
//! those with an error, and so do the threads that start here.
use std::cell::Cell;

use crate::SqlError;

/// The stack of each thread that runs statements. The system only gives memory
/// to the part that is in use.
pub const SIZE: usize = 64 << 20;

/// Room for the functions that do not check, such as SQLite and the walkers of
/// a parsed statement.
const RESERVE: usize = SIZE / 8;

thread_local! {
    /// The lowest address that a checked function can use. 0 on a thread whose
    /// size is unknown.
    static FLOOR: Cell<usize> = const { Cell::new(0) };
}

#[inline(never)]
fn position() -> usize {
    let marker = 0u8;
    std::ptr::from_ref(std::hint::black_box(&marker)).addr()
}

/// The current thread has a stack of [`SIZE`] bytes and has just started.
pub fn started() {
    FLOOR.set(position().saturating_sub(SIZE - RESERVE));
}

/// Start a thread that can run statements.
pub fn spawn<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> std::io::Result<std::thread::JoinHandle<T>> {
    std::thread::Builder::new().stack_size(SIZE).spawn(move || {
        started();
        run()
    })
}

/// Whether the current thread checks its stack.
pub fn is_checked() -> bool {
    FLOOR.get() != 0
}

/// Run on another thread that has [`SIZE`] bytes, and wait for it.
pub fn with_room<T: Send>(run: impl FnOnce() -> T + Send) -> T {
    let mut run = Some(run);
    let joined = std::thread::scope(|scope| {
        let slot = &mut run;
        std::thread::Builder::new().stack_size(SIZE).spawn_scoped(scope, move || {
            started();
            slot.take().map(|run| run())
        }).ok().map(std::thread::ScopedJoinHandle::join)
    });
    match joined {
        Some(Ok(Some(result))) => result,
        Some(Err(panic)) => std::panic::resume_unwind(panic),
        // The system has no thread to give.
        _ => run.take().expect("no thread has run it")(),
    }
}

fn is_low() -> bool {
    position() < FLOOR.get()
}

/// For the parser.
pub fn check_nesting() -> Result<(), SqlError> {
    if is_low() {
        return Err(SqlError::new(191, 15, 1,
            "Some part of your SQL statement is nested too deeply. Rewrite the query or break it up into smaller queries."));
    }
    Ok(())
}

/// For everything that runs after the parser.
pub fn check() -> Result<(), SqlError> {
    if is_low() {
        return Err(limit_reached());
    }
    Ok(())
}

pub fn limit_reached() -> SqlError {
    SqlError::new(8631, 17, 1,
        "Internal error: Server stack limit has been reached. Please look for potentially deep nesting in your query, and try to simplify it.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descend(levels: usize) -> Result<usize, SqlError> {
        check()?;
        let frame = std::hint::black_box([0u8; 4096]);
        if levels == 0 { Ok(0) } else { descend(levels - 1).map(|n| n + 1 + usize::from(frame[0])) }
    }

    #[test]
    fn deep_recursion_is_an_error() {
        spawn(|| {
            assert_eq!(descend(100).unwrap(), 100);
            assert_eq!(descend(1_000_000).unwrap_err().number, 8631);
        }).unwrap().join().unwrap();
    }
}
