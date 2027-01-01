//! Session transaction coordinator. Lifecycle state and error disposition
//! are isolated from the storage, journal and protocol adapters.
pub(super) mod cleanup;
pub mod events;
mod publication;
mod state;
mod statement;
pub(super) mod temp_copy;
pub(super) mod snapshot;
pub(super) mod failure;
pub(super) use state::State;
use pockettsql_types::collation::Name;
use state::RollbackTarget;
use super::format_mstvf::*;
use super::helpers::*;
use super::*;

/// A secondary database connection participating in the active transaction.
/// `Resources::enlisted_dbs` stays empty on all single-database transactions,
/// imposing zero allocation or coordination overhead on the single-DB path.
pub(in crate::session) struct EnlistedDb {
    pub(in crate::session) canonical_db: String,
    pub(in crate::session) db_lower: String,
    pub(in crate::session) conn: SessionConn,
    pub(in crate::session) db_pin: Option<Arc<()>>,
    pub(in crate::session) attached_dbs: HashMap<String, (String, Arc<()>)>,
    pub(in crate::session) storage_active: bool,
    pub(in crate::session) has_writes: bool,
    pub(in crate::session) has_ddl: bool,
    pub(in crate::session) touched_rows: Vec<(i64, String)>,
    pub(in crate::session) bulk_untrusted: Vec<(&'static str, i64, i64)>,
    pub(in crate::session) collation: &'static pockettsql_types::CollationInfo,
    pub(in crate::session) compat_level: i32,
}

#[derive(Default)]
pub(super) struct Resources {
    // Never share a committed reader across logical transactions.
    pub(in crate::session) committed_reader: Option<(u64, Connection)>,
    archive: Option<publication::Record>,
    pub(super) snapshot_ver: Option<pockettsql_catalog::locks::SnapshotPin>,
    pub(super) touched_rows: Vec<(i64, String)>,
    pub(in crate::session) staged_ops: Vec<StagedTxOp>,
    pub(super) queued_as_writer: bool,
    // Catalog, parent and constraint IDs whose trust was lost to bulk loads.
    pub(in crate::session) bulk_untrusted: Vec<(&'static str, i64, i64)>,
    /// Sequences that DDL has changed: `(savepoint_depth, db, schema, name, prev_state, restarted)`.
    altered_sequences: Vec<(usize, String, String, String, Option<SequenceState>, bool)>,
    /// How many statements were open when storage got each user savepoint.
    mark_boundaries: RefCell<HashMap<usize, u32>>,
    /// Other databases enlisted in the active transaction (keyed by lowercase DB name).
    pub(in crate::session) enlisted_dbs: HashMap<String, EnlistedDb>,
}

// Savepoints use default case-insensitive identifier comparison. The
// outer transaction name, in contrast, is matched exactly.
fn savepoint_key(name: &str) -> String {
    pockettsql_types::Collation::default().fold(name.trim_end_matches(' '))
}

// A duplicate key can commit allocation state while rejecting every row.
// Keep the client diagnostic separate from failure of the storage boundary.
enum BulkOutcome {
    Inserted(u64),
    Conflict(SqlError),
}

fn identity_replay(schema: &str, table: &str, last: i64) -> String {
    format!("DBCC CHECKIDENT ([{}].[{}], RESEED, {last}) WITH PQL_LAST_VALUE;", schema.replace(']', "]]"), table.replace(']', "]]"))
}

enum AllocationSnapshot {
    Temp(cleanup::TempSnapshot),
    Persistent(CatalogSnapshot),
}

struct CatalogSnapshot {
    schema: String,
    rowversion: i64,
    // Increment zero denotes SQLite-managed AUTOINCREMENT.
    identities: Vec<(i64, String, i64, i64)>,
}

impl Session {
    // A rollback can undo the DROP of a previous borrower's temporary
    // table. Retain only storage names until the transaction ends, never
    // user-visible metadata that reconciliation could republish.
    fn purge_retired_temp_storage(&mut self) -> Result<(), SqlError> {
        for physical in &self.cold().retired_temp_storage {
            self.conn.execute(
                &format!("DROP TABLE IF EXISTS temp.{}", sqlite_ident(physical)), [],
            ).map_err(|e| self.map_sqlite_err(e))?;
        }
        if !self.transaction.storage_active() {
            self.cold_mut().retired_temp_storage.clear();
        }
        Ok(())
    }

    fn reset_session_storage(&mut self) -> Result<(), SqlError> {
        self.runtime.write().temp_object_ids.clear();
        if let Some(c) = self.cold.as_deref_mut() {
            c.retired_temp_storage
                .extend(c.temp_tables.drain().map(|(_, meta)| meta.physical_name));
            c.retired_temp_storage
                .extend(c.dropped_temps.drain().map(|(name, _)| name));
            c.temp_definitions.clear();
        }
        self.purge_retired_temp_storage()?;
        self.conn
            .execute_batch(
                "DROP TABLE IF EXISTS temp.__pql_temp_stats;
                 DROP TABLE IF EXISTS temp.__pql_temp_index_opts;",
            )
            .map_err(|e| self.map_sqlite_err(e))?;

        self.detach_databases()
    }

    /// SQLite owns attachments until DETACH or connection close. Preserve
    /// the mapping while a retained transaction may still use them.
    pub(super) fn detach_databases(&mut self) -> Result<(), SqlError> {
        if !self.transaction.storage_active() && self.has_attached_dbs() {
            self.conn.clear_fast_stmts();
            self.conn.flush_prepared_statement_cache();
            let mut attached_opt = self.attached_dbs.borrow_mut();
            if let Some(attached) = attached_opt.as_deref_mut() {
                while let Some((key, (alias, _))) = attached.iter().next() {
                    self.conn
                        .execute(&format!("DETACH DATABASE {}", sqlite_ident(alias)), [])
                        .map_err(|e| self.map_sqlite_err(e))?;
                    let key = key.clone();
                    attached.remove(&key);
                }
            }
            *attached_opt = None;
        }
        Ok(())
    }

    pub fn reset_connection(&mut self, skip_tran: bool) -> Result<Option<(String, String)>, SqlError> {
        if skip_tran {
            self.transaction.require_usable()?;
        }
        // Fast path for warm connection pools (go-mssqldb, SqlClient, tedious):
        // when no session state was dirtied since creation or the previous reset,
        // skip global lock-manager mutexes, RwLock writes, heap string allocations,
        // prepared-statement invalidation, and PRAGMA shrink_memory.
        if self.reset_clean && self.transaction.depth() == 0 && !self.transaction.storage_active() {
            self.rowcount = 0;
            if let Some(c) = self.cold.as_deref_mut() {
                c.last_identity = None;
                c.scope_identity = None;
            }
            self.last_error = 0;
            self.maybe_sync_db_cache();
            return Ok(None);
        }
        self.release_read_snapshot();
        if !skip_tran {
            if self.transaction.depth() > 0 {
                self.rollback_tx(None)?;
            }
            if self.conn.is_attached() && !self.conn.is_autocommit() {
                self.conn.execute_batch("ROLLBACK").map_err(|e| self.map_sqlite_err(e))?;
            }
            self.transaction.storage_ended();
            self.instance
                .app_locks
                .release_all_for_owner(LockOwner::Transaction(self.session_id));
            self.instance.lock_manager.release_all(self.session_id);
            if self.cursor_close_on_commit
                && let Some(c) = self.cold.as_deref_mut()
            {
                for cs in c.cursors.values_mut() {
                    cs.is_open = false;
                }
                for cs in c.global_cursors.values_mut() {
                    cs.is_open = false;
                }
                self.sync_cursor_status();
            }
        }
        if self.conn.is_attached() {
            self.reset_session_storage()?;
        }
        self.instance.app_locks.release_all_for_owner(LockOwner::Session(self.session_id));
        let retain_transaction = skip_tran && self.transaction.depth() > 0;
        self.rowcount = 0;
        self.last_error = 0;
        self.nocount = false;
        self.xact_abort = false;
        self.runtime.write().session_context.clear();
        self.fmtonly = false;
        self.noexec = false;
        self.stats_io = false;
        self.stats_time = false;
        self.showplan_text = false;
        self.showplan_xml = false;
        self.showplan_all = false;
        self.textsize = 2_147_483_647;
        {
            let mut rt = self.runtime.write();
            rt.proc_id = 0;
            rt.cursor_rows = 0;
            rt.cursor_status.clear();
            rt.trigger_stack.clear();
            rt.open_symmetric_keys.clear();
            rt.current_user_name = "dbo".into();
            rt.impersonating_db_user = false;
        }
        self.implicit_transactions = false;
        self.rowcount_limit = 0;
        self.datefirst = 7;
        self.ansi_nulls = true;
        self.concat_null_yields_null = true;
        self.quoted_identifier = true;
        self.arithabort = false;
        self.arithignore = false;
        self.ansi_warnings = true;
        self.ansi_padding = true;
        self.ansi_null_dflt_on = true;
        self.cursor_close_on_commit = false;
        if !retain_transaction {
            self.isolation_level = IsolationLevel::ReadCommitted;
        }
        self.lock_timeout_ms = -1;
        self.numeric_roundabort = false;
        self.parseonly = false;
        self.deadlock_priority = 0;
        // Reclaim all lazily allocated cold state on connection reset!
        if !retain_transaction {
            self.cold = None;
            self.tx_resources = None;
        } else if let Some(c) = self.cold.as_deref_mut() {
            c.vars.clear();
            c.prepared.clear();
            c.last_identity = None;
            c.scope_identity = None;
            c.try_depth = 0;
            c.last_catch_error = None;
            c.identity_insert_table = None;
            c.pending_bulk = None;
            c.nestlevel = 0;
            c.xml_docs.clear();
            c.cursors.clear();
            c.global_cursors.clear();
            c.cursor_vars.clear();
            c.cursor_output_handoff.clear();
            c.last_cursor_rows = 0;
            c.api_cursors.clear();
            c.api_prepared_cursors.clear();
            c.fetch_status = 0;
            c.proc_id_stack.clear();
            c.user_stack.clear();
            c.app_role_cookie = None;
            c.language = "us_english".into();
            c.dateformat = "mdy".into();
            c.context_info = None;
            c.proc_stack.clear();
            c.module_name = None;
            c.module_schema = None;
            c.last_catch_procedure = None;
            c.active_trigger_stack.clear();
            c.ownership_chain_schema = None;
            c.in_ddl_trigger = false;
            c.ddl_trigger_rolled_back = false;
        }
        self.instance.lock_manager.clear_session(self.session_id);
        self.record_input("");
        self.activity.end();
        self.runtime.write().trigger_stack.clear();
        self.sync_runtime_set_options();

        let cur = self.current_db();
        if !skip_tran && !cur.same_name(&self.initial_db) {
            let login = self.runtime.read().login_name.clone();
            let pin = self.instance.acquire_db_access(
                &self.initial_db,
                self.session_id,
                &login,
                &self.db_access_revoked,
                &self.cancel_flag,
            )?;
            let slot = RuntimeSlot::new(Arc::clone(&self.runtime));
            let (canonical, conn) = self
                .instance
                .open_database_connection_with_slot(&self.initial_db, slot.clone())?;
            self.conn.clear_fast_stmts();
            self.conn.replace(conn, slot);
            self.db_collation = self.runtime.read().collation;
            self.default_collation = self.db_collation.name == pockettsql_types::DEFAULT_COLLATION;
            self.db_pin = Some(pin);
            self.attach_scalar_udf_hook();
            self.transaction.finish();
            self.tx_resources = None;
            self.refresh_db_schema_handle(&canonical);
            self.reset_clean = true;
            return Ok(Some((cur, canonical)));
        }
        if !skip_tran {
            let completed = self.transaction.finish();
            self.tx_resources = None;
            if completed.ddl {
                let cur_db = self.current_db();
                self.instance.bump_db_schema_version(&cur_db);
                self.conn.clear_fast_stmts();
                self.conn.flush_prepared_statement_cache();
                let ver = self.db_schema_ver.load(Ordering::Acquire);
                self.catalog_cache.clear(ver);
                clear_thread_plan_l1_caches();
            }
            self.reset_clean = true;
        }
        self.maybe_sync_db_cache();
        Ok(None)
    }

    /// Arm before dispatch. An attention may arrive before the worker starts.
    pub fn interrupt_handle(&self) -> (rusqlite::InterruptHandle, Arc<AtomicBool>) {
        self.cancel_flag.store(false, Ordering::Release);
        (self.conn.get_interrupt_handle(), Arc::clone(&self.cancel_flag))
    }

    /// Let other sessions see how many transactions this one has open.
    pub fn publish_open_transactions(&self) {
        let open = self.transaction.depth();
        if self.runtime.read().open_transactions != open {
            self.runtime.write().open_transactions = open;
        }
    }

    /// Clear only at the outer request boundary. Nested SQL must not
    /// consume an attention that still applies to its calling request.
    /// The end of a request.
    pub(super) fn finish_attention(&self) {
        if !self.in_execute_batch {
            self.activity.end();
            self.publish_open_transactions();
        }
        if !self.in_execute_batch && self.cancel_flag.load(Ordering::Acquire) {
            self.cancel_flag.store(false, Ordering::Release);
        }
    }

    pub(super) fn check_attention(&self) -> Result<(), SqlError> {
        if self.cancel_flag.load(Ordering::Acquire) {
            return Err(SqlError::cancelled());
        }
        Ok(())
    }

    pub fn cancel_pending_bulk(&mut self) {
        if let Some(c) = self.cold.as_deref_mut() {
            c.pending_bulk = None;
        }
    }

