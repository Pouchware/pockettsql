//! Reserve disjoint ranges outside the caller's rollback domain. A client
//! can observe OUTPUT before COMMIT, so a value must survive even SIGKILL.
use parking_lot::Mutex;
use rusqlite::{Connection, Result, functions::FunctionFlags};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Weak},
};

const BLOCK: i64 = 4096;
type Domain = [u8; 16];

#[derive(Default)]
struct Lease {
    issued: i64,
    end: i64,
}

fn exhausted() -> rusqlite::Error {
    rusqlite::Error::UserFunctionError("ROWVERSION allocation exhausted".into())
}

impl Lease {
    fn next(&mut self, path: &Path, id: Domain, stored: i64) -> Result<i64> {
        let floor = self.issued.max(stored);
        if floor >= self.end {
            // Use a short-lived connection. Never attach this file to a user
            // transaction or hold its writer while acquiring the data writer.
            let mut db = Connection::open(path)?;
            db.execute_batch(
                "PRAGMA synchronous=FULL;
                CREATE TABLE IF NOT EXISTS leases(domain BLOB PRIMARY KEY, high INTEGER NOT NULL
                  CHECK(typeof(high)='integer' AND high>=0)) WITHOUT ROWID;",
            )?;
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let last: i64 = tx.query_row(
                "SELECT max(?2, coalesce((SELECT high FROM leases WHERE domain=?1),0))",
                rusqlite::params![id, floor],
                |r| r.get(0),
            )?;
            let end = last.saturating_add(BLOCK);
            if end == last {
                return Err(exhausted());
            }
            tx.execute(
                "INSERT OR REPLACE INTO leases(domain,high) VALUES(?1,?2)",
                rusqlite::params![id, end],
            )?;
            tx.commit()?;
            self.issued = last;
            self.end = end;
        }
        self.issued = self
            .issued
            .max(floor)
            .checked_add(1)
            .ok_or_else(exhausted)?;
        Ok(self.issued)
    }
}

type Ranges = Mutex<HashMap<Domain, Lease>>;
static DIRECTORIES: LazyLock<Mutex<HashMap<PathBuf, Weak<Ranges>>>> =
    LazyLock::new(Default::default);

pub(super) fn register(conn: &Connection) -> Result<()> {
    let disk = conn
        .path()
        .filter(|p| !p.is_empty())
        .and_then(|p| Path::new(p).parent())
        .map(|dir| {
            let path = dir.join(".pockettsql-rowversions.sqlite");
            let mut dirs = DIRECTORIES.lock();
            let ranges = dirs.get(&path).and_then(Weak::upgrade).unwrap_or_else(|| {
                dirs.retain(|_, weak| weak.strong_count() != 0);
                let ranges = Arc::new(Ranges::default());
                dirs.insert(path.clone(), Arc::downgrade(&ranges));
                ranges
            });
            (path, ranges)
        });
    conn.create_scalar_function(
        "tsql_next_stamp",
        2,
        FunctionFlags::SQLITE_UTF8,
        move |ctx| {
            let stored: i64 = ctx.get(0)?;
            let Some((path, ranges)) = &disk else {
                return stored.checked_add(1).ok_or_else(exhausted);
            };
            let id: Domain = ctx.get(1)?;
            ranges.lock().entry(id).or_default().next(path, id, stored)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leases_are_disjoint_even_after_lost_writes_and_at_exhaustion() {
        let path = std::env::temp_dir().join(format!(
            "pql-stamps-{}-{}.sqlite",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let id = [1; 16];
        let mut a = Lease::default();
        let mut b = Lease::default();
        assert_eq!(a.next(&path, id, 17).unwrap(), 18);
        assert_eq!(a.next(&path, id, 17).unwrap(), 19);
        let competing = b.next(&path, id, 17).unwrap();
        assert_eq!(competing, 18 + BLOCK);
        let later = a.next(&path, id, competing).unwrap();
        assert!(later > competing);
        assert!(Lease::default().next(&path, id, 17).unwrap() > later);
        assert_eq!(Lease::default().next(&path, [2; 16], 0).unwrap(), 1);
        let mut last = Lease::default();
        assert_eq!(last.next(&path, id, i64::MAX - 2).unwrap(), i64::MAX - 1);
        assert_eq!(last.next(&path, id, 0).unwrap(), i64::MAX);
        assert!(last.next(&path, id, 0).is_err());
        assert!(Lease::default().next(&path, id, 0).is_err());
        std::fs::remove_file(path).unwrap();
    }
}
