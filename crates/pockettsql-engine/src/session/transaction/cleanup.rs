//! Shared-cache DDL blocks sqlite3_prepare, even for ROLLBACK. Keep cleanup
//! programs outside the evictable statement cache for a TEMP-only transaction.
use super::raw_sqlite_error;
use rusqlite::{Connection, Result, ffi};
use std::{collections::HashSet, ffi::CStr, ptr::NonNull};

pub(in crate::session) struct Cleanup {
    rollback: Program,
    tables: Program,
    rewind: Program,
    commit: Program,
    identity: Option<Counter>,
    stamps: Option<Counter>,
}

struct Program(NonNull<ffi::sqlite3_stmt>);

// SAFETY: programs move exclusively with their owning SessionConn. No shared
// execution or transfer to a different SQLite handle is permitted.
unsafe impl Send for Program {}

impl Drop for Program {
    fn drop(&mut self) {
        unsafe {
            ffi::sqlite3_finalize(self.0.as_ptr());
        }
    }
}

impl Program {
    fn prepare(conn: &Connection, sql: &CStr) -> Result<Self> {
        let mut raw = std::ptr::null_mut();
        // SAFETY: static SQL and a live handle. SessionConn drops programs
        // before removing, replacing or dropping the connection.
        let rc = unsafe {
            ffi::sqlite3_prepare_v2(
                conn.handle(),
                sql.as_ptr(),
                -1,
                &mut raw,
                std::ptr::null_mut(),
            )
        };
        if rc != ffi::SQLITE_OK {
            return Err(raw_sqlite_error(conn, rc));
        }
        NonNull::new(raw)
            .map(Self)
            .ok_or(rusqlite::Error::InvalidQuery)
    }

    fn run(
        &self,
        conn: &Connection,
        args: &[i64],
        mut row: impl FnMut(*mut ffi::sqlite3_stmt) -> Result<()>,
    ) -> Result<()> {
        let stmt = self.0.as_ptr();
        let _reset = super::FastStmtGuard(stmt, true);
        // SAFETY: all programs belong to this connection. Bind integers by
        // value and consume each row synchronously before advancing.
        unsafe {
            assert_eq!(ffi::sqlite3_db_handle(stmt), conn.handle());
            for (i, value) in (1_i32..).zip(args) {
                let rc = ffi::sqlite3_bind_int64(stmt, i, *value);
                if rc != ffi::SQLITE_OK {
                    return Err(raw_sqlite_error(conn, rc));
                }
            }
            loop {
                match ffi::sqlite3_step(stmt) {
                    ffi::SQLITE_DONE => return Ok(()),
                    ffi::SQLITE_ROW => row(stmt)?,
                    rc => return Err(raw_sqlite_error(conn, rc)),
                }
            }
        }
    }

    fn execute(&self, conn: &Connection, args: &[i64]) -> Result<()> {
        self.run(conn, args, |_| Err(rusqlite::Error::ExecuteReturnedResults))
    }
}

struct Counter {
    read: Program,
    retain: Program,
}

#[derive(Default)]
pub(super) struct TempSnapshot {
    identities: Vec<(i64, i64)>,
    stamps: Vec<(i64, i64)>,
}

impl TempSnapshot {
    pub(super) fn is_empty(&self) -> bool {
        self.identities.is_empty() && self.stamps.is_empty()
    }
}

impl Counter {
    fn read(&self, conn: &Connection) -> Result<Vec<(i64, i64)>> {
        let mut values = Vec::new();
        self.read.run(conn, &[], |stmt| {
            // SAFETY: both counter selectors return two INTEGER columns.
            unsafe {
                for i in 0..2 {
                    if ffi::sqlite3_column_type(stmt, i) != ffi::SQLITE_INTEGER {
                        return Err(rusqlite::Error::InvalidQuery);
                    }
                }
                values.push((
                    ffi::sqlite3_column_int64(stmt, 0),
                    ffi::sqlite3_column_int64(stmt, 1),
                ));
            }
            Ok(())
        })?;
        Ok(values)
    }
}

