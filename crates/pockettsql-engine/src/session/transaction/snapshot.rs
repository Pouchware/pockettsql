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
            self.read_snap_wal_epoch = 0;
        }
    }

    /// Compiling a plan reads the catalog through this connection. A snapshot
    /// from before a schema change would cache the old columns as current.
    /// Also drops snapshots when `WriteCoordinator` signals a WAL wrap via
    /// `wal_reset_epoch`.
    #[inline]
    pub(in crate::session) fn retire_stale_snapshot(&mut self) {
        if self.read_snap_active {
            let wal_changed = self.read_snap_wal_epoch != self.instance.wal_reset_epoch();
            if wal_changed
                || self.read_snap_epoch != self.db_write_epoch.load(Ordering::Acquire)
            {
                self.release_read_snapshot();
                if wal_changed {
                    release_shard_read_snapshots();
                }
            }
        }
    }

    #[inline(always)]
    pub(in crate::session) fn prepare_read_snapshot(&mut self) -> Result<(), SqlError> {
        if !self.read_snap_allowed {
            return Ok(());
        }
        let epoch = self.db_write_epoch.load(Ordering::Acquire);
        let wal_epoch = self.instance.wal_reset_epoch();
        if self.read_snap_active
            && self.read_snap_epoch == epoch
            && self.read_snap_wal_epoch == wal_epoch
            && self.read_snap_ops < 4096
        {
            self.read_snap_ops += 1;
            return Ok(());
        }
        self.prepare_read_snapshot_slow(epoch, wal_epoch)
    }

    #[cold]
    #[inline(never)]
    fn prepare_read_snapshot_slow(&mut self, epoch: u64, wal_epoch: u64) -> Result<(), SqlError> {
        let wal_changed = self.read_snap_active && self.read_snap_wal_epoch != wal_epoch;
        if self.read_snap_active
            && (self.read_snap_epoch != epoch || wal_changed || self.read_snap_ops >= 4096)
        {
            self.release_read_snapshot();
            if self.read_snap_active {
                return Err(SqlError::internal("Cannot release stale read snapshot."));
            }
            if wal_changed {
                release_shard_read_snapshots();
            }
        }
        if !self.read_snap_active && begin(&self.conn) {
            self.read_snap_active = true;
            self.read_snap_epoch = epoch;
            self.read_snap_wal_epoch = wal_epoch;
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

#[cfg(test)]
#[test]
fn committed_reader_shares_cancellation_and_never_hides_local_data() {
    let engine = crate::Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    s.execute_batch("CREATE TABLE t(id int PRIMARY KEY); CREATE TABLE #scratch(id int)").unwrap();
    s.execute_batch("BEGIN TRAN; INSERT #scratch VALUES(1); SAVE TRAN before_write").unwrap();
    let reader_for = |s: &mut Session, sql: &str| {
        let batch = parse_batch(sql).unwrap();
        let Stmt::Select(sel) = &batch.statements[0] else { panic!("expected query") };
        s.committed_reader(&sel.table_references()).unwrap()
    };
    assert!(reader_for(&mut s, "SELECT id FROM #scratch").is_none());
    assert!(reader_for(&mut s, "SELECT id FROM t WHERE id IN (SELECT id FROM #scratch)").is_none());
    let reader = reader_for(&mut s, "SELECT id FROM t").unwrap();
    assert_eq!(reader.execute_batch("CREATE TABLE invalid(i INT)").unwrap_err().sqlite_error_code(),
        Some(rusqlite::ErrorCode::ReadOnly));
    s.cancel_flag.store(true, Ordering::Release);
    let err = reader.execute_batch("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
        SELECT sum(i) FROM n").unwrap_err();
    assert_eq!(err.sqlite_error_code(), Some(rusqlite::ErrorCode::OperationInterrupted));
    s.finish_attention();
    drop(reader);
    s.execute_batch("INSERT t VALUES(7)").unwrap();
    assert!(reader_for(&mut s, "SELECT id FROM t").is_none());
    let out = s.execute_batch("SELECT id FROM t").unwrap();
    let ExecOutput::ResultSet(rows) = &out[0] else { panic!("expected row") };
    assert_eq!(rows.rows, vec![vec![SqlValue::Int(7)]]);
    s.rollback_tx(Some("before_write")).unwrap();
    s.commit_tx().unwrap();
}
