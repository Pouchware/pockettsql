//! Read-only SQLite transactions used by scans and the per-shard cache.
use super::*;

#[inline]
fn control(conn: &rusqlite::Connection, sql: &'static std::ffi::CStr) -> bool {
    // SAFETY: the connection stays borrowed throughout sqlite3_exec. There
    // are no callbacks or result buffers and all commands are static.
    unsafe {
        rusqlite::ffi::sqlite3_exec(
            conn.handle(), sql.as_ptr(), None, std::ptr::null_mut(), std::ptr::null_mut(),
        ) == rusqlite::ffi::SQLITE_OK
    }
}

#[inline]
fn begin(conn: &rusqlite::Connection) -> bool {
    conn.is_autocommit() && control(conn, c"BEGIN DEFERRED;")
}

#[inline]
fn end(conn: &rusqlite::Connection) -> bool {
    conn.is_autocommit() || control(conn, c"COMMIT;") || control(conn, c"ROLLBACK;")
}

#[cfg(unix)]
pub(in crate::session) struct ScanGuard<'a>(&'a rusqlite::Connection);

#[cfg(unix)]
impl<'a> ScanGuard<'a> {
    pub(in crate::session) fn begin(conn: &'a rusqlite::Connection) -> Option<Self> {
        begin(conn).then(|| Self(conn))
    }
}

#[cfg(unix)]
impl Drop for ScanGuard<'_> {
    fn drop(&mut self) {
        end(self.0);
    }
}

/// Drop stale WAL readers, discarding connections that cannot be reset.
#[inline]
pub fn release_shard_read_snapshots() {
    SHARD_CONN_POOL.with(|pool| {
        pool.borrow_mut().retain_mut(|entry| {
            if entry.read_snapshot_active {
                if !end(&entry.conn) {
                    return false;
                }
                entry.read_snapshot_active = false;
            }
            true
        });
    });
}

impl Session {
    #[inline]
    pub fn has_read_snapshot(&self) -> bool {
        self.read_snap_active
    }

    #[inline]
    pub fn release_read_snapshot(&mut self) {
        if self.read_snap_active && end(&self.conn) {
            self.read_snap_active = false;
            self.read_snap_ops = 0;
        }
    }

    #[inline]
    pub(in crate::session) fn prepare_read_snapshot(&mut self) -> Result<(), SqlError> {
        if !self.read_snap_allowed {
            return Ok(());
        }
        let epoch = self.db_write_epoch.load(Ordering::Acquire);
        if self.read_snap_active && (self.read_snap_epoch != epoch || self.read_snap_ops >= 4096) {
            self.release_read_snapshot();
            if self.read_snap_active {
                return Err(SqlError::internal("Cannot release stale read snapshot."));
            }
        }
        if !self.read_snap_active && begin(&self.conn) {
            self.read_snap_active = true;
            self.read_snap_epoch = epoch;
            self.read_snap_ops = 0;
        }
        if self.read_snap_active {
            self.read_snap_ops += 1;
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
#[test]
fn failed_scan_acquisition_cannot_end_the_callers_transaction() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("BEGIN; CREATE TABLE keep(i INTEGER)").unwrap();
    assert!(ScanGuard::begin(&conn).is_none());
    assert!(!conn.is_autocommit());
    conn.execute_batch("ROLLBACK").unwrap();
    drop(ScanGuard::begin(&conn).unwrap());
    assert!(conn.is_autocommit());
}
