//! Decide implicit scope and storage requirements before dispatch.
use super::*;
use crate::session::stmt_dispatch::runs_statements;

fn stmt_starts_implicit_tx(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Insert(_)
        | Stmt::Update(_)
        | Stmt::Delete(_)
        | Stmt::Merge(_)
        | Stmt::TruncateTable { .. } => true,
        // An explicit SQL BEGIN nests inside the unnamed implicit transaction.
        // Driver BEGIN is a separate protocol request, not an SQL statement.
        Stmt::BeginTran { .. } => true,
        Stmt::Select(sel) => table_access::Access::default().select(sel),
        Stmt::SelectAssign(sel) => table_access::Access::default().assignment(sel),
        Stmt::SetVar { value, .. } => table_access::Access::default().expr(value),
        Stmt::Declare(vars) => vars.iter().filter_map(|v| v.init.as_ref())
            .any(|e| table_access::Access::default().expr(e)),
        _ => {
            stmt_is_ddl_like(stmt)
                && !matches!(
                    stmt,
                    Stmt::CreateDatabase { .. }
                        | Stmt::DropDatabase { .. }
                        | Stmt::AlterDatabase { .. }
                )
        }
    }
}

impl Session {
    pub(in crate::session) fn prepare_statement_transaction(&mut self, stmt: &Stmt) -> Result<(), SqlError> {
        self.transaction.require_usable()?;
        if !(self.showplan_text || self.showplan_xml || self.showplan_all)
            && self.implicit_transactions && self.transaction.depth() == 0 && stmt_starts_implicit_tx(stmt) {
            self.begin_tx()?;
            // Implicit BEGIN has no SQL text in the enclosing request.
            if self.in_execute_batch && self.replay_enabled() {
                self.journal_request(&self.current_db(), "BEGIN TRANSACTION;", false)?;
            }
        }
        // SQLite TEMP writes need rollback scope, but reserving the main
        // writer here would block unrelated DDL on every other connection.
        if self.transaction.depth() > 0 && !self.transaction.storage_active() {
            let target = match stmt {
                Stmt::Insert(i) => Some(&i.table),
                Stmt::Update(u) => Some(&u.target),
                Stmt::Delete(d) => Some(&d.target),
                Stmt::CreateTable(create) => Some(&create.name),
                Stmt::DropTable { name, .. } | Stmt::TruncateTable { name, .. } => Some(name),
                Stmt::CreateIndex(create) => Some(&create.table),
                Stmt::AlterTable(alter) => Some(&alter.name),
                Stmt::Select(select) => select.body.into_target(),
                _ => None,
            };
            if target.is_some_and(|name| name.parts.len() == 1
                && name.table_name().starts_with(['#', '@']) && !name.table_name().starts_with("##")) {
                self.materialize_storage(false)?;
            }
        }
        self.store_writes_for(stmt)?;
        let reads = match stmt {
            // The statements of a procedure decide for themselves.
            Stmt::Exec(call) => runs_statements(call),
            // A cursor does not see writes that storage does not have yet.
            Stmt::DeclareCursor { .. } | Stmt::DeclareCursorVar(_) | Stmt::SetCursorVar { .. } | Stmt::OpenCursor { .. }
            | Stmt::FetchCursor { .. } | Stmt::CloseCursor { .. } | Stmt::DeallocateCursor { .. } => !self.has_staged_ops(),
            _ => false,
        };
        if self.transaction.depth() > 0
            && !self.transaction.storage_active()
            && !reads
            && !matches!(
                stmt,
                Stmt::Select(_)
                    | Stmt::Insert(_)
                    | Stmt::Update(_)
                    | Stmt::Delete(_)
                    | Stmt::BeginTran { .. }
                    | Stmt::CommitTran { .. }
                    | Stmt::RollbackTran { .. }
                    | Stmt::SaveTran { .. }
                    | Stmt::WaitForDelay(_)
                    | Stmt::WaitForTime(_)
                    | Stmt::SetOption(_)
                    | Stmt::SetVar { .. }
                    | Stmt::SelectAssign(_)
                    | Stmt::Declare(_)
                    | Stmt::DeclareTable { .. }
                    | Stmt::Print(_)
                    | Stmt::Kill(_)
                    | Stmt::If { .. }
                    | Stmt::While { .. }
                    | Stmt::BeginEnd(_)
                    | Stmt::TryCatch { .. }
                    | Stmt::Return(_)
                    | Stmt::Break
                    | Stmt::Continue
                    | Stmt::Goto(_)
                    | Stmt::Label(_)
                    | Stmt::Throw(_)
                    | Stmt::RaisError { .. }
                    | Stmt::UseDatabase { .. }
                    | Stmt::NoOp
            )
        {
            self.materialize_tx_to_sqlite()?;
        }
        Ok(())
    }
}