    pub fn execute_bulk_rows(
        &mut self,
        wire_col_names: &[String],
        rows: Vec<Vec<SqlValue>>,
    ) -> Result<u64, SqlError> {
        self.reset_clean = false;
        self.release_read_snapshot();
        let _clock = self.hold_clock(true);
        let _collation = self.enter_database_collation();
        {
            let mut rt = self.runtime.write();
            (rt.ignore_duplicates, rt.duplicates_ignored) = (true, 0);
        }
        let result = self.transaction.require_usable()
            .and_then(|()| self.require_committable())
            .and_then(|()| self.check_attention()).and_then(|()| {
            if self.transaction.depth() == 0 && !self.in_execute_batch && self.replay_enabled()
                && self.cold().pending_bulk.as_ref().is_some_and(|p| !p.is_temp)
            {
                self.with_replica_boundary(|s| s.apply_bulk_rows(wire_col_names, rows))
            } else {
                self.apply_bulk_rows(wire_col_names, rows)
            }
        });
        self.cancel_pending_bulk();
        let result = result.and_then(|outcome| match outcome {
            BulkOutcome::Inserted(count) => Ok(count),
            BulkOutcome::Conflict(error) => Err(error),
        });
        let skipped = {
            let mut rt = self.runtime.write();
            rt.ignore_duplicates = false;
            std::mem::take(&mut rt.duplicates_ignored)
        };
        let result = result.map(|count| count.saturating_sub(skipped));
        let result = result.or_else(|error| {
            self.observe_storage_error();
            let failure = self.statement_failure(&error, true);
            self.apply_uncaught_failure(failure)?;
            Err(failure.diagnostic(error))
        });
        match &result {
            Ok(_) => self.last_error = 0,
            Err(error) => self.record_statement_error(error),
        }
        self.finish_attention();
        result
    }

    // SQL Server invalidates trust even if the load later fails or the
    // user rolls it back. Keep the catalog write outside the row savepoint.
    fn invalidate_bulk_trust(&mut self, oid: i64, replay: bool) -> Result<(bool, bool), SqlError> {
        let (checks, keys): (bool, bool) = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.__sys_check_constraints WHERE parent_object_id=?1 AND is_disabled=0),
                    EXISTS(SELECT 1 FROM main.__sys_fks WHERE parent_object_id=?1 AND is_disabled=0)",
            [oid], |row| Ok((row.get(0)?, row.get(1)?)),
        ).map_err(|e| self.map_sqlite_err(e))?;
        if !checks && !keys {
            return Ok((false, false));
        }
        if replay {
            return Err(SqlError::internal("Unchecked bulk constraints cannot be replayed as ordinary INSERT statements."));
        }
        for (present, catalog) in [(checks, "__sys_check_constraints"), (keys, "__sys_fks")] {
            if !present { continue; }
            let found_ids: Vec<i64> = {
                let mut stmt = self.conn.prepare(&format!(
                    "UPDATE main.{catalog} SET is_not_trusted=1 WHERE parent_object_id=?1 AND is_disabled=0 RETURNING object_id"
                )).map_err(|e| self.map_sqlite_err(e))?;
                let ids = stmt.query_map([oid], |r| r.get::<_, i64>(0)).map_err(|e| self.map_sqlite_err(e))?;
                ids.collect::<Result<Vec<_>, _>>().map_err(|e| self.map_sqlite_err(e))?
            };
            for id in found_ids {
                let key = (catalog, oid, id);
                if self.transaction.depth() > 0 && !self.tx_res_mut().bulk_untrusted.contains(&key) {
                    self.tx_res_mut().bulk_untrusted.push(key);
                }
            }
        }
        Ok((checks, keys))
    }

    fn retain_bulk_trust_loss(&self) -> Result<(), SqlError> {
        let Some(r) = self.tx_res() else { return Ok(()) };
        self.retain_bulk_trust_loss_on(&self.conn, &r.bulk_untrusted)
    }

