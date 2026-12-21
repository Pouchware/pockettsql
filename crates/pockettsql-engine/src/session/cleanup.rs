//! Shared-cache DDL blocks sqlite3_prepare, even for ROLLBACK. Keep cleanup
//! programs outside the evictable statement cache for a TEMP-only transaction.
use super::raw_sqlite_error;
use rusqlite::{Connection, Result, ffi};
use std::{collections::HashSet, ffi::CStr, ptr::NonNull};

pub(super) struct Cleanup {
    rollback: Program,
    tables: Program,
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

    fn run(&self, conn: &Connection, mut row: impl FnMut(&str)) -> Result<()> {
        let stmt = self.0.as_ptr();
        let _reset = super::FastStmtGuard(stmt, false);
        // SAFETY: only the tables program returns rows, with one non-NULL
        // SQLite schema name, copied by the callback before the next step.
        unsafe {
            assert_eq!(ffi::sqlite3_db_handle(stmt), conn.handle());
            loop {
                match ffi::sqlite3_step(stmt) {
                    ffi::SQLITE_DONE => return Ok(()),
                    ffi::SQLITE_ROW => {
                        let text = ffi::sqlite3_column_text(stmt, 0);
                        if text.is_null() {
                            return Err(raw_sqlite_error(conn, ffi::SQLITE_NOMEM));
                        }
                        let name = CStr::from_ptr(text.cast()).to_str()?;
                        row(name);
                    }
                    rc => return Err(raw_sqlite_error(conn, rc)),
                }
            }
        }
    }
}

impl Cleanup {
    pub(super) fn new(conn: &Connection) -> Result<Self> {
        Ok(Self {
            rollback: Program::prepare(conn, c"ROLLBACK")?,
            tables: Program::prepare(
                conn,
                c"SELECT name FROM sqlite_temp_master WHERE type='table'",
            )?,
        })
    }

    pub(super) fn rollback(&self, conn: &Connection) -> Result<()> {
        self.rollback.run(conn, |_| {})
    }

    pub(super) fn tables(&self, conn: &Connection) -> Result<HashSet<String>> {
        let mut tables = HashSet::new();
        self.tables.run(conn, |name| {
            tables.insert(name.to_owned());
        })?;
        Ok(tables)
    }
}