impl Cleanup {
    pub(in crate::session) fn new(conn: &Connection) -> Result<Self> {
        Ok(Self {
            rewind: Program::prepare(conn, c"ROLLBACK TO __pql_tx_root")?,
            commit: Program::prepare(conn, c"COMMIT")?,
            identity: None,
            stamps: None,
            rollback: Program::prepare(conn, c"ROLLBACK")?,
            tables: Program::prepare(
                conn,
                c"SELECT name FROM sqlite_temp_master WHERE type='table'",
            )?,
        })
    }

    pub(super) fn rollback(&self, conn: &Connection) -> Result<()> {
        self.rollback.execute(conn, &[])
    }

    pub(super) fn tables(&self, conn: &Connection) -> Result<HashSet<String>> {
        let mut tables = HashSet::new();
        self.tables.run(conn, &[], |stmt| {
            // SAFETY: the schema name is copied before sqlite3_step advances.
            unsafe {
                let text = ffi::sqlite3_column_text(stmt, 0);
                if text.is_null() {
                    return Err(raw_sqlite_error(conn, ffi::SQLITE_NOMEM));
                }
                tables.insert(CStr::from_ptr(text.cast()).to_str()?.to_owned());
            }
            Ok(())
        })?;
        Ok(tables)
    }

    pub(super) fn rewind(&self, conn: &Connection) -> Result<()> {
        self.rewind.execute(conn, &[])
    }
    pub(super) fn commit(&self, conn: &Connection) -> Result<()> {
        self.commit.execute(conn, &[])
    }

    pub(in crate::session) fn refresh(&mut self, conn: &Connection) -> Result<()> {
        let tables = self.tables(conn)?;
        if !tables.contains("__pql_temp_identity_state") {
            self.identity = None;
        } else if self.identity.is_none() {
            // Session-local object IDs decrease monotonically. A dropped
            // object must never transfer its allocation to a later namesake.
            self.identity=Some(Counter{
                read:Program::prepare(conn,c"SELECT object_id,last_value FROM temp.__pql_temp_identity_state WHERE last_value IS NOT NULL")?,
                retain:Program::prepare(conn,c"UPDATE temp.__pql_temp_identity_state SET last_value=?2
                    WHERE object_id=?1 AND physical_name IN (SELECT name FROM temp.sqlite_master WHERE type='table')
                    AND (last_value IS NULL OR (increment>0 AND last_value<?2) OR (increment<0 AND last_value>?2))")?,
            });
        }
        if !tables.contains("__pql_temp_stamps") {
            self.stamps = None;
        } else if self.stamps.is_none() {
            self.stamps = Some(Counter {
                read: Program::prepare(
                    conn,
                    c"SELECT id,val FROM temp.__pql_temp_stamps WHERE id=1 AND val>0",
                )?,
                retain: Program::prepare(
                    conn,
                    c"UPDATE temp.__pql_temp_stamps SET val=?2 WHERE id=?1 AND val<?2",
                )?,
            });
        }
        Ok(())
    }

    pub(super) fn snapshot(&self, conn: &Connection) -> Result<TempSnapshot> {
        let mut snapshot = TempSnapshot::default();
        if let Some(counter) = &self.identity {
            snapshot.identities = counter.read(conn)?;
        }
        if let Some(counter) = &self.stamps {
            snapshot.stamps = counter.read(conn)?;
        }
        Ok(snapshot)
    }

    pub(super) fn retain(&self, conn: &Connection, snapshot: TempSnapshot) -> Result<()> {
        for (counter, values) in [
            (&self.identity, snapshot.identities),
            (&self.stamps, snapshot.stamps),
        ] {
            if let Some(counter) = counter {
                for (id, value) in values {
                    counter.retain.execute(conn, &[id, value])?;
                }
            }
        }
        Ok(())
    }
}