impl Session {
    /// Storage gets the first writes of a transaction only when something
    /// needs them. An expression that reads a table does.
    pub(in crate::session) fn store_writes_for(&mut self, stmt: &Stmt) -> Result<(), SqlError> {
        if self.has_staged_ops() && table_access::expressions_read(stmt) {
            self.materialize_tx_to_sqlite()?;
        }
        Ok(())
    }

    /// SQLite resolves duplicate savepoint names from the inside out. Each
    /// nested operation releases only its own mark. A failed RELEASE (e.g.
    /// deferred FK violation) still needs the same cleanup as a failed body.
    pub(in crate::session) fn with_statement_boundary(
        &mut self,
        reserve_writer: bool,
        execute: impl FnOnce(&mut Self) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        self.transaction.require_usable()?;
        if !self.cold().variable_write {
            self.require_committable()?;
        }
        let outer = reserve_writer && self.conn.is_autocommit();
        if outer {
            retry_busy_cancellable(&self.cancel_flag, || self.conn.execute_batch("BEGIN IMMEDIATE"))
                .map_err(|e| self.map_sqlite_err(e))?;
        } else {
            self.conn.execute_batch("SAVEPOINT __pql_statement").map_err(|e| self.map_sqlite_err(e))?;
        }
        self.cold_mut().open_boundaries += 1;
        self.cold_mut().failed_in_trigger = false;
        let ended = self.transaction.ended_count();
        let result = execute(self);
        self.cold_mut().open_boundaries -= 1;
        // A trigger can end the transaction and begin another one, which does not have the savepoint.
        if !outer && self.transaction.ended_count() != ended && self.transaction.depth() > 0 {
            if result.is_err() {
                self.observe_storage_error();
            }
            return result;
        }
        let result = result.and_then(|()| {
            if outer {
                self.flush_captures()?;
            }
            self.conn.execute_batch(if outer { "COMMIT" } else { "RELEASE __pql_statement" })
                .map_err(|e| self.map_sqlite_err(e))
        });
        if result.is_err() {
            self.observe_storage_error();
        }
        if result.is_err() && !self.conn.is_autocommit() {
            // The values that the statement and its triggers took stay used. A
            // write whose own row fails counts its values itself.
            let counters = if outer || !self.cold().failed_in_trigger { None } else { self.allocation_counters().ok() };
            let unwind = if outer { "ROLLBACK" } else { "ROLLBACK TO __pql_statement; RELEASE __pql_statement" };
            if let Err(error) = self.conn.execute_batch(unwind) {
                self.note_failed_cleanup();
                return Err(self.map_sqlite_err(error));
            }
            if let Some(counters) = counters {
                self.retain_allocation_counters(counters, None)?;
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_statement_failure_preserves_outer_writes_and_user_marks() {
        let engine = crate::Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.conn.execute_batch("CREATE TEMP TABLE boundary_test(i INTEGER)").unwrap();
        s.begin_tx().unwrap();
        s.save_tx("user_mark").unwrap();
        s.materialize_tx_to_sqlite().unwrap();
        s.with_statement_boundary(false, |outer| {
            outer.conn.execute_batch("INSERT INTO boundary_test VALUES(1)").unwrap();
            let error = outer.with_statement_boundary(true, |inner| {
                inner.conn.execute_batch("INSERT INTO boundary_test VALUES(2)").unwrap();
                Err(SqlError::new(50001, 16, 1, "abort inner"))
            }).unwrap_err();
            assert_eq!(error.number, 50001);
            Ok(())
        }).unwrap();
        let sum = |session: &Session| session.conn.query_row(
            "SELECT COALESCE(SUM(i),0) FROM boundary_test", [], |row| row.get::<_, i64>(0)
        ).unwrap();
        assert_eq!(sum(&s), 1);
        s.rollback_tx(Some("user_mark")).unwrap();
        assert_eq!(sum(&s), 0);
        s.commit_tx().unwrap();
    }

    #[test]
    fn failed_outer_release_unwinds_the_write() {
        let engine = crate::Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.conn.execute_batch("PRAGMA foreign_keys=ON;
            CREATE TEMP TABLE parent(i INTEGER PRIMARY KEY);
            CREATE TEMP TABLE child(i INTEGER REFERENCES parent(i) DEFERRABLE INITIALLY DEFERRED);").unwrap();
        for reserve in [false, true] {
            let result = s.with_statement_boundary(reserve, |session| {
                session.conn.execute_batch("INSERT INTO child VALUES(1)").unwrap();
                Ok(())
            });
            assert!(result.is_err());
            assert!(s.conn.is_autocommit());
            assert_eq!(s.conn.query_row("SELECT COUNT(*) FROM child", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        }
    }
}

#[cfg(test)]
#[test]
fn query_store_failure_requeues_counters_without_committing_a_prefix() {
    let engine = crate::Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let sql = "SELECT 47911";
    s.instance.record_query_store_fast("master", sql, 12, 1000);
    s.conn.execute_batch("CREATE TEMP TRIGGER fail_stats BEFORE INSERT ON __sys_query_store_runtime_stats
        BEGIN SELECT RAISE(ABORT, 'injected stats error'); END;").unwrap();
    assert!(s.flush_query_store_for_current_db().is_err());
    assert!(s.conn.is_autocommit());
    assert!(s.query_store.has_dirty.load(Ordering::Acquire));
    let count = |session: &Session| session.conn.query_row(
        "SELECT COUNT(*) FROM __sys_query_store_query_text WHERE query_sql_text = ?1",
        [sql], |row| row.get::<_, i64>(0)
    ).unwrap();
    assert_eq!(count(&s), 0);
    s.conn.execute_batch("DROP TRIGGER fail_stats").unwrap();
    s.begin_tx().unwrap();
    assert!(s.flush_query_store_for_current_db().is_err());
    assert_eq!(s.transaction.depth(), 1);
    s.rollback_tx(None).unwrap();
    s.flush_query_store_for_current_db().unwrap();
    assert_eq!(count(&s), 1);
}

#[cfg(test)]
mod cleanup_failures {
    use super::*;
    use rusqlite::ffi;
    use std::ffi::{CStr, c_char, c_int, c_void};

    unsafe extern "C" fn deny_rollback(
        _: *mut c_void, action: c_int, op: *const c_char, _: *const c_char,
        _: *const c_char, _: *const c_char,
    ) -> c_int {
        if matches!(action, ffi::SQLITE_TRANSACTION | ffi::SQLITE_SAVEPOINT)
            && !op.is_null()
            // SAFETY: SQLite supplies a NUL-terminated operation name for this callback.
            && unsafe { CStr::from_ptr(op) }.to_bytes() == b"ROLLBACK"
        {
            ffi::SQLITE_DENY
        } else {
            ffi::SQLITE_OK
        }
    }

    fn deny(session: &Session, active: bool) {
        // SAFETY: no callback state, connection used synchronously in this test.
        let rc = unsafe {
            ffi::sqlite3_set_authorizer(session.conn.handle(), active.then_some(deny_rollback), std::ptr::null_mut())
        };
        assert_eq!(rc, ffi::SQLITE_OK);
    }

    #[test]
    fn unowned_write_is_quarantined_until_full_reset() {
        let engine = crate::Engine::new(Instance::in_memory().unwrap());
        for reserve in [true, false] {
            let mut s = engine.open_session("master", "sa").unwrap();
            s.conn.execute_batch("CREATE TEMP TABLE pending(i INTEGER)").unwrap();
            deny(&s, true);
            let result = s.with_statement_boundary(reserve, |inner| {
                inner.conn.execute_batch("INSERT INTO pending VALUES(1)").unwrap();
                Err(SqlError::internal("injected write failure"))
            });
            assert!(result.is_err());
            assert!(!s.conn.is_autocommit());
            assert!(s.begin_tx().is_err());
            assert!(s.execute_batch("SELECT 1").is_err());
            assert!(s.reset_connection(true).is_err());
            assert!(s.reset_connection(false).is_err());
            deny(&s, false);
            if reserve {
                s.reset_connection(false).unwrap();
            } else {
                s.execute_rpc(RpcCall {
                    proc_name: "sys.sp_reset_connection".into(), proc_id: None, params: vec![],
                }).unwrap();
            }
            assert!(s.conn.is_autocommit());
            assert_eq!(s.conn.query_row("SELECT COUNT(*) FROM pending", [], |r| r.get::<_,i64>(0)).unwrap(), 0);
            s.execute_batch("SELECT 1").unwrap();
        }
    }

    #[test]
    fn user_rollback_failure_keeps_depth_and_blocks_commit_until_retry() {
        let engine = crate::Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.begin_tx().unwrap();
        s.materialize_tx_to_sqlite().unwrap();
        s.conn.execute_batch("CREATE TEMP TABLE must_disappear(i INTEGER)").unwrap();
        deny(&s, true);
        assert!(s.rollback_tx(None).is_err());
        assert_eq!((s.transaction.depth(), s.transaction.xact_state()), (1, -1));
        assert_eq!(s.commit_tx().unwrap_err().number, 3930);
        deny(&s, false);
        s.rollback_tx(None).unwrap();
        assert_eq!((s.transaction.depth(), s.transaction.xact_state()), (0, 0));
        assert!(s.conn.is_autocommit());
        assert!(!s.temp_storage_names().unwrap().contains("must_disappear"));
    }

    #[test]
    fn failed_replica_cleanup_blocks_unrelated_requests() {
        let engine = crate::Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        deny(&s, true);
        let result: Result<(), SqlError> = s.with_replica_boundary(|session| {
            session.conn.execute_batch("CREATE TEMP TABLE partial(i INTEGER)").unwrap();
            Err(SqlError::internal("replica refused"))
        });
        assert!(result.is_err());
        assert!(!s.conn.is_autocommit());
        assert!(s.execute_batch("SELECT 1").is_err());
        deny(&s, false);
        s.reset_connection(false).unwrap();
        assert!(s.conn.is_autocommit());
        assert!(!s.temp_storage_names().unwrap().contains("partial"));
    }

    #[test]
    fn sqlite_automatic_rollback_cannot_leak_a_followup_write() {
        let engine = crate::Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE dbo.abort_test(i int PRIMARY KEY)").unwrap();
        s.conn.execute_batch("CREATE TEMP TABLE abort_source(i INTEGER UNIQUE ON CONFLICT ROLLBACK)").unwrap();
        s.begin_tx().unwrap();
        s.materialize_tx_to_sqlite().unwrap();
        let result = s.with_statement_boundary(false, |inner| {
            inner.conn.execute_batch("INSERT INTO abort_source VALUES(1),(1)")
                .map_err(|e| inner.map_sqlite_err(e))
        });
        assert!(result.is_err());
        assert!(s.conn.is_autocommit());
        assert_eq!(s.transaction.xact_state(), -1);
        let errors: Vec<i32> = s.execute_batch_stream("INSERT dbo.abort_test VALUES(42)").iter().filter_map(|output| match output {
            pockettsql_types::ExecOutput::Error(error) => Some(error.number),
            _ => None,
        }).collect();
        assert_eq!(errors, [3930, 3998]);
        // The end of the batch rolls the transaction back.
        assert_eq!(s.commit_tx().unwrap_err().number, 3902);
        assert_eq!(s.transaction.depth(), 0);
        s.execute_batch("INSERT dbo.abort_test VALUES(42)").unwrap();
    }
}