    fn retain_bulk_trust_loss_on(&self, conn: &Connection, untrusted: &[(&'static str, i64, i64)]) -> Result<(), SqlError> {
        for &(catalog, oid, id) in untrusted {
            conn.execute(&format!(
                "UPDATE main.{catalog} SET is_not_trusted=1 WHERE parent_object_id=?1 AND object_id=?2"
            ), params![oid, id]).map_err(|e| self.map_sqlite_err(e))?;
        }
        Ok(())
    }

    fn unchecked_bulk_write(
        &mut self,
        (checks, keys): (bool, bool),
        write: impl FnOnce(&mut Self) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        use rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY as FK;
        let fk = keys && self.conn.db_config(FK).map_err(|e| self.map_sqlite_err(e))?;
        let check = checks && !self.conn.pragma_query_value(None, "ignore_check_constraints", |r| r.get::<_, bool>(0))
            .map_err(|e| self.map_sqlite_err(e))?;
        if fk && self.conn.set_db_config(FK, false).map_err(|e| self.map_sqlite_err(e))? {
            return Err(SqlError::internal("Cannot suspend bulk foreign key checks."));
        }
        let result = (|| {
            if check {
                self.conn.pragma_update(None, "ignore_check_constraints", true).map_err(|e| self.map_sqlite_err(e))?;
            }
            write(self)
        })();
        let restored = check.then(|| self.conn.pragma_update(None, "ignore_check_constraints", false)).transpose();
        if fk && !self.conn.set_db_config(FK, true).map_err(|e| self.map_sqlite_err(e))? {
            return Err(SqlError::internal("Cannot restore bulk foreign key checks."));
        }
        restored.map_err(|e| self.map_sqlite_err(e))?;
        result
    }

    fn apply_bulk_rows(
        &mut self,
        wire_col_names: &[String],
        mut rows: Vec<Vec<SqlValue>>,
    ) -> Result<BulkOutcome, SqlError> {
        let pending = self.cold_mut().pending_bulk.take().ok_or_else(|| {
            SqlError::internal("Received TDS BulkLoad packet without prior INSERT BULK statement.")
        })?;
        if !self.in_execute_batch
            && !self.replication_suppressed
            && let Some(hook) = self.instance.replication_hook()
            && !hook.is_leader()
        {
            return Err(SqlError::new(
                3906,
                16,
                1,
                format!(
                    "Failed to update database \"{}\" because the database is read-only.",
                    self.current_db()
                ),
            ));
        }
        let tm = &pending.target;
        if pending.database.as_str() != &*self.current_db_cached {
            return Err(SqlError::invalid_object(&pending.table_name));
        }
        // SqlBulkCopy omits the identity from INSERT BULK unless the caller
        // requests KeepIdentity. Its explicit list is already projected.
        let explicit_columns = !pending.columns.is_empty();
        let mut target_cols: Vec<String> = if explicit_columns {
            pending.columns
        } else if !wire_col_names.is_empty() {
            wire_col_names.to_vec()
        } else {
            tm.columns.iter().map(|c| c.name.clone()).collect()
        };

        if (!wire_col_names.is_empty() && wire_col_names.len() != target_cols.len())
            || rows.iter().any(|row| row.len() != target_cols.len())
        {
            return Err(SqlError::new(213, 16, 1, "Column name or number of supplied values does not match table definition."));
        }
        let rowcount = i32::try_from(rows.len()).map_err(|_| SqlError::arithmetic_overflow("bulk row count"))?;
        let count = rows.len() as u64;
        pockettsql_binder::binder::validate_write_columns(target_cols.iter())?;
        let mut source = Vec::with_capacity(target_cols.len());
        let mut ignored_identity = None;
        for (index, name) in target_cols.iter().enumerate() {
            let column = tm.columns.iter().find(|c| c.name.same_name(name))
                .ok_or_else(|| SqlError::invalid_column(name))?;
            if column.is_identity && !pending.keep_identity && !explicit_columns {
                ignored_identity = Some(index);
            }
            let ty = pending.source_types.get(index).unwrap_or(&column.sql_type);
            source.push(ColumnMeta::new(name, ty.clone(), true, false));
        }
        if let Some(i) = ignored_identity {
            target_cols.remove(i);
            source.remove(i);
            for row in &mut rows {
                row.remove(i);
            }
        }
        let obj = ObjectName::from(if pending.is_temp {
            vec![pending.table_name]
        } else {
            vec![pending.table_schema, pending.table_name]
        });
        let need_replay_sql = !pending.is_temp
            && !self.in_execute_batch
            && ((!self.archiving_suppressed && self.instance.has_wal_archiver())
                || (!self.replication_suppressed && self.instance.replication_hook().is_some()));
        // Bulk data can arrive long after INSERT BULK. Acquire logical locks
        // before taking the SQLite writer, just as for a regular INSERT.
        let persistent = !pending.is_temp && count > 0;
        let _locks = persistent.then(|| self.lock_bulk_rows(tm.object_id)).transpose()
            .map_err(|error| self.write_lock_error(error))?.flatten();
        self.check_attention()?;
        let mut generated = None;
        let mut conflict = None;
        let mut rejected = None;
        let prev_dml_oid = if pending.fire_triggers && !pending.is_temp {
            self.cold_mut().current_dml_target_oid.replace(tm.object_id)
        } else {
            self.cold().current_dml_target_oid
        };
        let scope_result = self.with_write_scope(true, &mut Vec::new(), |session, outputs| {
            // Read the live catalog inside the statement transaction. The
            // caller may have spent minutes sending rows after INSERT BULK.
            let current = if pending.is_temp {
                session.cold().temp_tables.get(&obj.table_name().name_key()).cloned()
            } else {
                find_table(&session.conn, &tm.schema_name, &tm.table_name)?
            };
            if current.as_ref() != Some(tm) {
                return Err(SqlError::internal(format!("Bulk target '{}' changed after INSERT BULK.", obj.display())));
            }
            if !pending.is_temp && !session.is_current_principal_sysadmin() {
                crate::security::check_object_permission_with_chain(
                    &session.conn, &pending.database, session.current_user_name(), tm.object_id,
                    "INSERT", session.cold().ownership_chain_schema.as_deref(),
                )?;
            }
            if pending.fire_triggers && !pending.is_temp && !rows.is_empty()
                && let Some((_, instead_triggers)) = session.resolve_instead_of_target(&obj, TriggerEvent::Insert)?
            {
                return session.run_bulk_instead_of_insert(tm, &target_cols, &rows, instead_triggers, outputs);
            }
            let fire_after = pending.fire_triggers && !pending.is_temp && !rows.is_empty()
                && session.table_has_triggers(tm, TriggerEvent::Insert)?;
            let target = pockettsql_binder::binder::bind_bulk_rows(
                &obj, &target_cols, &source, tm, &session.conn, session, pending.keep_nulls,
            )?;
            let explicit_id = tm.custom_identity().filter(|id| {
                target_cols.iter().any(|name| name.same_name(&id.name))
            });
            let retain = persistent && target.generates_identity
                && session.order_bulk_identity(tm, &target_cols, &mut rows)?;
            let observe = !pending.is_temp && session.omitted_key_needs_observer(tm, |c| {
                !target_cols.iter().any(|n| n.same_name(&c.name))
            })?;
            let bypass = if persistent && !pending.check_constraints {
                session.invalidate_bulk_trust(tm.object_id, need_replay_sql)?
            } else {
                (false, false)
            };
            let unchecked = bypass != (false, false);
            let mut attempts = 0;
            let mut write = |s: &mut Self, out: &mut Vec<ExecOutput>| {
                let mut captured_for_triggers = None;
                let mut insert = |writer: &mut Self| {
                    if fire_after {
                        let (gen_id, inserted_rows) = writer.insert_bound_rows_capturing(
                            tm, &target, &rows, explicit_id, &mut attempts,
                        )?;
                        generated = gen_id;
                        captured_for_triggers = Some(inserted_rows);
                    } else {
                        generated = writer.insert_bound_rows(&target, &rows, explicit_id, &mut attempts)?;
                    }
                    Ok(())
                };
                if unchecked {
                    s.unchecked_bulk_write(bypass, insert)?;
                } else {
                    insert(s)?;
                }
                if let Some(inserted_rows) = captured_for_triggers {
                    s.rowcount = i32::try_from(inserted_rows.len())
                        .map_err(|_| SqlError::arithmetic_overflow("bulk row count"))?;
                    s.fire_triggers_for_event(tm, TriggerEvent::Insert, &inserted_rows, &[], out)?;
                }
                Ok(())
            };
            // A failure can still commit trust or identity effects. Never
            // rely on an optional candidate trigger to provide row atomicity.
            let execute = |s: &mut Self, out: &mut Vec<ExecOutput>| {
                if observe {
                    s.with_write_candidate(tm, None, &mut 0, out, write)
                } else {
                    write(s, out)
                }
            };
            let viewed = !pending.is_temp && session.has_unique_view_index(tm.object_id)?;
            let result = if viewed {
                session.with_statement_boundary(session.transaction.depth() == 0, |s| {
                    execute(s, outputs)?;
                    s.check_view_indexes(tm.object_id)
                })
            } else if retain || unchecked {
                session.with_write_scope(true, outputs, execute)
            } else {
                execute(session, outputs)
            };
            match result {
                Err(e) if retain && attempts > 0 && matches!(e.number, 2601 | 2627) => {
                    // The nested savepoint removed the rows. Keep the writer
                    // until the allocated prefix is durable, then report the error.
                    let last = session.retain_identity_prefix(tm, attempts)?;
                    conflict = Some((e, last));
                    Ok(())
                }
                Err(e) if unchecked && !session.transaction.doomed()
                    && matches!(e.number, 2601 | 2627 | 515 | 245 | 8115 | 2628 | 8152) => {
                    rejected = Some(e);
                    Ok(())
                }
                other => other,
            }
        });
        self.cold_mut().current_dml_target_oid = prev_dml_oid;
        scope_result?;
        if let Some(error) = rejected {
            return Ok(BulkOutcome::Conflict(error));
        }
        if let Some((error, last)) = conflict {
            if need_replay_sql {
                let sql = identity_replay(&tm.schema_name, &tm.table_name, last);
                self.journal_request(&pending.database, &sql, true)?;
            }
            return Ok(BulkOutcome::Conflict(error));
        }
        // Journal in assignment order, including across replay chunks.
        let mut replay_sql = String::new();
        if need_replay_sql && !rows.is_empty() {
            let bracket_cols: Vec<String> = target_cols
                .iter()
                .map(|c| format!("[{}]", c.replace(']', "]]")))
                .collect();
            let table = format!("[{}].[{}]",
                tm.schema_name.replace(']', "]]"), tm.table_name.replace(']', "]]"));
            let preserve = tm.columns.iter().any(|c| c.is_identity
                && target_cols.iter().any(|name| name.same_name(&c.name)));
            // One wire operation must have one STOPAT boundary, even when the
            // generated VALUES statements need to be split for the parser.
            replay_sql.push_str("BEGIN TRANSACTION;\n");
            if preserve {
                replay_sql.push_str(&format!("SET IDENTITY_INSERT {table} ON;\n"));
            }
            let header = format!("INSERT INTO {table} ({}) VALUES ", bracket_cols.join(", "));
            if target_cols.is_empty() {
                let default = format!("INSERT INTO {table} DEFAULT VALUES;\n");
                for _ in &rows {
                    replay_sql.push_str(&default);
                }
            }
            // Preserve the distinction between a bulk NULL requesting the
            // column default and an explicit SQL NULL in the replay journal.
            let substitute: Vec<_> = target_cols.iter().map(|name| {
                !pending.keep_nulls && tm.columns.iter().any(|c|
                    c.name.same_name(name) && c.default_expr.is_some())
            }).collect();
            for chunk in rows.chunks(200).filter(|_| !target_cols.is_empty()) {
                let row_tuples: Vec<String> = chunk
                    .iter()
                    .map(|row| {
                        let vals: Vec<String> = row
                            .iter()
                            .zip(&substitute)
                            .map(|(value, default)| if *default && matches!(value, SqlValue::Null) {
                                "DEFAULT".into()
                            } else {
                                render_tsql_literal(value)
                            })
                            .collect();
                        format!("({})", vals.join(", "))
                    })
                    .collect();
                replay_sql.push_str(&header);
                replay_sql.push_str(&row_tuples.join(", "));
                replay_sql.push_str(";\n");
            }
            if preserve {
                replay_sql.push_str(&format!("SET IDENTITY_INSERT {table} OFF;\n"));
            }
            replay_sql.push_str("COMMIT TRANSACTION;");
        }

        if persistent && self.transaction.depth() == 0 {
            self.instance.snapshot_manager.record_commit(
                &pending.database, &[(tm.object_id, "__table__".into())],
            );
        }
        if self.transaction.depth() == 0 && count > 0 {
            self.db_write_epoch.fetch_add(1, Ordering::Release);
        }
        if !replay_sql.is_empty() {
            let db_now = self.current_db();
            self.journal_request(&db_now, &replay_sql, true)?;
        }
        self.shared.metrics
            .bulk_rows_inserted
            .fetch_add(count, Ordering::Relaxed);
        self.rowcount = rowcount;
        if count > 0 && tm.columns.iter().any(|c| c.is_identity) {
            self.set_last_identity(generated.unwrap_or_else(|| self.conn.last_insert_rowid()));
        }
        Ok(BulkOutcome::Inserted(count))
    }

    pub fn begin_tx(&mut self) -> Result<(), SqlError> {
        self.begin_named_tx(None, None)
    }

    // EXEC reports a depth mismatch after execution. Never undo a completed
    // COMMIT or ROLLBACK in an attempt to restore the caller's depth.
    pub(super) fn check_execution_depth(&self, entry_trancount: i32) -> Result<(), SqlError> {
        // A trigger that ends the transaction gives 3609.
        let ended = self.cold().trigger_depth > 0 && self.transaction.depth() == 0;
        if !self.implicit_transactions && !ended && self.transaction.depth() != entry_trancount {
            return Err(SqlError::new(
                266,
                16,
                2,
                format!(
                    "Transaction count after EXECUTE indicates a mismatching number of BEGIN and COMMIT statements. Previous count = {entry_trancount}, current count = {}.",
                    self.transaction.depth()
                ),
            ));
        }
        Ok(())
    }

    pub fn transaction_descriptor(&self) -> [u8; 8] {
        if self.transaction.depth() == 0 {
            return [0; 8];
        }
        self.runtime.read().current_tx_id.to_le_bytes()
    }

    pub fn begin_named_tx(&mut self, name: Option<&str>, isolation: Option<IsolationLevel>) -> Result<(), SqlError> {
        self.transaction.require_usable()?;
        self.require_committable()?;
        let previous = self.isolation_level;
        if let Some(level) = isolation {
            self.isolation_level = level;
            self.sync_runtime_set_options();
        }
        let result = self.begin_tx_inner(name);
        if result.is_err() && isolation.is_some() {
            self.isolation_level = previous;
            self.sync_runtime_set_options();
        }
        result
    }

    fn begin_tx_inner(&mut self, name: Option<&str>) -> Result<(), SqlError> {
        if self.transaction.depth() == 0 {
            // Detach any stale cross-DB attachments from prior autocommit queries so
            // SQLite's `BEGIN IMMEDIATE` on `main` does not acquire write locks on
            // unrelated databases that may be enlisted as participants in this transaction.
            self.detach_databases()?;
            let db_now = self.current_db();
            let (allow_snapshot, rcsi) = self.instance.snapshot_manager.db_flags(&db_now);
            if self.isolation_level == IsolationLevel::Snapshot && !allow_snapshot {
                return Err(SqlError::new(
                    3952, 16, 1,
                    format!("Snapshot isolation transaction failed accessing database '{db_now}' because snapshot isolation is not allowed in this database. Use ALTER DATABASE to allow snapshot isolation."),
                ));
            }
            // Keep ownership local until BEGIN succeeds. An error must not
            // pin version history for the lifetime of a pooled connection.
            let snapshot = (self.isolation_level == IsolationLevel::Snapshot
                || (self.isolation_level == IsolationLevel::ReadCommitted && rcsi))
                .then(|| self.instance.snapshot_manager.begin_snapshot(&db_now));
            if let Some(r) = self.tx_resources.as_deref_mut() {
                r.touched_rows.clear();
                r.staged_ops.clear();
                r.bulk_untrusted.clear();
            }
            // Other levels lock the rows that they read.
            if self.isolation_level == IsolationLevel::Snapshot {
                self.begin_storage(false, false)
                    .map_err(|e| self.map_sqlite_err(e))?;
                self.transaction.storage_started();
            } else {
                self.transaction.storage_ended();
            }
            let id = self.instance.allocate_tx_id();
            let mut runtime = self.runtime.write();
            runtime.current_tx_id = id;
            runtime.clock.begin_transaction();
            drop(runtime);
            if snapshot.is_some() || self.tx_resources.is_some() {
                let r = self.tx_res_mut();
                r.snapshot_ver = snapshot;
                r.queued_as_writer = false;
            }
            self.record_transaction(transaction_events::Change::Begin);
        }
        // Nested BEGIN changes depth only. Synthetic SQLite savepoints
        // collide with user names and RELEASE destroys later SAVE TRAN marks.
        self.transaction.begin(name)?;
        self.journal_begin(name)
    }

    pub(super) fn require_committable(&self) -> Result<(), SqlError> {
        self.transaction.require_committable()
    }

    pub(super) fn restore_transaction_depth(&mut self, descriptor: [u8; 8], depth: i32) {
        if self.transaction_descriptor() == descriptor {
            self.transaction.restore_batch_depth(depth);
        }
    }

    pub(super) fn disconnect_transaction(&mut self) {
        if self.transaction.depth() > 0 {
            let _ = self.rollback_tx(None);
        }
        if let Some(r) = self.tx_resources.as_deref_mut() {
            for mut enlisted in std::mem::take(&mut r.enlisted_dbs).into_values() {
                if enlisted.storage_active && !enlisted.conn.is_autocommit() {
                    let _ = enlisted.conn.execute_batch("ROLLBACK");
                }
                enlisted.storage_active = false;
            }
        }
        if self.transaction.storage_active() || !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
            self.transaction.finish();
        }
    }

    pub(super) fn journal_failed(&mut self) {
        self.transaction.doom();
    }

    pub(super) fn has_staged_ops(&self) -> bool {
        self.tx_res().is_some_and(|r| !r.staged_ops.is_empty())
    }

    pub(super) fn stage_write(&mut self, write: StagedWrite) {
        self.tx_res_mut().staged_ops.push(StagedTxOp::Write(write));
        self.transaction.mark_write();
    }

    pub(super) fn can_retry_as_writer(&self) -> bool {
        self.transaction.can_restart_storage()
            // The statement still needs its savepoint.
            && self.cold().open_boundaries == 0
            && !self.has_staged_ops()
            && self.tx_res().is_none_or(|r| r.enlisted_dbs.is_empty())
            && self.isolation_level == IsolationLevel::ReadCommitted
    }

    // Losing a read snapshot must never discard staged writes or user marks.
    pub(super) fn retry_as_writer(&mut self) -> Result<(), SqlError> {
        if !self.can_retry_as_writer() {
            return Err(SqlError::internal("Cannot restart a non-restartable transaction."));
        }
        self.take_writer()?;
        self.conn.execute_batch("ROLLBACK").map_err(|e| self.map_sqlite_err(e))?;
        self.transaction.storage_ended();
        self.begin_storage(true, false).map_err(|e| self.map_sqlite_err(e))?;
        self.transaction.storage_started();
        Ok(())
    }

    // SQL Server aborts the shared transaction on a conflicting
    // physical commit, SAVE or rollback to a named savepoint.
    fn require_exclusive_transaction(&mut self, state: u8) -> Result<(), SqlError> {
        if let Some(id) = self.cold().pending_mars_transaction
            && self.transaction_descriptor() == id
        {
            self.rollback_tx(None)?;
            return Err(SqlError::new(3981, 16, state,
                "The transaction operation cannot be performed because there are pending requests working on this transaction."));
        }
        Ok(())
    }

    pub fn commit_tx(&mut self) -> Result<(), SqlError> {
        self.transaction.require_commit_scope()?;
        if self.transaction.depth() == 1 {
            self.require_exclusive_transaction(1)?;
        }
        self.require_committable()?;
        if self.transaction.depth() == 1 {
            if !self.transaction.storage_active() && self.has_staged_ops() {
                self.materialize_tx_to_sqlite()?;
            }
            if let Some(checkpoint) = self.cold_mut().checkpoint_at_commit.take() {
                self.materialize_tx_to_sqlite()?;
                self.record_checkpoint(checkpoint)?;
            }
            if let Err(err) = self.vote_explicit_commit() {
                self.transaction.doom();
                self.finish_replica_vote(false)?;
                return Err(err);
            }
            if self.tx_res().is_some_and(|r| {
                !r.enlisted_dbs.is_empty()
                    && r.enlisted_dbs
                        .values()
                        .any(|e| e.storage_active && e.conn.is_autocommit())
            }) {
                self.transaction.doom();
                return Err(SqlError::internal("An enlisted database transaction rolled back unexpectedly."));
            }
            if self.transaction.storage_active() {
                let publishing = self.tx_res().is_some_and(|r| r.archive.is_some()) || self.cold().replica_vote.is_some();
                if let Err(err) = self.commit_storage(publication::Boundary::Explicit) {
                    if publishing {
                        self.transaction.doom();
                        self.finish_replica_vote(false)?;
                    }
                    if self.conn.is_autocommit() {
                        self.transaction.storage_ended();
                        self.transaction.doom();
                    }
                    return Err(err);
                }
                self.transaction.storage_ended();
                let _ = self.conn.execute_batch("PRAGMA foreign_keys = ON;");
            }
            let mut enlisted_err: Option<SqlError> = None;
            if let Some(enlisted) = self
                .tx_resources
                .as_deref_mut()
                .filter(|r| !r.enlisted_dbs.is_empty())
                .map(|r| std::mem::take(&mut r.enlisted_dbs))
            {
                for mut db in enlisted.into_values() {
                    if db.storage_active {
                        let commit_res = retry_busy_cancellable(&self.cancel_flag, || db.conn.execute_batch("COMMIT"))
                            .map_err(|e| self.map_sqlite_err(e));
                        if let Err(err) = commit_res {
                            if !db.conn.is_autocommit() {
                                let _ = db.conn.execute_batch("ROLLBACK");
                            }
                            if enlisted_err.is_none() {
                                enlisted_err = Some(err);
                            }
                            continue;
                        }
                        let _ = db.conn.execute_batch("PRAGMA foreign_keys = ON;");
                        db.storage_active = false;
                    }
                    if db.has_writes || !db.touched_rows.is_empty() {
                        self.instance.snapshot_manager.record_commit(&db.canonical_db, &db.touched_rows);
                        self.instance.db_write_epoch_handle(&db.canonical_db).fetch_add(1, Ordering::Release);
                    }
                    if db.has_ddl {
                        self.instance.bump_db_schema_version(&db.canonical_db);
                    }
                }
            }
            if let Some(r) = self.tx_resources.as_deref_mut() {
                r.altered_sequences.clear();
            }
            self.record_transaction(transaction_events::Change::Commit);
            let completed = self.transaction.finish();
            if completed.writes || self.tx_res().is_some_and(|r| !r.touched_rows.is_empty()) {
                let db_now = self.current_db();
                let touched = self
                    .tx_res()
                    .map(|r| r.touched_rows.as_slice())
                    .unwrap_or(&[]);
                self.instance.snapshot_manager.record_commit(&db_now, touched);
            }
            if let Some(r) = self.tx_resources.as_deref_mut() {
                r.touched_rows.clear();
                r.staged_ops.clear();
                r.bulk_untrusted.clear();
                r.snapshot_ver = None;
                r.committed_reader = None;
            }
            if let Some(c) = self.cold.as_deref_mut() {
                c.dropped_temps.clear();
                c.retired_temp_storage.clear();
            }
            self.publish_globals()?;
            self.instance
                .app_locks
                .release_all_for_owner(LockOwner::Transaction(self.session_id));
            if self.cursor_close_on_commit
                && let Some(c) = self.cold.as_deref_mut()
            {
                for cs in c.cursors.values_mut() {
                    cs.is_open = false;
                }
                for cs in c.global_cursors.values_mut() {
                    cs.is_open = false;
                }
                self.sync_cursor_status();
            }
            if completed.ddl {
                let db_now = self.current_db();
                self.instance.bump_db_schema_version(&db_now);
                self.conn.clear_fast_stmts();
                self.conn.flush_prepared_statement_cache();
                let ver = self.db_schema_ver.load(Ordering::Acquire);
                self.catalog_cache.clear(ver);
                clear_thread_plan_l1_caches();
            }
            // Wake schema waiters only after publishing the committed catalog version.
            self.instance.lock_manager.release_all(self.session_id);
            if self.conn.is_autocommit() && self.has_attached_dbs() {
                let _ = self.detach_databases();
            }
            if let Some(err) = enlisted_err {
                return Err(err);
            }
        } else {
            self.transaction.commit_nested()?;
        }
        self.finish_replica_vote(true)?;
        self.journal_control("COMMIT TRANSACTION", None)
    }

    pub fn save_tx(&mut self, name: &str) -> Result<(), SqlError> {
        self.transaction.require_save_scope()?;
        self.require_exclusive_transaction(2)?;
        self.require_committable()?;
        let slot = self.transaction.mark_count();
        if self.transaction.storage_active() {
            self.create_storage_mark(slot)?;
        } else if self.tx_res().is_none_or(|r| r.enlisted_dbs.is_empty()) {
            self.tx_res_mut().staged_ops.push(StagedTxOp::Savepoint(slot));
        }
        if let Some(r) = self.tx_res() {
            for enlisted in r.enlisted_dbs.values() {
                if enlisted.storage_active {
                    enlisted.conn.execute_batch(&format!("SAVEPOINT __pql_user_{slot}"))
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
            }
        }
        self.instance.app_locks.mark_savepoint(self.session_id, slot as u64);
        self.transaction.save(name);
        self.journal_control("SAVE TRANSACTION", Some(name))
    }

    pub(crate) fn sync_runtime_user(&mut self) {
        let cur = self.current_user_name().to_string();
        let imp = !self.cold().user_stack.is_empty() || self.cold().app_role_cookie.is_some();
        {
            let mut rt = self.runtime.write();
            rt.current_user_name = cur;
            rt.impersonating_db_user = imp;
        }
        self.cold_mut().user_schema = self.default_schema_of_user().ok().flatten();
    }

    fn persistent_allocation_counters(
        conn: &Connection,
        attached: &HashMap<String, (String, Arc<()>)>,
    ) -> rusqlite::Result<Vec<CatalogSnapshot>> {
        let mut snapshots = Vec::new();
        for alias in std::iter::once("main").chain(attached.values().map(|(alias, _)| alias.as_str())) {
            if conn.transaction_state(Some(alias))? != rusqlite::TransactionState::Write {
                continue;
            }
            let schema = sqlite_ident(alias);
            let mut stmt = conn.prepare_cached(&format!(
                "SELECT t.object_id, t.physical_name, sq.seq, 0
                 FROM {schema}.sqlite_sequence sq
                 JOIN {schema}.__sys_tables t ON t.physical_name = sq.name
                 JOIN {schema}.__sys_columns c ON c.object_id = t.object_id
                 WHERE t.is_user_table = 1 AND c.is_identity = 1
                   AND c.identity_increment > 0 AND sq.seq IS NOT NULL
                   AND NOT EXISTS(SELECT 1 FROM {schema}.__sys_identity_state i WHERE i.object_id=t.object_id)
                 UNION ALL
                 SELECT t.object_id,t.physical_name,i.last_value,c.identity_increment
                 FROM {schema}.__sys_identity_state i JOIN {schema}.__sys_tables t ON t.object_id=i.object_id
                 JOIN {schema}.__sys_columns c ON c.object_id=t.object_id AND c.is_identity=1
                 WHERE i.last_value IS NOT NULL"
            ))?;
            let identities = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let rowversion = conn.query_row(
                &format!("SELECT val FROM {schema}.__sys_rowversion_seq WHERE id=1"), [], |r| r.get(0))?;
            snapshots.push(CatalogSnapshot { schema, rowversion, identities });
        }
        Ok(snapshots)
    }

    // AUTOINCREMENT is transactional in SQLite. SQL Server keeps allocated
    // identity numbers even when the corresponding rows are rolled back.
    fn allocation_counters(&mut self) -> rusqlite::Result<Vec<AllocationSnapshot>> {
        static EMPTY_ATTACHED: std::sync::LazyLock<HashMap<String, (String, Arc<()>)>> =
            std::sync::LazyLock::new(HashMap::new);
        let mut snapshots: Vec<AllocationSnapshot> = {
            let attached_guard = self.attached_dbs.borrow();
            let attached = attached_guard.as_deref().unwrap_or(&EMPTY_ATTACHED);
            Self::persistent_allocation_counters(&self.conn, attached)?
                .into_iter()
                .map(AllocationSnapshot::Persistent)
                .collect()
        };
        if !self.cold().temp_tables.is_empty() || !self.cold().dropped_temps.is_empty() {
            let (conn, cleanup) = self.prepare_cleanup()?;
            let snapshot = cleanup.snapshot(conn)?;
            if !snapshot.is_empty() {
                snapshots.push(AllocationSnapshot::Temp(snapshot));
            }
        }
        Ok(snapshots)
    }

    pub(super) fn temp_storage_names(&self) -> rusqlite::Result<std::collections::HashSet<String>> {
        if let Some(cleanup) = self.conn.cleanup() {
            return cleanup.tables(&self.conn);
        }
        let mut stmt = self.conn.prepare("SELECT name FROM sqlite_temp_master WHERE type='table'")?;
        stmt.query_map([], |row| row.get(0))?.collect()
    }

    fn prepare_cleanup(&mut self) -> rusqlite::Result<(&rusqlite::Connection, &cleanup::Cleanup)> {
        self.conn.prepare_cleanup()
    }

    fn rollback_root(&self) -> rusqlite::Result<()> {
        match self.conn.cleanup() {
            Some(cleanup) => cleanup.rollback(&self.conn),
            None => self.conn.execute_batch("ROLLBACK"),
        }
    }

    fn retain_allocation_counters(&mut self, counters: Vec<AllocationSnapshot>, mut replay: Option<&mut String>) -> Result<(), SqlError> {
        for snapshot in counters {
            match snapshot {
                AllocationSnapshot::Persistent(catalog) => self.retain_catalog_counters(catalog, replay.as_deref_mut())?,
                AllocationSnapshot::Temp(temp) => {
                    self.prepare_cleanup().and_then(|(conn, programs)| programs.retain(conn, temp))
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
            }
        }
        Ok(())
    }

    fn retain_catalog_counters(&self, snapshot: CatalogSnapshot, replay: Option<&mut String>) -> Result<(), SqlError> {
        self.retain_catalog_counters_on(&self.conn, snapshot, replay)
    }

    fn retain_catalog_counters_on(
        &self,
        conn: &Connection,
        snapshot: CatalogSnapshot,
        mut replay: Option<&mut String>,
    ) -> Result<(), SqlError> {
        let schema = snapshot.schema;
        // OUTPUT may already have exposed an aborted token. Never lower a newer watermark.
        if snapshot.rowversion > 0 {
            let table = format!("{schema}.__sys_rowversion_seq");
            retry_busy(|| conn.execute(
                &format!("UPDATE {table} SET val=?1 WHERE id=1 AND val<?1"),
                [snapshot.rowversion],
            )).map_err(|e| self.map_sqlite_err(e))?;
        }
        for (oid, name, seq, increment) in snapshot.identities {
            let changed = if increment != 0 {
                retry_busy(|| conn.execute(
                    &format!("UPDATE {schema}.__sys_identity_state SET last_value=?3
                     WHERE object_id=?1 AND EXISTS(SELECT 1 FROM {schema}.__sys_tables
                       WHERE object_id=?1 AND physical_name=?2)
                     AND (last_value IS NULL OR (?4>0 AND last_value<?3) OR (?4<0 AND last_value>?3))"),
                    params![oid, name, seq, increment],
                )).map_err(|e| self.map_sqlite_err(e))?
            } else {
                // Do not resurrect rolled-back tables or lower a newer counter.
                // sqlite_sequence.name is not UNIQUE, so reuse the rowid if present.
                retry_busy(|| conn.execute(
                    &format!("INSERT OR REPLACE INTO {schema}.sqlite_sequence(rowid, name, seq)
                     SELECT sq.rowid, t.physical_name, ?3 FROM {schema}.__sys_tables t
                     LEFT JOIN {schema}.sqlite_sequence sq ON sq.name = t.physical_name
                     WHERE t.object_id = ?1 AND t.physical_name = ?2
                       AND (sq.seq IS NULL OR sq.seq < ?3)"),
                    params![oid, name, seq],
                )).map_err(|e| self.map_sqlite_err(e))?
            };
            if changed != 0 && schema == sqlite_ident("main")
                && let Some(sql) = replay.as_deref_mut()
            {
                let (owner, table): (String, String) = conn.query_row(
                    "SELECT s.name,t.name FROM main.__sys_tables t JOIN main.__sys_schemas s
                     ON t.schema_id=s.schema_id WHERE t.object_id=?1 AND t.physical_name=?2",
                    params![oid, name], |r| Ok((r.get(0)?,r.get(1)?)),
                ).map_err(|e| self.map_sqlite_err(e))?;
                sql.push_str(&identity_replay(&owner, &table, seq));
            }
        }
        Ok(())
    }

    fn rollback_enlisted_savepoint(&self, enlisted: &mut EnlistedDb, slot: usize) -> Result<(), SqlError> {
        if !enlisted.storage_active {
            return Ok(());
        }
        let counters = Self::persistent_allocation_counters(&enlisted.conn, &enlisted.attached_dbs)
            .map_err(|e| self.map_sqlite_err(e))?;
        enlisted.conn.execute_batch(&format!("ROLLBACK TO SAVEPOINT __pql_user_{slot}; RELEASE SAVEPOINT __pql_user_{slot};"))
            .map_err(|e| self.map_sqlite_err(e))?;
        for catalog in counters {
            self.retain_catalog_counters_on(&enlisted.conn, catalog, None)?;
        }
        self.retain_bulk_trust_loss_on(&enlisted.conn, &enlisted.bulk_untrusted)
    }

    fn rollback_enlisted_db(&self, enlisted: &mut EnlistedDb, keep_allocations: bool) -> Result<(), SqlError> {
        if !enlisted.storage_active {
            return Ok(());
        }
        let res = if enlisted.conn.is_autocommit() {
            Ok(())
        } else if !keep_allocations {
            enlisted.conn.execute_batch("ROLLBACK").map_err(|e| self.map_sqlite_err(e))
        } else {
            let outcome = (|| {
                let counters = Self::persistent_allocation_counters(&enlisted.conn, &enlisted.attached_dbs)
                    .map_err(|e| self.map_sqlite_err(e))?;
                if counters.is_empty() && enlisted.bulk_untrusted.is_empty() {
                    return enlisted.conn.execute_batch("ROLLBACK").map_err(|e| self.map_sqlite_err(e));
                }
                enlisted.conn.execute_batch("ROLLBACK TO __pql_tx_root").map_err(|e| self.map_sqlite_err(e))?;
                for catalog in counters {
                    self.retain_catalog_counters_on(&enlisted.conn, catalog, None)?;
                }
                self.retain_bulk_trust_loss_on(&enlisted.conn, &enlisted.bulk_untrusted)?;
                retry_busy(|| enlisted.conn.execute_batch("COMMIT")).map_err(|e| self.map_sqlite_err(e))
            })();
            if outcome.is_err() && !enlisted.conn.is_autocommit() {
                let _ = enlisted.conn.execute_batch("ROLLBACK");
            }
            outcome
        };
        enlisted.storage_active = false;
        let _ = enlisted.conn.execute_batch("PRAGMA foreign_keys = ON;");
        res
    }

    // Keep SQLite's write lock until rollback and allocation retention are
    // both durable. Only retained counters and trust loss may commit.
    fn rollback_storage(&mut self, publish: bool) -> Result<(), SqlError> {
        let result = (|| {
            let snapshot = self.allocation_counters().map_err(|e| self.map_sqlite_err(e))?;
            if snapshot.is_empty() && self.tx_res().is_none_or(|r| r.bulk_untrusted.is_empty()) {
                return self.rollback_root().map_err(|e| self.map_sqlite_err(e));
            };
            match self.conn.cleanup() {
                Some(cleanup) => cleanup.rewind(&self.conn),
                None => self.conn.execute_batch("ROLLBACK TO __pql_tx_root"),
            }.map_err(|e| self.map_sqlite_err(e))?;
            // A transaction rollback discards the ordinary journal. Only
            // counters actually advanced on surviving objects can be replayed.
            let mut replay = String::new();
            let record = publish && self.replay_enabled() && !self.cold().replica_boundary;
            self.retain_allocation_counters(snapshot, record.then_some(&mut replay))?;
            self.retain_bulk_trust_loss()?;
            if !replay.is_empty() {
                self.cold_mut().replica_boundary = true;
                let result = self.publish_write(&self.current_db(), &replay);
                self.cold_mut().replica_boundary = false;
                result?;
            }
            self.commit_storage(publication::Boundary::Retention)
        })();
        let completion = if publish && !self.cold().replica_boundary {
            self.finish_replica_vote(result.is_ok())
        } else { Ok(()) };
        if result.is_err() && !self.conn.is_autocommit() {
            self.rollback_root().map_err(|e| self.map_sqlite_err(e))?;
        }
        completion?;
        result
    }

    // Retry only acquisition. Once BEGIN succeeds, a failure to establish
    // the root mark must be unwound before another BEGIN can be attempted.
    fn begin_storage(&mut self, immediate: bool, cancellable: bool) -> rusqlite::Result<()> {
        if self.tx_res().is_some_and(|r| !r.enlisted_dbs.is_empty()) && self.has_attached_dbs() {
            self.conn.clear_fast_stmts();
            self.conn.flush_prepared_statement_cache();
            let mut attached_opt = self.attached_dbs.borrow_mut();
            if let Some(attached) = attached_opt.as_deref_mut() {
                let to_detach: Vec<(String, String)> = attached
                    .iter()
                    .filter(|(k, _)| self.tx_res().is_some_and(|r| r.enlisted_dbs.contains_key(*k)))
                    .map(|(k, (alias, _))| (k.clone(), alias.clone()))
                    .collect();
                for (k, alias) in to_detach {
                    self.conn.execute(&format!("DETACH DATABASE {}", sqlite_ident(&alias)), [])?;
                    attached.remove(&k);
                }
            }
        }
        let acquire = || self.conn.execute_batch(if immediate { "BEGIN IMMEDIATE" } else { "BEGIN DEFERRED" });
        if cancellable {
            retry_busy_cancellable(&self.cancel_flag, acquire)?;
        } else {
            retry_busy(acquire)?;
        }
        if let Err(error) = self.conn.execute_batch("SAVEPOINT __pql_tx_root") {
            if !self.conn.is_autocommit() && let Err(cleanup) = self.conn.execute_batch("ROLLBACK") {
                self.note_failed_cleanup();
                return Err(cleanup);
            }
            return Err(error);
        }
        Ok(())
    }

    // SQLite can unwind the entire transaction on a statement failure.
    // Keep the logical owner and its locks until full rollback, but forbid
    // subsequent writes which would otherwise execute in autocommit mode.
    pub(super) fn observe_storage_error(&mut self) {
        if self.transaction.storage_active() && self.conn.is_autocommit() {
            self.transaction.doom();
        }
    }

    fn note_failed_cleanup(&mut self) {
        if !self.conn.is_autocommit() {
            self.transaction.cleanup_failed();
        }
    }

    pub fn rollback_tx(&mut self, savepoint: Option<&str>) -> Result<(), SqlError> {
        self.rollback_transaction(savepoint, true)
    }

    /// A rollback restores the definition of a sequence, but not its values.
    pub(super) fn remember_sequence(&mut self, schema: &str, name: &str, restarted: bool) {
        if self.transaction.depth() > 0 {
            let db = self.current_db();
            let state = self.instance.sequence(&db, schema, name);
            let mark = self.transaction.mark_count();
            self.tx_res_mut().altered_sequences.push((mark, db, schema.to_owned(), name.to_owned(), state, restarted));
        }
    }

    pub(super) fn rollback_after_error(&mut self) -> Result<(), SqlError> {
        // A failed replay attempt is not a SQL ROLLBACK in the source log.
        // Its counters must revert too so retries start at the same position.
        self.rollback_transaction(None, !(self.archiving_suppressed && self.replication_suppressed))
    }

    fn rollback_transaction(&mut self, savepoint: Option<&str>, keep_allocations: bool) -> Result<(), SqlError> {
        self.transaction.require_rollback_scope()?;
        if let Some(sp) = savepoint {
            let RollbackTarget::Mark(slot) = self.transaction.resolve(sp)? else {
                return self.rollback_tx(None);
            };
            self.require_exclusive_transaction(3)?;
            if self.transaction.doomed() {
                return Err(SqlError::new(3931, 16, 1,
                    "The current transaction cannot be committed and cannot be rolled back to a savepoint. Roll back the entire transaction."));
            }
            if !self.transaction.storage_active() && self.tx_res().is_none_or(|r| r.enlisted_dbs.is_empty()) {
                let staged = &mut self.tx_res_mut().staged_ops;
                let index = staged.iter()
                    .rposition(|op| matches!(op, StagedTxOp::Savepoint(id) if *id == slot))
                    .ok_or_else(|| SqlError::internal("Missing deferred savepoint."))?;
                staged.truncate(index);
                self.transaction.rolled_back_to(slot);
            } else {
                if self.transaction.storage_active() {
                    let tv_snap = self.snapshot_table_vars()?;
                    let counters = self.allocation_counters().map_err(|e| self.map_sqlite_err(e))?;
                    self.conn.execute_batch(&format!("ROLLBACK TO SAVEPOINT __pql_user_{slot}"))
                        .map_err(|e| self.map_sqlite_err(e))?;
                    self.conn.execute_batch(&format!("RELEASE SAVEPOINT __pql_user_{slot}")).map_err(|e| self.map_sqlite_err(e))?;
                    // The savepoints of the statements that began after the mark
                    // are gone, but a trigger can roll back while they still run.
                    let kept = self
                        .tx_res()
                        .and_then(|r| r.mark_boundaries.borrow().get(&slot).copied())
                        .unwrap_or(self.cold().open_boundaries);
                    for _ in kept..self.cold().open_boundaries {
                        self.conn.execute_batch("SAVEPOINT __pql_statement").map_err(|e| self.map_sqlite_err(e))?;
                    }
                    let restored = self.restore_table_vars(tv_snap)
                        .and_then(|()| self.purge_retired_temp_storage())
                        .and_then(|()| self.reconcile_temp_tables())
                        .and_then(|()| self.retain_allocation_counters(counters, None))
                        .and_then(|()| self.retain_bulk_trust_loss());
                    if let Err(err) = restored {
                        self.transaction.rolled_back_to(slot);
                        self.transaction.doom();
                        return Err(err);
                    }
                }
                if let Some(mut enlisted) = self
                    .tx_resources
                    .as_deref_mut()
                    .filter(|r| !r.enlisted_dbs.is_empty())
                    .map(|r| std::mem::take(&mut r.enlisted_dbs))
                {
                    let mut err = None;
                    for db in enlisted.values_mut() {
                        if let Err(e) = self.rollback_enlisted_savepoint(db, slot) && err.is_none() {
                            err = Some(e);
                        }
                    }
                    self.tx_res_mut().enlisted_dbs = enlisted;
                    if let Some(e) = err {
                        self.transaction.rolled_back_to(slot);
                        self.transaction.doom();
                        return Err(e);
                    }
                }
                self.transaction.rolled_back_to(slot);
            }
            while self
                .tx_res()
                .and_then(|r| r.altered_sequences.last())
                .is_some_and(|e| e.0 > slot)
            {
                let (_, db, schema, name, prev, restarted) = self.tx_res_mut().altered_sequences.pop().unwrap();
                let restored = prev.map(|mut old| {
                    if !restarted
                        && let Some(cur) = self.instance.sequence(&db, &schema, &name)
                        && cur.started
                    {
                        old.current = cur.current;
                        old.started = true;
                    }
                    old
                });
                self.instance.update_sequence_cache(&db, &schema, &name, restored);
            }
            self.instance.lock_manager.rollback_schema_locks(self.session_id, slot);
            self.instance.app_locks.rollback_savepoint(self.session_id, slot as u64);
            return self.journal_control("ROLLBACK TRANSACTION", Some(sp));
        }
        let mut retained = Ok(());
        if self.transaction.storage_active() {
            // Nothing may keep the transaction from rolling back.
            let tv_snap = self.snapshot_table_vars();
            retained = if self.conn.is_autocommit() {
                // The pager already rolled back. Do not replay counters from
                // outside the original transaction or issue another rollback.
                Ok(())
            } else if keep_allocations {
                self.rollback_storage(true)
            } else {
                self.conn.execute_batch("ROLLBACK").map_err(|e| self.map_sqlite_err(e))
            };
            if !self.conn.is_autocommit() {
                self.transaction.doom();
                return retained.and(Err(SqlError::internal("Storage rollback still active.")));
            }
            self.transaction.storage_ended();
            let _ = self.conn.execute_batch("PRAGMA foreign_keys = ON;");
            let kept = tv_snap.and_then(|copy| self.restore_table_vars(copy)).or_else(|e| if e.is_attention() { Ok(()) } else { Err(e) });
            retained = retained.and(kept);
            let reconciled = self.purge_retired_temp_storage().and_then(|()| self.reconcile_temp_tables());
            retained = retained.and(reconciled);
        }
        if let Some(enlisted) = self
            .tx_resources
            .as_deref_mut()
            .filter(|r| !r.enlisted_dbs.is_empty())
            .map(|r| std::mem::take(&mut r.enlisted_dbs))
        {
            for mut db in enlisted.into_values() {
                let res = self.rollback_enlisted_db(&mut db, keep_allocations);
                retained = retained.and(res);
                if db.has_ddl {
                    self.instance.bump_db_schema_version(&db.canonical_db);
                }
            }
        }
        if let Some(seqs) = self
            .tx_resources
            .as_deref_mut()
            .filter(|r| !r.altered_sequences.is_empty())
            .map(|r| std::mem::take(&mut r.altered_sequences))
        {
            for (_, db, schema, name, prev, restarted) in seqs.into_iter().rev() {
                let restored = prev.map(|mut old| {
                    if keep_allocations
                        && !restarted
                        && let Some(cur) = self.instance.sequence(&db, &schema, &name)
                        && cur.started
                    {
                        old.current = cur.current;
                        old.started = true;
                    }
                    old
                });
                self.instance.update_sequence_cache(&db, &schema, &name, restored);
            }
        }
        self.record_transaction(transaction_events::Change::Rollback);
        let completed = self.transaction.finish();
        if let Some(r) = self.tx_resources.as_deref_mut() {
            r.touched_rows.clear();
            r.staged_ops.clear();
            r.bulk_untrusted.clear();
            r.snapshot_ver = None;
            r.committed_reader = None;
        }
        if let Some(c) = self.cold.as_deref_mut() {
            c.dropped_temps.clear();
            c.journal = replay::Journal::default();
        }
        if completed.ddl {
            let db_now = self.current_db();
            self.instance.bump_db_schema_version(&db_now);
            self.conn.clear_fast_stmts();
            self.conn.flush_prepared_statement_cache();
            let ver = self.db_schema_ver.load(Ordering::Acquire);
            self.catalog_cache.clear(ver);
            clear_thread_plan_l1_caches();
        }
        self.instance
            .app_locks
            .release_all_for_owner(LockOwner::Transaction(self.session_id));
        self.instance.lock_manager.release_all(self.session_id);
        if self.conn.is_autocommit() && self.has_attached_dbs() {
            let _ = self.detach_databases();
        }
        retained
    }

    pub(super) fn publish_write(&mut self, db: &str, sql: &str) -> Result<(), SqlError> {
        if !self.replication_suppressed
            && let Some(hook) = self.instance.replication_hook()
        {
            if self.cold().replica_boundary {
                if self.cold().replica_vote.is_some() {
                    return Err(SqlError::internal("Multiple replication votes for one local commit"));
                }
                if let Some(index) = hook.replicate_pending(db, sql)? {
                    self.cold_mut().replica_vote = Some((hook, index));
                }
            } else {
                hook.replicate_write(db, sql)?;
            }
        }
        if !self.archiving_suppressed && self.instance.has_wal_archiver() {
            self.publish_archive(db, sql)?;
        }
        Ok(())
    }

    pub fn execute_batch(&mut self, sql: &str) -> Result<Vec<ExecOutput>, SqlError> {
        // An application that embeds the engine can call from a small stack,
        // and procedures nest.
        let is_deep = sql.len() > 4096 || ["exec", "sp_"].iter().any(|word| contains_ascii_ignore_case(sql, word));
        if is_deep && !pockettsql_types::stack::is_checked() {
            return pockettsql_types::stack::with_room(|| self.execute_batch(sql));
        }
        let _collation = self.enter_database_collation();
        self.reset_clean = false;
        self.release_read_snapshot();
        let (outputs, fatal_err) = self.execute_batch_core(sql);
        if self.transaction.depth() == 0 && !self.transaction.storage_active() {
            self.db_write_epoch.fetch_add(1, Ordering::Release);
        }
        if let Some(err) = fatal_err {
            return Err(err);
        }
        finalize_outputs_or_error(outputs)
    }

    pub fn execute_batch_stream(&mut self, sql: &str) -> Vec<ExecOutput> {
        let _collation = self.enter_database_collation();
        self.reset_clean = false;
        self.release_read_snapshot();
        let out = self.execute_batch_core(sql).0;
        if self.transaction.depth() == 0 && !self.transaction.storage_active() {
            self.db_write_epoch.fetch_add(1, Ordering::Release);
        }
        out
    }

    pub(super) fn finish_transaction_request(&mut self, outputs: &[ExecOutput]) -> Result<(), SqlError> {
        if self.transaction.depth() == 0 || !self.transaction.doomed() || self.cold().try_depth > 0 || self.in_execute_batch {
            return Ok(());
        }
        if let Some(trace) = &mut self.cold_mut().transaction_trace {
            trace.position = outputs.len();
        }
        self.rollback_tx(None)?;
        Err(SqlError::new(3998, 16, 1,
            "Uncommittable transaction is detected at the end of the batch. The transaction is rolled back."))
    }

    pub(super) fn execute_batch_core(&mut self, sql: &str) -> (Vec<ExecOutput>, Option<SqlError>) {
        if let Err(error) = self.handle_db_eviction() {
            return (vec![ExecOutput::Error(error.clone())], Some(error));
        }
        if let Err(error) = self.transaction.require_usable() {
            return (vec![ExecOutput::Error(error.clone())], Some(error));
        }
        let (mut outputs, mut fatal) = self.execute_batch_request(sql);
        if let Err(err) = self.finish_transaction_request(&outputs) {
            outputs.push(ExecOutput::Error(err.clone()));
            fatal.get_or_insert(err);
        }
        self.finish_attention();
        (outputs, fatal)
    }

    pub(super) fn record_input(&self, text: &str) {
        self.activity.begin();
        let mut runtime = self.runtime.write();
        runtime.input.clear();
        runtime.input.push_str(text);
    }

    fn execute_batch_request(&mut self, sql: &str) -> (Vec<ExecOutput>, Option<SqlError>) {
        self.cancel_pending_bulk();
        self.cold_mut().batch_temp_mark = self.cold().temp_counter;
        let started = std::time::Instant::now();
        self.shared.metrics.inc_queries_for_session(self.session_id);
        self.maybe_sync_db_cache();
        self.record_input(sql);
        let parsed = match self.parse_client_text(sql) {
            Ok(b) => b,
            Err(e) => {
                self.last_error = e.number;
                // Parse/compile errors do NOT honor SET XACT_ABORT ON in SQL Server,
                // except for the specific compilation error codes in Babelfish `err_handler.c`.
                if self.xact_abort
                    && self.transaction.depth() > 0
                    && failure::is_xact_abort_txn_compilation_error(e.number)
                {
                    let _ = self.rollback_tx(None);
                }
                self.shared.metrics.record_error(e.number);
                self.shared.metrics
                    .record_query_duration_for_session(self.session_id, started.elapsed().as_micros() as u64);
                return (vec![ExecOutput::Error(e.clone())], Some(e));
            }
        };
        if self.needs_replica_boundary(&parsed) && !self.statement_publication(&parsed) {
            let result = self.with_replica_boundary(|session| {
                let (out, fatal) = session.execute_parsed_batch(sql, &parsed, started);
                match fatal {
                    Some(error) if !session.cold().approved_prefix => Err(error),
                    _ => Ok((out, fatal)),
                }
            });
            return match result {
                Ok(response) => response,
                Err(error) => (vec![ExecOutput::Error(error.clone())], Some(error)),
            };
        }
        self.execute_parsed_batch(sql, &parsed, started)
    }

    // Keep the SQLite transaction private through the replication vote.
    // This internal boundary must not affect @@TRANCOUNT or batch scope.
    pub(super) fn with_replica_boundary<T>(&mut self, action: impl FnOnce(&mut Self) -> Result<T, SqlError>) -> Result<T, SqlError> {
        self.begin_storage(true, true)
            .map_err(|e| self.map_sqlite_err(e))?;
        self.cold_mut().replica_boundary = true;
        let result = action(self).and_then(|value| {
            self.commit_storage(publication::Boundary::Request)?;
            Ok(value)
        });
        self.cold_mut().replica_boundary = false;
        self.cold_mut().approved_prefix = false;
        let completion = self.finish_replica_vote(result.is_ok());
        if result.is_err() && !self.conn.is_autocommit() {
            let cleanup = if self.archiving_suppressed && self.replication_suppressed {
                self.conn.execute_batch("ROLLBACK").map_err(|e| self.map_sqlite_err(e))
            } else {
                self.rollback_storage(false)
            };
            if let Err(error) = cleanup {
                self.note_failed_cleanup();
                return Err(error);
            }
        }
        completion?;
        result
    }

    fn finish_replica_vote(&mut self, committed: bool) -> Result<(), SqlError> {
        let publication = self.tx_resources.as_deref_mut().and_then(|r| r.archive.take());
        if let Some((hook, index)) = self.cold.as_deref_mut().and_then(|c| c.replica_vote.take()) {
            hook.finish_local_commit(index, committed)?;
        }
        if let Some(publication::Record::Failed(error)) = publication {
            return Err(error);
        }
        if committed && publication.is_some() {
            return Err(SqlError::internal("Transaction finished without publishing its archive record."));
        }
        Ok(())
    }

    fn execute_parsed_batch(&mut self, sql: &str, parsed: &ParsedBatchEntry, started: std::time::Instant) -> (Vec<ExecOutput>, Option<SqlError>) {
        let batches = &parsed.batches;
        let has_write = parsed.has_write;
        if has_write
            && !self.skips_request(parsed)
            && !self.replication_suppressed
            && let Some(hook) = self.instance.replication_hook()
            && !hook.is_leader()
        {
            let err = SqlError::new(
                3906,
                16,
                1,
                format!(
                    "Failed to update database \"{}\" because the database is read-only.",
                    self.current_db()
                ),
            );
            self.shared.metrics.record_error(err.number);
            return (vec![ExecOutput::Error(err.clone())], Some(err));
        }
        let mentions_query_store = contains_ascii_ignore_case(sql, "query_store");
        if mentions_query_store && !parsed.has_ddl {
            let _ = self.flush_query_store_for_current_db();
        }
        let db_at_start = self.current_db();
        let should_replay = self.replay_request(parsed);
        let replay_sql = if should_replay { self.execution_mode().replay_sql(sql) } else { std::borrow::Cow::Borrowed(sql) };
        let sources = match self.publication_sources(parsed, sql, &replay_sql) {
            Ok(parts) => parts,
            Err(e) => return (vec![ExecOutput::Error(e.clone())], Some(e)),
        };
        let should_replay = should_replay && sources.is_none();
        let armed = should_replay && self.arm_terminal_commit(parsed, &replay_sql);
        let prev_in_batch = self.in_execute_batch;
        self.in_execute_batch = true;
        let mut outputs = Vec::new();
        let entry_depth = self.transaction.depth();
        let mut progress = 0;
        for batch in batches.iter() {
            // Ad hoc requests share the connection's outer identity scope.
            // Nested execution starts empty and restores its caller on every exit.
            let parent_identity = prev_in_batch.then(|| self.cold_mut().scope_identity.take());
            // LOCAL cursor names and cursor variables have batch lifetime.
            // Preserve a nested caller even on RETURN, GOTO and errors.
            let outer = self.enter_cursor_scope(HashMap::new());
            let tables = prev_in_batch.then(|| self.enter_table_scope());
            let mut batch_vars = HashMap::new();
            std::mem::swap(&mut self.cold_mut().vars, &mut batch_vars);
            self.hoist_declares(&batch.statements);
            let parsing = self.parseonly;
            self.parseonly = batch.parse_only.unwrap_or(parsing);
            if !self.parseonly && !batch.ignored_databases.is_empty() {
                outputs.extend(batch.ignored_databases.iter().map(|name| {
                    ExecOutput::info(2701, 0, 99, format!(
                        "Database name '{name}' ignored, referencing object in tempdb."
                    ))
                }));
            }
            let res = self.exec_stmt_list_tracked(&batch.statements, &mut outputs, &mut progress, sources.as_deref());
            if prev_in_batch {
                self.parseonly = parsing;
            }
            match tables {
                Some(tables) => self.leave_table_scope(tables),
                None => self.cleanup_table_vars(),
            }
            self.cold_mut().vars = batch_vars;
            self.leave_cursor_scope(outer, &[]);
            if let Some(saved) = parent_identity { self.cold_mut().scope_identity = saved; }
            match res {
                Ok(FlowSignal::Goto(label)) => {
                    self.in_execute_batch = prev_in_batch;
                    self.disarm_terminal_commit(armed);
                    let err = SqlError::new(
                        133,
                        15,
                        1,
                        format!(
                            "A GOTO statement references the label '{label}' but the label has not been declared."
                        ),
                    );
                    self.shared.metrics.record_error(err.number);
                    self.shared.metrics
                        .record_query_duration_for_session(self.session_id, started.elapsed().as_micros() as u64);
                    outputs.push(ExecOutput::Error(err.clone()));
                    return (outputs, Some(err));
                }
                Ok(FlowSignal::Return(_)) | Ok(_) => {}
                Err(e) => {
                    self.in_execute_batch = prev_in_batch;
                    let published = self.disarm_terminal_commit(armed);
                    let e = if should_replay && !published {
                        self.journal_failed_request(&db_at_start, sql, &replay_sql, parsed, progress, entry_depth)
                            .err().unwrap_or(e)
                    } else { e };
                    self.last_error = e.number;
                    self.shared.metrics.record_error(e.number);
                    self.shared.metrics
                        .record_query_duration_for_session(self.session_id, started.elapsed().as_micros() as u64);
                    outputs.push(ExecOutput::Error(e.clone()));
                    return (outputs, Some(e));
                }
            }
        }
        self.in_execute_batch = prev_in_batch;
        let should_replay = should_replay && !self.disarm_terminal_commit(armed)
            && !self.rolled_back_request(parsed, entry_depth);
        if should_replay && self.transaction.depth() == 0 && !self.conn.is_autocommit()
            && let Some(ExecOutput::Error(err)) = outputs.iter().find(|out| matches!(out, ExecOutput::Error(_)))
        {
            return (vec![ExecOutput::Error(err.clone())], Some(err.clone()));
        }
        if should_replay
            && let Err(e) = self.journal_request(&db_at_start, &replay_sql, has_write)
        {
            outputs.push(ExecOutput::Error(e.clone()));
            return (outputs, Some(e));
        }
        let elapsed_us = started.elapsed().as_micros() as u64;
        if self.stats_time
            && !batches.iter().all(|b| {
                b.statements
                    .iter()
                    .all(|s| matches!(s, Stmt::SetOption(_) | Stmt::NoOp))
            })
        {
            let elapsed_ms = elapsed_us / 1000;
            outputs.push(ExecOutput::message(format!(
                "SQL Server Execution Times:\n   CPU time = {elapsed_ms} ms,  elapsed time = {elapsed_ms} ms."
            )));
        }
        if !self.showplan_text
            && !self.showplan_xml
            && !self.showplan_all
            && !self.noexec
            && !self.parseonly
            && self.transaction.depth() == 0
            && !self.replication_suppressed
            && !mentions_query_store
            && !contains_ascii_ignore_case(sql, "__sys_")
            && batches.iter().any(|b| {
                b.statements.iter().any(|s| {
                    matches!(
                        s,
                        Stmt::Select(_) | Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_)
                    )
                })
            })
        {
            let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
            self.query_store.record_fast(sql, elapsed_us, now_ms);
        }
        if self
            .shared
            .metrics
            .record_query_duration_for_session(self.session_id, elapsed_us)
        {
            tracing::warn!(
                spid = self.session_id,
                elapsed_ms = elapsed_us / 1000,
                sql_prefix = %sql.chars().take(160).collect::<String>(),
                "Slow SQL batch"
            );
        }
        (outputs, None)
    }


}

#[derive(Default, Clone, Copy)]
pub(super) struct DynSysViewFlags {
    msgs: bool,
    cfgs: bool,
    logins: bool,
    srv_mem: bool,
    hadr: bool,
}

impl Session {
    pub(super) fn collect_expr_sys_views(expr: &Expr, flags: &mut DynSysViewFlags) {
        match expr {
            Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => {
                Self::collect_sys_view_flags(sub, flags);
            }
            Expr::InSubquery { expr, subquery, .. } => {
                Self::collect_expr_sys_views(expr, flags);
                Self::collect_sys_view_flags(subquery, flags);
            }
            Expr::QuantifiedCompare { left, subquery, .. } => {
                Self::collect_expr_sys_views(left, flags);
                Self::collect_sys_view_flags(subquery, flags);
            }
            Expr::Unary { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Collate { expr, .. } => Self::collect_expr_sys_views(expr, flags),
            Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
                Self::collect_expr_sys_views(left, flags);
                Self::collect_expr_sys_views(right, flags);
            }
            Expr::AtTimeZone { expr, tz } => {
                Self::collect_expr_sys_views(expr, flags);
                Self::collect_expr_sys_views(tz, flags);
            }
            Expr::InList { expr, list, .. } => {
                Self::collect_expr_sys_views(expr, flags);
                for item in list {
                    Self::collect_expr_sys_views(item, flags);
                }
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                Self::collect_expr_sys_views(expr, flags);
                Self::collect_expr_sys_views(low, flags);
                Self::collect_expr_sys_views(high, flags);
            }
            Expr::Like {
                expr,
                pattern,
                escape,
                ..
            } => {
                Self::collect_expr_sys_views(expr, flags);
                Self::collect_expr_sys_views(pattern, flags);
                if let Some(esc) = escape {
                    Self::collect_expr_sys_views(esc, flags);
                }
            }
            Expr::Case {
                operand,
                when_clauses,
                else_clause,
            } => {
                if let Some(op) = operand {
                    Self::collect_expr_sys_views(op, flags);
                }
                for (w, t) in when_clauses {
                    Self::collect_expr_sys_views(w, flags);
                    Self::collect_expr_sys_views(t, flags);
                }
                if let Some(e) = else_clause {
                    Self::collect_expr_sys_views(e, flags);
                }
            }
            Expr::Convert { expr, style, .. } => {
                Self::collect_expr_sys_views(expr, flags);
                if let Some(st) = style {
                    Self::collect_expr_sys_views(st, flags);
                }
            }
            Expr::FunctionCall {
                name,
                args,
                within_group,
                over,
                ..
            } => {
                if name.table_name().eq_ignore_ascii_case("FORMATMESSAGE") {
                    flags.msgs = true;
                }
                for arg in args {
                    if let pockettsql_parser::FunctionArg::Expr(e) = arg {
                        Self::collect_expr_sys_views(e, flags);
                    }
                }
                if let Some(wg) = within_group {
                    for ob in wg {
                        Self::collect_expr_sys_views(&ob.expr, flags);
                    }
                }
                if let Some(w) = over {
                    for p in &w.partition_by {
                        Self::collect_expr_sys_views(p, flags);
                    }
                    for ob in &w.order_by {
                        Self::collect_expr_sys_views(&ob.expr, flags);
                    }
                }
            }
            Expr::MethodCall { target, args, .. } => {
                Self::collect_expr_sys_views(target, flags);
                for a in args {
                    Self::collect_expr_sys_views(a, flags);
                }
            }
            Expr::StaticMethodCall { args, .. } => {
                for a in args {
                    Self::collect_expr_sys_views(a, flags);
                }
            }
            Expr::JsonObject { pairs, .. } => {
                for (k, v) in pairs {
                    Self::collect_expr_sys_views(k, flags);
                    Self::collect_expr_sys_views(v, flags);
                }
            }
            Expr::JsonArray { items, .. } => {
                for item in items {
                    Self::collect_expr_sys_views(item, flags);
                }
            }
            Expr::JsonObjectAgg { key, value, .. } => {
                Self::collect_expr_sys_views(key, flags);
                Self::collect_expr_sys_views(value, flags);
            }
            Expr::JsonArrayAgg {
                value, order_by, ..
            } => {
                Self::collect_expr_sys_views(value, flags);
                for ob in order_by {
                    Self::collect_expr_sys_views(&ob.expr, flags);
                }
            }
            _ => {}
        }
    }

    pub(super) fn collect_tf_sys_views(tf: &TableFactor, flags: &mut DynSysViewFlags) {
        match tf {
            TableFactor::Table { name, .. } => {
                let sch = name.schema_name().unwrap_or("");
                if sch.eq_ignore_ascii_case("sys") {
                    match name.table_name().to_ascii_uppercase().as_str() {
                        "MESSAGES" | "SYSMESSAGES" => flags.msgs = true,
                        "SYSCONFIGURES" | "SYSCURCONFIGS" => flags.cfgs = true,
                        "SYSLOGINS" => flags.logins = true,
                        "SERVER_ROLE_MEMBERS" => flags.srv_mem = true,
                        "DM_HADR_DATABASE_REPLICA_STATES" => flags.hadr = true,
                        _ => {}
                    }
                }
            }
            TableFactor::Derived { query, .. } => {
                Self::collect_sys_view_flags(query, flags);
            }
            TableFactor::Pivot { source, .. } | TableFactor::Unpivot { source, .. } => {
                Self::collect_tf_sys_views(source, flags);
            }
            _ => {}
        }
    }

    pub(super) fn collect_sys_view_flags(sel: &SelectStmt, flags: &mut DynSysViewFlags) {
        for c in &sel.ctes {
            Self::collect_sys_view_flags(&c.query, flags);
        }
        Self::collect_set_expr_sys_views(&sel.body, flags);
    }

    pub(super) fn collect_set_expr_sys_views(se: &SetExpr, flags: &mut DynSysViewFlags) {
        match se {
            SetExpr::Query(q) => {
                for item in &q.projection {
                    if let SelectItem::Expr { expr, .. } = item {
                        Self::collect_expr_sys_views(expr, flags);
                    }
                }
                for tr in &q.from {
                    for relation in tr.relations() {
                        Self::collect_tf_sys_views(relation, flags);
                    }
                    for on_expr in tr.conditions() {
                        Self::collect_expr_sys_views(on_expr, flags);
                    }
                }
                if let Some(w) = &q.where_clause {
                    Self::collect_expr_sys_views(w, flags);
                }
                if let Some(h) = &q.having {
                    Self::collect_expr_sys_views(h, flags);
                }
            }
            SetExpr::SetOp { left, right, .. } => {
                Self::collect_set_expr_sys_views(left, flags);
                Self::collect_set_expr_sys_views(right, flags);
            }
            SetExpr::Parenthesized(inner) => Self::collect_sys_view_flags(inner, flags),
        }
    }

    pub(super) fn maybe_sync_dynamic_sys_views(&self, sel: &SelectStmt) -> Result<(), SqlError> {
        let mut flags = DynSysViewFlags::default();
        Self::collect_sys_view_flags(sel, &mut flags);
        if flags.msgs {
            sync_messages_cache(&self.conn, &self.instance.list_custom_messages())?;
        }
        if flags.cfgs {
            sync_configs_cache(&self.conn, &self.instance.list_configurations())?;
        }
        if flags.logins {
            sync_syslogins_cache(&self.conn, &self.instance.list_logins_detailed())?;
        }
        if flags.srv_mem {
            sync_server_role_members_cache(
                &self.conn,
                &self.instance.list_server_role_members_detailed(),
            )?;
        }
        if flags.hadr {
            // Another connection could wait for a schema change of this transaction.
            let ids = self.conn.prepare_cached("SELECT database_id FROM __sys_databases_cache ORDER BY 1")
                .and_then(|mut rows| rows.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>())
                .map_err(|e| self.map_sqlite_err(e))?;
            let is_pri = self.instance.replication_hook().is_none_or(|h| h.is_leader());
            sync_dm_hadr_replica_states_cache(&self.conn, &ids, is_pri)?;
        }
        Ok(())
    }

    // A TEMP write can pin a main-database snapshot even though this
    // transaction has no changes there. READ COMMITTED needs a statement
    // snapshot after the writer releases its lock, not the TEMP snapshot.
    pub(super) fn committed_reader(&mut self, refs: &[&ObjectName]) -> Result<Option<Connection>, SqlError> {
        if self.transaction.depth() == 0 || !self.transaction.storage_active()
            || self.isolation_level != IsolationLevel::ReadCommitted
            || self.has_staged_ops() || self.transaction.schema_changed()
            || self.tx_res().is_some_and(|r| !r.enlisted_dbs.is_empty())
            || self.has_attached_dbs()
            || self.conn.transaction_state(Some("main")).map_err(|e| self.map_sqlite_err(e))?
                == rusqlite::TransactionState::Write
            || self.conn.transaction_state(Some("temp")).map_err(|e| self.map_sqlite_err(e))?
                != rusqlite::TransactionState::Write
        {
            return Ok(None);
        }
        // Attached filegroups can have independent uncommitted writes.
        // Only main and temp can participate in this split.
        if self.conn.db_name(2).is_ok() {
            return Ok(None);
        }
        if refs.is_empty() || refs.iter().any(|name| is_temp_or_var_obj(name)
            || name.db_name().is_some()
            || name.schema_name().is_some_and(|schema| schema.eq_ignore_ascii_case("sys"))) {
            return Ok(None);
        }
        if let Some((version, reader)) = self.tx_resources.as_deref_mut().and_then(|r| r.committed_reader.take())
            && version == self.db_schema_ver.load(Ordering::Acquire)
        {
            return Ok(Some(reader));
        }
        let (_, mut reader) = self.instance.open_database_connection(
            &self.current_db(), Arc::clone(&self.runtime),
        )?;
        // The transport interrupt handle points to the primary connection.
        // Observe the same cancellation flag while stepping the other VM.
        let cancel = Arc::clone(&self.cancel_flag);
        reader.progress_handler(1000, Some(move || cancel.load(Ordering::Acquire)))
            .map_err(|e| self.map_sqlite_err(e))?;
        reader.pragma_update(None, "query_only", true).map_err(|e| self.map_sqlite_err(e))?;
        super::udf_vm::register_scalar_udf_hook(
            &reader, RuntimeSlot::new(Arc::clone(&self.runtime)), self.shared.parse_cache.clone(),
        );
        Ok(Some(reader))
    }

    pub(super) fn return_committed_reader(&mut self, reader: Option<Connection>) {
        if let Some(reader) = reader
            && self.transaction.depth() > 0
            && reader.is_autocommit()
            && matches!(reader.transaction_state(None::<&str>), Ok(rusqlite::TransactionState::None))
        {
            let ver = self.db_schema_ver.load(Ordering::Acquire);
            self.tx_res_mut().committed_reader = Some((ver, reader));
        }
    }

    pub(super) fn write_lock_error(&self, error: SqlError) -> SqlError {
        if error.is_attention() {
            error.with_origin(pockettsql_types::error::ErrorOrigin::Attention {
                statement_terminated: !self.xact_abort,
            })
        } else {
            error
        }
    }

    /// Multi-step writes can mutate storage before entering run_bound_write.
    /// Establish the boundary before the first mutation, including trigger DML.
    pub(super) fn with_write_scope(
        &mut self,
        multi_step: bool,
        outputs: &mut Vec<ExecOutput>,
        execute: impl FnOnce(&mut Self, &mut Vec<ExecOutput>) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        let has_triggers = match self.cold().current_dml_target_oid {
            Some(oid) if oid > 0 && !self.cold().finds_bad_row => !self.triggers_for_table_cached(oid)?.is_empty() || self.cascade_fires_triggers(oid)?,
            _ => false,
        };
        let captured = || match self.cold().current_dml_target_oid {
            Some(oid) if oid > 0 => pockettsql_catalog::change_capture::is_captured(&self.conn, oid),
            _ => Ok(false),
        };
        if !multi_step && !has_triggers && !captured()? {
            return execute(self, outputs);
        }
        // A trigger can itself issue BEGIN and COMMIT. Make the outer
        // transaction visible to session state before entering its body.
        if has_triggers && self.transaction.depth() == 0 && self.conn.is_autocommit() {
            let start = outputs.len();
            self.begin_tx()?;
            let result = self.materialize_tx_to_sqlite()
                .and_then(|()| execute(self, outputs))
                .and_then(|()| {
                    self.check_attention()?;
                    if self.transaction.depth() == 0 {
                        return Err(SqlError::new(3609, 16, 1, "The transaction ended in the trigger. The batch has been aborted."));
                    }
                    self.transaction.mark_write();
                    self.commit_tx()
                });
            if let Err(error) = &result {
                // The client already has what the trigger sent.
                if error.origin == pockettsql_types::error::ErrorOrigin::StorageLock {
                    outputs.truncate(start);
                }
                if self.transaction.depth() > 0 {
                    self.rollback_tx(None)?;
                }
            }
            return result;
        }
        if self.transaction.depth() > 0 && !self.transaction.storage_active() {
            self.materialize_tx_to_sqlite()?;
        }
        // Acquire the writer before reading transition rows. Retrying a late
        // lock upgrade would require replaying arbitrary statement effects.
        let start = outputs.len();
        let result = self.with_statement_boundary(true, |session| {
            execute(session, outputs)?;
            session.check_attention()
        });
        match &result {
            Err(error) if error.origin == pockettsql_types::error::ErrorOrigin::StorageLock => outputs.truncate(start),
            // The module of INSERT ... EXEC has reported its own errors already.
            Err(_) if !has_triggers => {
                let reported = outputs.split_off(start);
                outputs.extend(reported.into_iter().filter(|o| matches!(o, ExecOutput::Error(_) | ExecOutput::Message(_))));
            }
            Err(_) => {}
            Ok(()) => self.transaction.mark_write(),
        }
        result
    }

    pub(super) fn materialize_tx_to_sqlite(&mut self) -> Result<(), SqlError> {
        self.materialize_storage(true)
    }

    pub(super) fn materialize_storage(&mut self, reserve_writer: bool) -> Result<(), SqlError> {
        if self.transaction.storage_active() {
            return Ok(());
        }
        // Shared-cache DDL prevents preparing even ROLLBACK while another
        // connection owns sqlite_master. Compile cleanup before admitting writes.
        if !reserve_writer {
            self.prepare_cleanup().map(|_| ()).map_err(|e| self.map_sqlite_err(e))?;
        }
        let immediate = reserve_writer
            || self.tx_res().is_some_and(|r| r.staged_ops.iter().any(|op| matches!(op, StagedTxOp::Write(_))));
        if immediate {
            self.take_writer()?;
        }
        self.begin_storage(immediate, true)
            .map_err(|e| self.map_sqlite_err(e))?;
        self.transaction.storage_started();
        // Catch up any user savepoints already established in the logical transaction
        // (for instance, a database enlisted after SAVE TRAN ran in another DB).
        if !self.has_staged_ops() && self.transaction.mark_count() > 0 {
            for slot in 0..self.transaction.mark_count() {
                if let Err(error) = self.create_storage_mark(slot) {
                    if !self.conn.is_autocommit() {
                        let _ = self.conn.execute_batch("ROLLBACK");
                    }
                    self.transaction.storage_ended();
                    return Err(error);
                }
            }
        }
        // The SQLite transaction is fresh. On replay failure discard the entire
        // prefix and keep the original queue, including named savepoints.
        if let Err(error) = self.replay_staged_ops() {
            if !self.conn.is_autocommit()
                && let Err(cleanup) = self.conn.execute_batch("ROLLBACK")
            {
                self.transaction.doom();
                if self.conn.is_autocommit() { self.transaction.storage_ended(); }
                return Err(self.map_sqlite_err(cleanup));
            }
            self.transaction.storage_ended();
            return Err(error);
        }
        if let Some(r) = self.tx_resources.as_deref_mut() {
            r.staged_ops.clear();
        }
        Ok(())
    }

    fn create_storage_mark(&mut self, slot: usize) -> Result<(), SqlError> {
        self.conn.execute_batch(&format!("SAVEPOINT __pql_user_{slot}"))
            .map_err(|e| self.map_sqlite_err(e))?;
        let open = self.cold().open_boundaries;
        self.tx_res_mut().mark_boundaries.borrow_mut().insert(slot, open);
        Ok(())
    }

    fn replay_staged_ops(&mut self) -> Result<(), SqlError> {
        let len = self.tx_res().map_or(0, |r| r.staged_ops.len());
        for i in 0..len {
            let slot_opt = match &self.tx_res().unwrap().staged_ops[i] {
                StagedTxOp::Savepoint(slot) => Some(*slot),
                StagedTxOp::Write(_) => None,
            };
            if let Some(slot) = slot_opt {
                self.create_storage_mark(slot)?;
            } else {
                let StagedTxOp::Write(w) = &self.tx_res().unwrap().staged_ops[i] else {
                    unreachable!()
                };
                retry_busy_cancellable(&self.cancel_flag, || {
                    self.conn.execute(&w.bound.sql, rusqlite::params_from_iter(w.params.iter()))
                })
                .map_err(|e| self.map_sqlite_err_for_write(e, &w.bound))?;
            }
        }
        Ok(())
    }

    pub(super) fn can_stage_tx_write(&self, bound: &pockettsql_binder::BoundWrite) -> Option<(i64, String)> {
        // Counting matching rows cannot validate runtime assignments.
        if !bound.assignments_fit || bound.has_volatile_sysvar
            || self.transaction.depth() <= 0
            || self.transaction.storage_active()
            || self.cold().trigger_depth > 0
            || !bound.output_columns.is_empty()
            || bound.track_identity
            || bound.sql.contains(" RETURNING ")
            || self.has_attached_dbs()
            || self.tx_res().is_some_and(|r| !r.enlisted_dbs.is_empty())
            || bound.sql.contains("\"__temp_")
            || bound.sql.contains("\"#")
        {
            return None;
        }
        let oid = self.cold().current_dml_target_oid?;
        // Any unproven precondition falls back to execution on this connection.
        let target = self.simple_write_target(oid).ok()??;
        if target.has_foreign_keys || !target.filegroup.eq_ignore_ascii_case("PRIMARY") {
            return None;
        }
        let phys = target.physical;
        if phys.contains("__temp_") {
            return None;
        }
        if !find_triggers_for_table(&self.conn, oid).ok()?.is_empty() {
            return None;
        }
        // Constraints can fail even when every literal fits its column.
        let constrained: bool = self.conn.query_row(
            "SELECT instr(upper(sql), 'CHECK') > 0 OR EXISTS (
                SELECT 1 FROM pragma_index_list(?1) WHERE [unique] AND origin <> 'pk'
             ) FROM sqlite_master WHERE type='table' AND name=?1",
            params![&phys], |row| row.get(0)
        ).ok()?;
        if constrained {
            return None;
        }
        let has_fk = {
            let mut st = self
                .conn
                .prepare(&format!("PRAGMA foreign_key_list({})", sqlite_ident(&phys)))
                .ok()?;
            st.query([]).ok()?.next().ok()?.is_some()
        };
        if has_fk || contains_subquery_select(&bound.sql) {
            return None;
        }
        let is_insert = bound.sql.starts_with("INSERT INTO ");
        let is_update = bound.sql.starts_with("UPDATE ");
        let is_delete = bound.sql.starts_with("DELETE FROM ");
        if !is_insert && !is_update && !is_delete {
            return None;
        }
        if is_insert
            && (find_top_level_keyword_outside_quotes(&bound.sql, " VALUES ").is_none()
                || find_top_level_keyword_outside_quotes(&bound.sql, " ON CONFLICT ").is_some()
                || bound.sql.starts_with("INSERT OR "))
        {
            return None;
        }
        if is_update && find_top_level_keyword_outside_quotes(&bound.sql, " FROM ").is_some() {
            return None;
        }
        // If this same transaction already staged writes against the same table and this
        // write is an UPDATE/DELETE, materialize first so predicates observe uncommitted rows.
        if (is_update || is_delete)
            && self
                .tx_res()
                .is_some_and(|r| r.staged_ops.iter().any(|op| matches!(op, StagedTxOp::Write(w) if w.target_oid == oid)))
        {
            return None;
        }
        Some((oid, phys))
    }

    pub(super) fn try_count_staged_affected(
        &self,
        phys: &str,
        bound: &pockettsql_binder::BoundWrite,
        sqlite_params: &[rusqlite::types::Value],
    ) -> Result<usize, SqlError> {
        if bound.sql.starts_with("INSERT INTO ") {
            if let Some(v_idx) = find_top_level_keyword_outside_quotes(&bound.sql, " VALUES ") {
                return Ok(count_insert_values_tuples(&bound.sql[v_idx + 8..]));
            }
            return Ok(1);
        }
        if let Some(where_idx) = find_top_level_keyword_outside_quotes(&bound.sql, " WHERE ") {
            let where_part = &bound.sql[where_idx..];
            let (rewritten_where, probe_params) =
                remap_sqlite_numbered_params(where_part, sqlite_params);
            let count_sql = format!(
                "SELECT COUNT(*) FROM {}{}",
                sqlite_table_ref(phys),
                rewritten_where
            );
            let cnt: i64 = self
                .conn
                .query_row(
                    &count_sql,
                    rusqlite::params_from_iter(probe_params.iter()),
                    |r| r.get(0),
                )
                .map_err(|e| self.map_sqlite_err(e))?;
            Ok(cnt.max(0) as usize)
        } else {
            let count_sql = format!("SELECT COUNT(*) FROM {}", sqlite_table_ref(phys));
            let cnt: i64 = self
                .conn
                .query_row(&count_sql, [], |r| r.get(0))
                .map_err(|e| self.map_sqlite_err(e))?;
            Ok(cnt.max(0) as usize)
        }
    }
}

pub(super) fn find_top_level_keyword_outside_quotes(sql: &str, kw_upper: &str) -> Option<usize> {
    let bytes = sql.as_bytes();
    let kw_bytes = kw_upper.as_bytes();
    if bytes.len() < kw_bytes.len() {
        return None;
    }
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => {
                in_single = true;
                i += 1;
                continue;
            }
            b'"' => {
                in_double = true;
                i += 1;
                continue;
            }
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            _ => {}
        }
        if depth == 0
            && i + kw_bytes.len() <= bytes.len()
            && sql[i..i + kw_bytes.len()].eq_ignore_ascii_case(kw_upper)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub(super) fn contains_subquery_select(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = true;
            i += 1;
            continue;
        }
        if i + 6 <= bytes.len() && sql[i..i + 6].eq_ignore_ascii_case("SELECT") {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let next_ok = i + 6 == bytes.len() || !bytes[i + 6].is_ascii_alphanumeric();
            if prev_ok && next_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

pub(super) fn count_insert_values_tuples(values_tail: &str) -> usize {
    let bytes = values_tail.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0i32;
    let mut tuples = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'(' => {
                if depth == 0 {
                    tuples += 1;
                }
                depth += 1;
            }
            b')' => depth = (depth - 1).max(0),
            b';' if depth == 0 => break,
            _ => {}
        }
        i += 1;
    }
    tuples.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_marks_before_touching_uncommittable_storage() {
        let engine = crate::Engine::new(Instance::in_memory().unwrap());
        for materialized in [false, true] {
            let mut s = engine.open_session("master", "sa").unwrap();
            s.begin_named_tx(Some("Root"), None).unwrap();
            s.save_tx("a").unwrap();
            s.save_tx("b").unwrap();
            s.rollback_tx(Some("a")).unwrap();
            s.save_tx("c").unwrap();
            if materialized {
                s.materialize_tx_to_sqlite().unwrap();
            }
            s.transaction.doom();
            s.reset_connection(true).unwrap();
            assert!(s.transaction.doomed());
            assert_eq!(s.save_tx("d").unwrap_err().number, 3930);
            assert_eq!(s.begin_tx().unwrap_err().number, 3930);
            assert_eq!(s.commit_tx().unwrap_err().number, 3930);
            for (name, number) in [("b", 6401), ("A", 6401), ("C", 3931), ("d", 6401)] {
                assert_eq!(s.rollback_tx(Some(name)).unwrap_err().number, number);
            }
            assert_eq!(s.trancount(), 1);
            assert_eq!(s.transaction.storage_active(), materialized);
            s.rollback_tx(Some("Root")).unwrap();
            s.begin_tx().unwrap();
            assert_eq!(s.rollback_tx(Some("c")).unwrap_err().number, 6401);
            s.commit_tx().unwrap();
        }
    }

    #[test]
    fn failed_begin_and_pool_reset_release_snapshot_history() {
        let engine = crate::Engine::new(pockettsql_catalog::Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.isolation_level = IsolationLevel::Snapshot;
        s.conn.execute_batch("BEGIN").unwrap();
        assert!(s.begin_tx().is_err());
        assert!(!s.instance.snapshot_manager.has_snapshot_activity());
        s.conn.execute_batch("ROLLBACK").unwrap();
        s.begin_tx().unwrap();
        assert!(s.instance.snapshot_manager.has_snapshot_activity());
        s.execute_batch("USE msdb").unwrap();
        assert_eq!(s.current_db(), "msdb");
        assert_eq!(s.trancount(), 1);
        assert!(s.instance.snapshot_manager.has_snapshot_activity());
        s.reset_connection(false).unwrap();
        assert!(!s.instance.snapshot_manager.has_snapshot_activity());
        assert_eq!(s.current_db(), "master");
        assert_eq!(s.trancount(), 0);
        // Error 911 (missing database) aborts the transaction and releases snapshot history.
        s.isolation_level = IsolationLevel::Snapshot;
        s.begin_tx().unwrap();
        assert!(s.instance.snapshot_manager.has_snapshot_activity());
        assert_eq!(s.execute_batch("USE no_such_db_snapshot_test").unwrap_err().number, 911);
        assert_eq!(s.current_db(), "master");
        assert_eq!(s.trancount(), 0);
        assert!(!s.instance.snapshot_manager.has_snapshot_activity());
    }

    #[test]
    fn replay_failure_cannot_commit_a_prefix_on_retry() {
        let engine = crate::Engine::new(pockettsql_catalog::Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE Replay(v INT); BEGIN TRAN; INSERT Replay VALUES(1); INSERT Replay VALUES(2)").unwrap();
        assert_eq!(s.tx_res().unwrap().staged_ops.len(), 2);
        let StagedTxOp::Write(second) = &mut s.tx_res_mut().staged_ops[1] else { panic!() };
        let original = std::mem::replace(&mut second.bound.sql, "INSERT INTO missing VALUES(2)".into());
        assert!(s.commit_tx().is_err());
        assert_eq!(s.trancount(), 1);
        assert!(s.conn.is_autocommit());
        assert!(s.commit_tx().is_err());
        let StagedTxOp::Write(second) = &mut s.tx_res_mut().staged_ops[1] else { panic!() };
        second.bound.sql = original;
        s.commit_tx().unwrap();
        let out = s.execute_batch("SELECT v FROM Replay ORDER BY v").unwrap();
        assert!(out.iter().any(|o| matches!(o, ExecOutput::ResultSet(r)
            if r.rows == vec![vec![SqlValue::Int(1)], vec![SqlValue::Int(2)]])));
    }
}

#[cfg(test)]
mod bulk_attention {
    use super::*;

    #[test]
    fn discard_current_bulk_even_if_attention_arrives_on_final_row() {
        for explicit in [false, true] {
            for interrupt_at in [2, 1, 0] {
                let db = pockettsql_catalog::Instance::in_memory().unwrap();
                let engine = crate::Engine::new(db);
                let mut s = engine.open_session("master", "sa").unwrap();
                s.execute_batch("CREATE TABLE #dest (id INT NOT NULL);").unwrap();
                if explicit {
                    s.execute_batch("BEGIN TRAN").unwrap();
                }
                s.execute_batch("INSERT INTO #dest VALUES (9)").unwrap();
                s.execute_batch("INSERT BULK #dest (id INT)").unwrap();
                let table = sqlite_ident(&s.cold().pending_bulk.as_ref().unwrap().target.physical_name);
                let (_, flag) = s.interrupt_handle();
                flag.store(interrupt_at == 0, Ordering::Release);
                // Inject attention synchronously after a real write, without a timing race.
                let signal = Arc::clone(&flag);
                s.conn.create_scalar_function(
                    "signal_attention", 1, rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                    move |ctx| {
                        if ctx.get::<i32>(0)? == interrupt_at {
                            signal.store(true, Ordering::Release);
                        }
                        Ok(0)
                    },
                ).unwrap();
                s.conn.execute_batch(&format!(
                    "CREATE TEMP TRIGGER signal AFTER INSERT ON {table}
                     BEGIN SELECT signal_attention(new.id); END;"
                )).unwrap();
                let rows = vec![vec![SqlValue::Int(1)], vec![SqlValue::Int(2)]];
                let err = s.execute_bulk_rows(&["id".into()], rows).unwrap_err();
                assert!(err.is_attention(), "{err:?}");
                assert!(s.cold().pending_bulk.is_none());
                assert!(!flag.load(Ordering::Acquire));
                if explicit {
                    s.execute_batch("COMMIT").unwrap();
                }
                s.execute_batch("INSERT INTO #dest VALUES (10)").unwrap();
                let mut stmt = s.conn.prepare(&format!("SELECT id FROM {table} ORDER BY id")).unwrap();
                let ids = stmt.query_map([], |r| r.get::<_, i32>(0)).unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>().unwrap();
                assert_eq!(ids, [9, 10]);
            }
        }
    }
}
