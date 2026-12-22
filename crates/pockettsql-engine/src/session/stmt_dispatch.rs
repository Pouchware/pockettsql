use pockettsql_types::collation::Name;
use pockettsql_parser::CreateTriggerStmt;
use super::dml_triggers::is_fk_drop_error;
use super::format_mstvf::*;
use super::helpers::*;
use super::row_writes::{WriteTarget, sole_delete, sole_update};
use super::*;

/// Whether the statements that EXEC runs decide on @@ERROR. A system
/// procedure without statements of its own succeeds as one statement.
fn runs_statements(call: &pockettsql_parser::ExecStmt) -> bool {
    let name = call.proc_name.table_name().name_key();
    name == "sp_executesql" || !(name.starts_with("sp_") || name.starts_with("xp_"))
}

impl Session {
    /// T-SQL variables have batch/routine scope, not block scope: a `DECLARE @x`
    /// inside an unexecuted `IF`/`ELSE`/`WHILE`/`TRY` branch still defines `@x`
    /// with value `NULL` across the batch/module (without overwriting parameters).
    pub(super) fn hoist_declares(&mut self, stmts: &[Stmt]) {
        for s in stmts {
            match s {
                Stmt::Declare(decls) => {
                    for d in decls {
                        if let Some(tt_obj) = &d.table_type {
                            if let Some(base_ty) = resolve_alias_obj_on_conn(&self.conn, tt_obj).ok().flatten() {
                                self.vars
                                    .entry(d.name.name_key())
                                    .or_insert_with(|| (base_ty, SqlValue::Null));
                            }
                        } else {
                            let base_ty = resolve_sql_type_alias(&self.conn, &d.sql_type)
                                .map(|(t, _)| t)
                                .unwrap_or_else(|_| d.sql_type.clone());
                            self.vars
                                .entry(d.name.name_key())
                                .or_insert_with(|| (base_ty, SqlValue::Null));
                        }
                    }
                }
                Stmt::BeginEnd(inner) => self.hoist_declares(inner),
                Stmt::If {
                    then_branch,
                    else_branch,
                    ..
                } => {
                    self.hoist_declares(then_branch);
                    if let Some(eb) = else_branch {
                        self.hoist_declares(eb);
                    }
                }
                Stmt::While { body, .. } => {
                    self.hoist_declares(body);
                }
                Stmt::TryCatch {
                    try_body,
                    catch_body,
                } => {
                    self.hoist_declares(try_body);
                    self.hoist_declares(catch_body);
                }
                _ => {}
            }
        }
    }

    pub(super) fn exec_stmt_list(
        &mut self,
        stmts: &pockettsql_parser::StmtList,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        self.exec_stmt_list_tracked(stmts, outputs, &mut 0, None)
    }

    // A failed runtime statement reports zero affected rows even if a
    // projection sent a prefix. Binding failures preserve the previous count.
    // Batch continuation is a separate decision (e.g. column count errors).
    pub(super) fn record_statement_error(&mut self, error: &SqlError) {
        self.last_error = error.number;
        if failed_at_run_time(error) {
            self.rowcount = 0;
        }
    }

    /// The innermost statement that fails gives the error its line.
    fn locate_error(&self, error: &mut SqlError, stmt: &Stmt, line: Option<i32>) {
        self.mark_wrong_kind(error);
        self.adapt_to_version(error);
        let module = |name: &ObjectName| Some(Arc::from(name.table_name()));
        match stmt {
            // Binding the arguments happens before the first line.
            Stmt::Exec(call) if error.origin == pockettsql_types::error::ErrorOrigin::ParameterBinding =>
                error.locate(0, Some(&call.proc_name.display().into())),
            _ => {
                let Some(line) = line else { return };
                let created = match stmt {
                    Stmt::CreateProcedure(stmt) => module(&stmt.name),
                    Stmt::CreateFunction(stmt) => module(&stmt.name),
                    Stmt::CreateTrigger(stmt) => module(&stmt.name),
                    Stmt::CreateView(stmt) => module(&stmt.name),
                    _ => None,
                };
                error.locate(line, created.as_ref().or(self.module_name.as_ref()));
            }
        }
    }

    pub(super) fn exec_stmt_list_tracked(
        &mut self,
        stmts: &pockettsql_parser::StmtList,
        outputs: &mut Vec<ExecOutput>,
        progress: &mut usize,
        sources: Option<&[String]>,
    ) -> Result<FlowSignal, SqlError> {
        // Consume once at the outer list, never inside a trigger. RPC
        // parameter declarations must run before the captured registers.
        let inputs = self.replay_inputs.take();
        let mut pc = 0usize;
        while pc < stmts.len() {
            if pc + 1 == stmts.len() && let Some(inputs) = inputs {
                inputs.restore(self);
            }
            let cur_stmt = &stmts[pc];
            let first_output = outputs.len();
            let outcome = if let Some(parts) = sources
                && crate::engine::stmt_contains_write(cur_stmt)
            {
                let record = self.statement_record(&parts[pc])?;
                let start = outputs.len();
                let db = self.current_db();
                let result = self.with_replica_boundary(|session| {
                    let signal = session.exec_stmt(cur_stmt, outputs)?;
                    if let Some(ExecOutput::Error(e)) = outputs[start..].iter().find(|o| matches!(o, ExecOutput::Error(_))) {
                        return Err(e.clone());
                    }
                    session.journal_request(&db, &record, true)?;
                    Ok(signal)
                });
                if result.is_err() {
                    outputs.truncate(start);
                }
                result
            } else {
                self.exec_stmt(cur_stmt, outputs)
            };
            if self.nocount && outputs.len() > first_output && matches!(outputs.last(), Some(ExecOutput::ResultSet(_))) {
                outputs.push(ExecOutput::Uncounted);
            }
            for output in outputs.iter_mut().skip(first_output) {
                match output {
                    ExecOutput::Error(error) => self.locate_error(error, cur_stmt, stmts.line(pc)),
                    ExecOutput::Message(message) => self.locate_error(message, cur_stmt, stmts.line(pc)),
                    _ => {}
                }
            }
            let sig = match outcome {
                Ok(s) => s,
                Err(mut e) => {
                    self.locate_error(&mut e, cur_stmt, stmts.line(pc));
                    self.metrics.record_error(e.number);
                    let is_dml = matches!(
                        cur_stmt,
                        Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_) | Stmt::Merge(_)
                    );
                    let failure = self.statement_failure(&e, is_dml).in_trigger(self.trigger_depth > 0, &e);
                    let e = failure.diagnostic(e);
                    self.record_statement_error(&e);
                    // TRY hides the error, but not the end of the statement.
                    if is_dml && self.try_depth > 0 && !self.nocount && failed_at_run_time(&e)
                    {
                        outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                    }
                    if self.may_continue_after(failure)
                        || (matches!(cur_stmt, Stmt::Exec(_)) && self.ends_scope_only(&e))
                    {
                        outputs.push(ExecOutput::Error(e));
                        pc += 1;
                        continue;
                    }
                    self.apply_uncaught_failure(failure)?;
                    *progress += pc;
                    return Err(e);
                }
            };
            self.count_after_statement(cur_stmt);
            if !matches!(
                cur_stmt,
                Stmt::Declare(_)
                    | Stmt::DeclareTable { .. }
                    | Stmt::NoOp
                    | Stmt::Label(_)
                    | Stmt::If { .. }
                    | Stmt::While { .. }
                    | Stmt::BeginEnd(_)
                    | Stmt::TryCatch { .. }
                    | Stmt::Return(_)
                    | Stmt::RaisError { set_error: true, .. }
            ) && !matches!(cur_stmt, Stmt::Exec(call) if runs_statements(call)) {
                self.last_error = 0;
            }
            match sig {
                FlowSignal::None => {
                    pc += 1;
                }
                FlowSignal::Goto(target) => {
                    if let Some(pos) = stmts
                        .iter()
                        .position(|st| matches!(st, Stmt::Label(l) if l.same_name(&target)))
                    {
                        pc = pos + 1;
                    } else {
                        return Ok(FlowSignal::Goto(target));
                    }
                }
                sig => return Ok(sig),
            }
        }
        *progress += pc;
        Ok(FlowSignal::None)
    }

    /// @@ROWCOUNT after a statement that does not count rows. Most of them
    /// set it to 0, and an assignment of a variable sets it to 1.
    fn count_after_statement(&mut self, stmt: &Stmt) {
        self.rowcount = match stmt {
            Stmt::Select(_) | Stmt::SelectAssign(_) | Stmt::Insert(_) | Stmt::InsertBulk { .. } | Stmt::BulkInsert { .. }
            | Stmt::Update(_) | Stmt::Delete(_) | Stmt::Merge(_) | Stmt::Exec(_)
            | Stmt::ReceiveFromQueue { .. } | Stmt::SendOnConversation { .. } | Stmt::BeginDialog { .. } | Stmt::XmlModifyVar { .. }
            | Stmt::DeclareTable { .. } | Stmt::DeclareCursor { .. } | Stmt::DeclareCursorVar(_) | Stmt::SetCursorVar { .. }
            | Stmt::Dbcc(_) | Stmt::DbccCheckIdent { .. } | Stmt::NoOp | Stmt::Label(_) | Stmt::Goto(_)
            // These have set the count themselves.
            | Stmt::If { .. } | Stmt::While { .. } | Stmt::TryCatch { .. } | Stmt::BeginEnd(_)
            | Stmt::Break | Stmt::Continue => return,
            Stmt::Declare(variables) if variables.iter().all(|v| v.init.is_none()) => return,
            Stmt::Declare(_) | Stmt::SetVar { .. } | Stmt::Return(Some(_)) => 1,
            Stmt::FetchCursor { .. } => i32::from(self.fetch_status == 0),
            _ => 0,
        };
    }

    fn check_schema_access(&self, stmt: &Stmt) -> Result<(), SqlError> {
        for name in stmt.query_table_references() {
            if !is_temp_or_var_obj(name) {
                self.instance.lock_manager.acquire(self.session_id, self.schema_key(name),
                    LockMode::SchemaProbe, self.lock_wait())?;
            }
        }
        Ok(())
    }

    pub(super) fn schema_key(&self, name: &ObjectName) -> LockKey {
        LockKey::schema(name.db_name().unwrap_or(&self.current_db_cached),
            name.schema_name().unwrap_or("dbo"), name.table_name())
    }

    pub(super) fn exec_stmt(
        &mut self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        let start = outputs.len();
        let _clock = self.hold_clock(!matches!(stmt, Stmt::If { .. } | Stmt::While { .. }
            | Stmt::BeginEnd(_) | Stmt::TryCatch { .. } | Stmt::Exec(_)));
        match self.exec_stmt_once(stmt, outputs) {
            Err(e) if e.origin == pockettsql_types::error::ErrorOrigin::StorageLock => {
                self.wait_for_storage(stmt, outputs, start)
            }
            result => result,
        }
    }

    /// Every reading of the clock in a statement returns the same time.
    pub(super) fn hold_clock(&self, hold: bool) -> pockettsql_catalog::ClockScope {
        let runtime = self.runtime.read();
        if self.transaction.depth() == 0 && self.trigger_depth == 0 {
            runtime.clock.end_transaction();
        }
        runtime.clock.enter(hold)
    }

    /// SQL Server sessions working on different objects do not conflict, but
    /// SQLite admits one writer per file and locks sqlite_master for DDL.
    /// Wait like a lock request instead of exposing that boundary.
    #[cold]
    fn wait_for_storage(
        &mut self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
        start: usize,
    ) -> Result<FlowSignal, SqlError> {
        // Nested statements wait on their own. Repeating a compound statement
        // or a procedure would run its completed statements twice. Database
        // operations span several files and retry their catalog steps.
        let repeatable = matches!(stmt, Stmt::Select(_) | Stmt::SelectAssign(_) | Stmt::SetVar { .. }
                | Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_) | Stmt::Merge(_)
                | Stmt::TruncateTable { .. })
            || (stmt_is_ddl_like(stmt)
                && !matches!(stmt, Stmt::CreateDatabase { .. } | Stmt::DropDatabase { .. }
                    | Stmt::AlterDatabase { .. } | Stmt::RestoreDatabase { .. } | Stmt::RestoreLog { .. }));
        let limit = u64::try_from(self.lock_timeout_ms).unwrap_or(30_000).min(30_000);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(limit);
        let mut delay = std::time::Duration::from_millis(1);
        while repeatable
            && !self.transaction.doomed()
            // A WAL snapshot older than another commit can never be upgraded.
            && !(self.transaction.storage_active() && self.instance.is_directory_mode())
            && std::time::Instant::now() < deadline
        {
            self.check_attention()?;
            std::thread::sleep(delay);
            delay = (delay * 2).min(std::time::Duration::from_millis(20));
            outputs.truncate(start);
            match self.exec_stmt_once(stmt, outputs) {
                Err(e) if e.origin == pockettsql_types::error::ErrorOrigin::StorageLock => {}
                result => return result,
            }
        }
        Err(SqlError::lock_timeout(false))
    }

    fn exec_stmt_once(
        &mut self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        use super::execution_mode::Dispatch;
        if let Some(trace) = &mut self.transaction_trace {
            trace.position = trace.base + outputs.len();
        }
        let executes = match self.execution_mode().dispatch(stmt) {
            Dispatch::Skip => return Ok(FlowSignal::None),
            Dispatch::UnsupportedPlan => return Err(SqlError::internal("SHOWPLAN is unsupported for this statement.")),
            Dispatch::Explain => false,
            Dispatch::Execute => true,
        };
        let into = match stmt {
            Stmt::Select(s) => s.body.into_target(),
            _ => None,
        };
        let is_local_temp = match stmt {
            Stmt::Select(_) => into.is_some_and(|name| name.parts.len() == 1
                && name.table_name().starts_with('#') && !name.table_name().starts_with("##")),
            Stmt::CreateTable(ct) => {
                ct.name.parts.len() == 1
                    && ct.name.table_name().starts_with('#')
                    && !ct.name.table_name().starts_with("##")
            }
            Stmt::DropTable { name, .. } => {
                name.parts.len() == 1
                    && name.table_name().starts_with('#')
                    && !name.table_name().starts_with("##")
            }
            Stmt::DropTables { names, .. } => names.iter().all(|name| {
                name.parts.len() == 1
                    && name.table_name().starts_with('#')
                    && !name.table_name().starts_with("##")
            }),
            _ => false,
        };
        if self.transaction.doomed() {
            let writes_log = matches!(
                stmt,
                Stmt::Insert(_)
                    | Stmt::Update(_)
                    | Stmt::Delete(_)
                    | Stmt::Merge(_)
                    | Stmt::TruncateTable { .. }
                    | Stmt::BulkInsert { .. }
                    | Stmt::CreateTable(_)
                    | Stmt::DropTable { .. }
                    | Stmt::DropTables { .. }
                    | Stmt::AlterTable(_)
                    | Stmt::CreateIndex(_)
                    | Stmt::DropIndex { .. }
                    | Stmt::AlterIndex { .. }
                    | Stmt::CreateView(_)
                    | Stmt::DropView { .. }
                    | Stmt::CreateProcedure(_)
                    | Stmt::DropProcedure { .. }
                    | Stmt::CreateFunction(_)
                    | Stmt::DropFunction { .. }
                    | Stmt::CreateTrigger(_)
                    | Stmt::DropTrigger { .. }
                    | Stmt::CreateSchema { .. }
                    | Stmt::DropSchema { .. }
                    | Stmt::CreateSequence { .. }
                    | Stmt::AlterSequence { .. }
                    | Stmt::DropSequence { .. }
            ) || into.is_some();
            if writes_log {
                self.require_committable()?;
            }
        }
        if self.instance.lock_manager.has_holders() {
            self.check_schema_access(stmt)?;
        }
        self.validate_catalog_scope(stmt)?;
        self.check_object_names(stmt)?;
        if (into.is_some() || is_object_ddl_stmt(stmt)) && !is_local_temp && !self.is_current_principal_sysadmin() {
            let req_perm = match stmt {
                Stmt::CreateTable(_) | Stmt::Select(_) => Some("CREATE TABLE"),
                Stmt::CreateView(_) => Some("CREATE VIEW"),
                Stmt::CreateProcedure(_) => Some("CREATE PROCEDURE"),
                Stmt::CreateFunction(_) => Some("CREATE FUNCTION"),
                Stmt::CreateSchema { .. } => Some("CREATE SCHEMA"),
                Stmt::CreateSynonym { .. } => Some("CREATE SYNONYM"),
                _ => Some("ALTER"),
            };
            crate::security::check_ddl_permission(
                &self.conn,
                &self.current_db(),
                self.current_user_name(),
                req_perm,
            )?;
        }
        if self.transaction.depth() == 0 {
            self.runtime.write().current_tx_id = self.instance.allocate_tx_id();
        }
        let target = match stmt {
            Stmt::AlterTable(t) => Some(&t.name),
            Stmt::DropTable { name, .. } => Some(name),
            Stmt::CreateIndex(i) => Some(&i.table),
            Stmt::DropIndex { table, .. } => table.as_ref(),
            Stmt::AlterIndex { table, .. } => Some(table),
            _ => None,
        };
        let acquired = if let Some(name) = target.filter(|n| executes && !is_temp_or_var_obj(n)) {
            let key = self.schema_key(name);
            if self.instance.lock_manager.has_holders() {
                self.instance.lock_manager.acquire(
                    self.session_id, key.clone(), LockMode::SchemaProbe, self.lock_wait(),
                )?;
            }
            let oid = self.find_table_cached(name.schema_name().unwrap_or("dbo"), name.table_name())?
                .map(|t| t.object_id);
            self.instance.lock_manager.begin_schema_change(
                self.session_id, key, self.transaction.mark_count(), self.lock_wait(), oid,
            )?
        } else {
            None
        };
        // Nested statements must not inherit or consume another statement's
        // suppressed arithmetic diagnostic.
        let track = pockettsql_types::arithmetic_returns_null(self.ansi_warnings, self.arithabort);
        let saved = if track { self.runtime.write().arithmetic_notice.take() } else { None };
        let indexed = match stmt {
            Stmt::CreateTable(table) => Some(&table.name),
            Stmt::AlterTable(table) => Some(&table.name),
            Stmt::CreateIndex(index) => Some(&index.table),
            _ => None,
        };
        let mut res = match indexed.filter(|_| executes) {
            Some(table) => self.with_key_warnings(table, outputs, |s, out| s.exec_stmt_inner(stmt, out)),
            None => self.exec_stmt_inner(stmt, outputs),
        };
        if res.is_err() {
            self.observe_storage_error();
        }
        if track {
            let notice = std::mem::replace(&mut self.runtime.write().arithmetic_notice, saved);
            if let (Err(error), Some(number)) = (&mut res, notice)
                && error.number == 515 && error.trailing_info.is_none()
            {
                let message = if number == 3607 { "Divide by zero occurred." } else { "Arithmetic overflow occurred." };
                error.trailing_info = Some(Box::new(SqlError::new(number, 0, 0, message)));
            }
        }
        if executes && res.is_ok() && stmt_is_ddl_like(stmt) && !is_local_temp {
            self.invalidate_db_schema();
        }
        if let Some(key) = acquired
            && (self.transaction.depth() == 0 || res.is_err())
        {
            self.instance.lock_manager.release_schema_change(self.session_id, key);
        }
        res
    }

    /// USE and MARS environment restoration share the same physical switch.
    /// A session owns its TEMP schema across changes of the main database.
    pub(super) fn switch_database(&mut self, name: &str) -> Result<(), SqlError> {
        if name.same_name(&self.current_db_cached) {
            return Ok(());
        }
        if self.transaction.depth() > 0 || self.transaction.storage_active() || !self.conn.is_autocommit() {
            return Err(SqlError::new(50000, 16, 1,
                "Switching databases inside a transaction is not supported by PocketTSQL."));
        }
        if self.db_pin.is_none() {
            return Err(SqlError::internal("Cannot change databases during archive replay"));
        }
        self.release_read_snapshot();
        let pin = self.instance.pin_database(name)?;
        let (previous, collation) = {
            let rt = self.runtime.read();
            (rt.compat_level, rt.collation)
        };
        let opened = (|| {
            let (canonical, mut conn) = self.instance.open_database_connection(name, Arc::clone(&self.runtime))?;
            if !self.temp_tables.is_empty() {
                // Copy the schema as one consistent image, including generated
                // triggers, indexes, identity counters and rowversion state.
                let backup = rusqlite::backup::Backup::new_with_names(&self.conn, "temp", &mut conn, "temp")
                    .map_err(|e| self.map_sqlite_err(e))?;
                if !matches!(backup.step(-1).map_err(|e| self.map_sqlite_err(e))?, rusqlite::backup::StepResult::Done) {
                    return Err(SqlError::internal("Could not transfer the session TEMP schema."));
                }
            }
            Ok((canonical, conn))
        })();
        let (canonical, conn) = opened.inspect_err(|_| {
            let mut rt = self.runtime.write();
            rt.db_name.clone_from(&self.current_db_cached);
            rt.compat_level = previous;
            rt.collation = collation;
        })?;
        self.fast_stmts.clear();
        self.conn.replace(conn);
        self.db_pin = Some(pin);
        self.attach_scalar_udf_hook();
        self.attached_dbs.borrow_mut().clear();
        self.user_stack.clear();
        self.app_role_cookie = None;
        {
            let mut rt = self.runtime.write();
            rt.open_symmetric_keys.clear();
            rt.current_user_name = "dbo".into();
            pockettsql_types::collation::DatabaseCollation::change(rt.collation);
        }
        self.refresh_db_schema_handle(&canonical);
        Ok(())
    }

    pub(super) fn exec_stmt_inner(
        &mut self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        if self.cancel_flag.load(Ordering::Relaxed) {
            return Err(SqlError::cancelled());
        }
        self.prepare_statement_transaction(stmt)?;
        match stmt {
            Stmt::UpdateStatistics { target } => {
                let meta = self.resolve_user_table(target)?;
                pockettsql_planner::update_table_statistics(&self.conn, &meta)?;
                self.rowcount = 0;
                if !self.nocount {
                    outputs.push(ExecOutput::Done);
                }
                Ok(FlowSignal::None)
            }
            Stmt::CreateStatistics {
                name,
                table,
                columns,
                where_clause,
            } => {
                let meta = execute_create_statistics(
                    &self.conn,
                    name,
                    table,
                    columns,
                    where_clause.as_ref(),
                )?;
                let _ = pockettsql_planner::update_table_statistics(&self.conn, &meta);
                self.rowcount = 0;
                if !self.nocount {
                    outputs.push(ExecOutput::Done);
                }
                Ok(FlowSignal::None)
            }
            Stmt::DropStatistics { targets } => {
                execute_drop_statistics(&self.conn, targets)?;
                self.rowcount = 0;
                if !self.nocount {
                    outputs.push(ExecOutput::Done);
                }
                Ok(FlowSignal::None)
            }
            Stmt::NoOp => Ok(FlowSignal::None),
            Stmt::Select(sel) => self.exec_select_stmt(sel, outputs),
            Stmt::Insert(ins) => {
                let through = self.insert_through(ins)?;
                let through_view = through.as_ref().is_some_and(|t| t.written.through_view);
                let ins = through.as_ref().map_or(ins, |t| &t.stmt);
                if self.showplan_text || self.showplan_xml || self.showplan_all {
                    let bound = bind_insert(ins, &self.conn, self)?;
                    return self.emit_showplan(&bound.sql, outputs);
                }
                let mut target_oid = None;
                let mut target_meta_opt = None;
                if !is_temp_or_var_obj(&ins.table) {
                    let s = ins.table.schema_name().unwrap_or("dbo");
                    if let Some(tm) = self.find_table_cached(s, ins.table.table_name())? {
                        self.check_table_clustered_index_enabled(tm.object_id, &ins.table.display())?;
                        target_oid = Some(tm.object_id);
                        let db_now = self.current_db();
                        if !through_view && !self.is_current_principal_sysadmin() {
                            crate::security::check_object_permission_with_chain(
                                &self.conn,
                                &db_now,
                                self.current_user_name(),
                                tm.object_id,
                                "INSERT",
                                self.ownership_chain_schema.as_deref(),
                            )?;
                        }
                        target_meta_opt = Some(tm);
                    }
                }
                if let pockettsql_parser::InsertSource::Select(sel) = &ins.source {
                    self.check_select_permissions(sel)?;
                }
                let prev_verb = self.current_dml_verb;
                let prev_oid = self.current_dml_target_oid;
                self.current_dml_verb = "INSERT";
                self.current_dml_target_oid = target_oid;
                let allocate = target_meta_opt.as_ref().is_some_and(|t| t.custom_identity().is_some())
                    || ins.table.db_name().is_some()
                    || ins.table.table_name().starts_with("##")
                    || self.temp_tables.get(&ins.table.table_name().name_key())
                        .is_some_and(|t| t.custom_identity().is_some());
                let res = self.skipping_duplicates(outputs, |s, out| {
                    match &through {
                        Some(t) if !t.written.checks.is_empty() => s.with_view_checks(&t.written.table, &t.written.checks, &["INSERT"], out,
                            |s, out| s.guarded_insert(ins, target_meta_opt.as_ref(), allocate, out)),
                        _ => s.guarded_insert(ins, target_meta_opt.as_ref(), allocate, out),
                    }
                });
                self.current_dml_verb = prev_verb;
                self.current_dml_target_oid = prev_oid;
                res?;
                if self.stats_io {
                    self.emit_stats_io(ins.table.table_name(), self.rowcount.max(0) as u64, outputs);
                }
                Ok(FlowSignal::None)
            }
            Stmt::InsertBulk {
                table,
                columns,
                keep_identity,
                check_constraints,
                keep_nulls,
            } => {
                let schema = table.schema_name().unwrap_or("dbo").to_string();
                let tname = table.table_name().to_string();
                let is_temp = tname.starts_with('#') && !tname.starts_with("##");
                let target = if is_temp {
                    self.temp_tables.get(&tname.to_ascii_lowercase()).cloned()
                } else {
                    find_table(&self.conn, &schema, &tname)?
                }.ok_or_else(|| SqlError::invalid_object(&table.display()))?;
                self.pending_bulk = Some(PendingBulkInsert {
                    database: self.current_db(),
                    target,
                    source_types: columns.iter()
                        .map(|(_, ty)| resolve_sql_type_alias(&self.conn, ty).map(|(ty, _)| ty))
                        .collect::<Result<_, _>>()?,
                    table_schema: schema,
                    table_name: tname,
                    columns: columns.iter().map(|(c, _)| c.clone()).collect(),
                    keep_identity: *keep_identity,
                    check_constraints: *check_constraints,
                    keep_nulls: *keep_nulls,
                    is_temp,
                });
                Ok(FlowSignal::None)
            }
            Stmt::Update(upd) => self.exec_update_stmt(upd, outputs),
            Stmt::Delete(del) => self.exec_delete_stmt(del, outputs),
            Stmt::CreateDatabase { name, collation } => {
                let collation = collation.as_deref().map(known_collation).transpose()?
                    .unwrap_or_else(pockettsql_types::CollationInfo::server);
                self.instance.create_database_with(name, collation.name)?;
                let _ = self.instance.sync_connection_db_cache(&self.conn);
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropDatabase { name, if_exists } => {
                // An earlier three-part name keeps the file open in this session.
                self.release_read_snapshot();
                self.detach_databases()?;
                self.instance.drop_database(name, *if_exists)?;
                let _ = self.instance.sync_connection_db_cache(&self.conn);
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::AlterDatabase { .. } => self.exec_alter_database_stmt(stmt, outputs),
            Stmt::CreateMasterKey { password } => {
                pockettsql_catalog::tde::create_master_key(&self.conn, password)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateCertificate { name, subject } => {
                pockettsql_catalog::tde::create_certificate(&self.conn, name, subject)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateSymmetricKey { .. }
            | Stmt::OpenSymmetricKey { .. }
            | Stmt::CloseSymmetricKey { .. }
            | Stmt::DropSymmetricKey { .. }
            | Stmt::CreateAsymmetricKey { .. }
            | Stmt::DropAsymmetricKey { .. } => self.exec_crypto_or_approle_stmt(stmt, outputs),
            Stmt::CreateDatabaseEncryptionKey {
                algorithm,
                encryptor_cert,
            } => {
                let db_now = self.current_db();
                let db_id = self
                    .instance
                    .list_databases()
                    .unwrap_or_default()
                    .into_iter()
                    .find(|(_, n, ..)| n.same_name(&db_now))
                    .map(|(id, ..)| id)
                    .unwrap_or(1);
                let master_conn = if db_now.eq_ignore_ascii_case("master") {
                    None
                } else {
                    let helper_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                        "master",
                        &self.runtime.read().login_name,
                    )));
                    self.instance
                        .open_database_connection("master", helper_rt)
                        .ok()
                        .map(|(_, c)| c)
                };
                pockettsql_catalog::tde::create_database_encryption_key(
                    &self.conn,
                    master_conn.as_ref(),
                    &db_now,
                    db_id,
                    algorithm,
                    encryptor_cert,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::DropDatabaseEncryptionKey => {
                let db_now = self.current_db();
                let master_conn = if db_now.eq_ignore_ascii_case("master") {
                    None
                } else {
                    let helper_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                        "master",
                        &self.runtime.read().login_name,
                    )));
                    self.instance
                        .open_database_connection("master", helper_rt)
                        .ok()
                        .map(|(_, c)| c)
                };
                pockettsql_catalog::tde::drop_database_encryption_key(
                    &self.conn,
                    master_conn.as_ref(),
                    &db_now,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateColumnMasterKey {
                name,
                provider,
                key_path,
            } => {
                pockettsql_catalog::tde::create_column_master_key(
                    &self.conn, name, provider, key_path,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::DropColumnMasterKey { name } => {
                pockettsql_catalog::tde::drop_column_master_key(&self.conn, name)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateColumnEncryptionKey {
                name,
                cmk_name,
                algorithm,
                encrypted_value,
            } => {
                pockettsql_catalog::tde::create_column_encryption_key(
                    &self.conn,
                    name,
                    cmk_name,
                    algorithm,
                    encrypted_value,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::DropColumnEncryptionKey { name } => {
                pockettsql_catalog::tde::drop_column_encryption_key(&self.conn, name)?;
                Ok(FlowSignal::None)
            }
            Stmt::UseDatabase { name } => {
                let (old_db, old) = (self.current_db(), self.database_collation());
                self.switch_database(name)?;
                let new = self.database_collation();
                if !self.quiet_database_change {
                    outputs.push(ExecOutput::EnvDbChange {
                        old_db,
                        new_db: self.current_db(),
                        collations: (old != new).then_some((old, new)),
                    });
                }
                Ok(FlowSignal::None)
            }
            Stmt::CreateSchema { name, elements } => {
                execute_create_schema(&self.conn, name)?;
                for (index, element) in elements.iter().enumerate() {
                    if let Err(mut error) = self.exec_stmt(element, &mut Vec::new()) {
                        let _ = execute_drop_schema(&self.conn, name, true);
                        error.locate(elements.line(index).unwrap_or(1), None);
                        let mut last = SqlError::new(2759, 16, 0, "CREATE SCHEMA failed due to previous errors.");
                        last.locate(elements.line(elements.len() - 1).unwrap_or(1), None);
                        return Err(error.followed_by(last));
                    }
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropSchema { name, if_exists } => {
                execute_drop_schema(&self.conn, name, *if_exists)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateLogin { name, password } => {
                self.instance.create_login(name, password)?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::AlterLogin {
                name,
                password,
                enable,
                default_database,
            } => {
                self.instance.alter_login(
                    name,
                    password.as_deref(),
                    *enable,
                    default_database.as_deref(),
                )?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::AlterAuthorization { .. } => {
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropLogin { name, if_exists } => {
                self.instance.drop_login(name, *if_exists)?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateTable(ct) => {
                let tbl = ct.name.table_name();
                let mut local = None;
                if ct.name.parts.len() == 1 && tbl.starts_with('#') {
                    let mut table = ct.clone();
                    keep_server_collation(&mut table.columns);
                    skip_foreign_keys(&table.name, &mut table.columns.iter_mut().collect::<Vec<_>>(),
                        Some(&mut table.constraints), outputs)?;
                    local = Some(table);
                }
                let ct = local.as_ref().unwrap_or(ct);
                if ct.name.parts.len() == 1 && tbl.starts_with("##") {
                    let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                        "tempdb",
                        &self.runtime.read().login_name,
                    )));
                    let (_, tconn) = self.instance.open_database_connection("tempdb", rt)?;
                    execute_create_table(&tconn, ct, "tempdb")?;
                } else if ct.name.parts.len() == 1 && tbl.starts_with('#') {
                    if ct.system_versioning {
                        return Err(SqlError::new(13568, 16, 1, format!(
                            "System-versioned temporal table '{tbl}' cannot be created in a 'tempdb' database.")));
                    }
                    self.create_temp_table(tbl, &ct.columns, &ct.constraints, false)?;
                } else {
                    let sch = ct.name.schema_name().unwrap_or("dbo").to_string();
                    let obj = tbl.to_string();
                    let cmd_txt = format!("CREATE TABLE {}", ct.name.display());
                    self.run_with_ddl_trigger(
                        "CREATE_TABLE",
                        &sch,
                        &obj,
                        "TABLE",
                        &cmd_txt,
                        outputs,
                        |s| {
                            if let Some(fg) = &ct.filegroup {
                                let cur_db = s.current_db();
                                s.instance.ensure_filegroup_attached(&cur_db, &s.conn, fg)?;
                            }
                            execute_create_table(&s.conn, ct, &s.current_db())?;
                            Ok(())
                        },
                    )?;
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropTable { name, if_exists } => {
                self.drop_single_table(name, *if_exists, outputs)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropTables { names, if_exists } => {
                let mut pending: Vec<&ObjectName> = names.iter().collect();
                // Each table that cannot be dropped has its own error.
                let mut failed: Option<SqlError> = None;
                while !pending.is_empty() {
                    let mut next_pending = Vec::new();
                    let mut dropped_any = false;
                    let mut first_fk_err: Option<SqlError> = None;
                    for name in &pending {
                        let result = self.check_drop(name, super::object_names::Kind::Table, *if_exists)
                            .and_then(|()| self.drop_single_table(name, *if_exists, outputs));
                        match result {
                            Ok(()) => dropped_any = true,
                            Err(e) if is_fk_drop_error(&e) && pending.len() > 1 => {
                                if first_fk_err.is_none() {
                                    first_fk_err = Some(e);
                                }
                                next_pending.push(*name);
                            }
                            // The first error of a table goes to CATCH at once.
                            Err(e) if self.try_depth > 0 => return Err(e),
                            Err(e) if matches!(e.number, 3701 | 3705) => failed = Some(match failed.take() {
                                Some(first) => first.followed_by(e),
                                None => e,
                            }),
                            Err(e) => return Err(e),
                        }
                    }
                    if !dropped_any {
                        if let Some(e) = first_fk_err {
                            return Err(e);
                        }
                        break;
                    }
                    pending = next_pending;
                }
                if let Some(error) = failed {
                    return Err(error);
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateView(cv) => {
                let source = bind_select(&cv.query, &self.conn, self)?;
                pockettsql_binder::binder::validate_view_projection(cv, &source.columns)?;
                let columns = view_columns(cv, source.columns);
                let schema = cv.name.schema_name().unwrap_or("dbo");
                self.run_with_ddl_trigger(
                    "CREATE_VIEW",
                    schema,
                    cv.name.table_name(),
                    "VIEW",
                    &cv.raw_sql,
                    outputs,
                    |s| {
                        let id = upsert_module(&s.conn, schema, cv.name.table_name(), "V", &cv.raw_sql, cv.write.replaces())?;
                        pockettsql_catalog::schema::save_view_columns(&s.conn, id, &columns)
                    },
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropView { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let cmd_txt = format!("DROP VIEW {}", name.display());
                self.run_with_ddl_trigger(
                    "DROP_VIEW",
                    schema,
                    name.table_name(),
                    "VIEW",
                    &cmd_txt,
                    outputs,
                    |s| drop_module(&s.conn, schema, name.table_name(), "V", *if_exists),
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateProcedure(cp) => {
                let schema = cp.name.schema_name().unwrap_or("dbo");
                self.run_with_ddl_trigger(
                    "CREATE_PROCEDURE",
                    schema,
                    cp.name.table_name(),
                    "PROCEDURE",
                    &cp.raw_sql,
                    outputs,
                    |s| {
                        let oid = upsert_module(
                            &s.conn,
                            schema,
                            cp.name.table_name(),
                            "P",
                            &cp.raw_sql,
                            cp.write.replaces(),
                        )?;
                        let pmeta = params_to_catalog_meta(&s.conn, &cp.params, None);
                        upsert_module_parameters(&s.conn, oid, &pmeta)?;
                        Ok(())
                    },
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropProcedure { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let cmd_txt = format!("DROP PROCEDURE {}", name.display());
                self.run_with_ddl_trigger(
                    "DROP_PROCEDURE",
                    schema,
                    name.table_name(),
                    "PROCEDURE",
                    &cmd_txt,
                    outputs,
                    |s| drop_module(&s.conn, schema, name.table_name(), "P", *if_exists),
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateFunction(cf) => {
                match &cf.kind {
                    FunctionKind::Scalar { body, .. }
                    | FunctionKind::MultiStatementTable { body, .. } => {
                        validate_function_body(body)?;
                    }
                    FunctionKind::InlineTable { query } => {
                        pockettsql_binder::binder::validate_inline_function(cf, query, &self.conn, self)?;
                    }
                }
                let schema = cf.name.schema_name().unwrap_or("dbo");
                let obj_ty = match &cf.kind {
                    FunctionKind::Scalar { .. } => "FN",
                    FunctionKind::InlineTable { .. } => "IF",
                    FunctionKind::MultiStatementTable { .. } => "TF",
                };
                self.run_with_ddl_trigger(
                    "CREATE_FUNCTION",
                    schema,
                    cf.name.table_name(),
                    "FUNCTION",
                    &cf.raw_sql,
                    outputs,
                    |s| {
                        let oid = upsert_module(
                            &s.conn,
                            schema,
                            cf.name.table_name(),
                            obj_ty,
                            &cf.raw_sql,
                            cf.write.replaces(),
                        )?;
                        let ret_ty = match &cf.kind {
                            FunctionKind::Scalar { return_type, .. } => Some(return_type),
                            _ => None,
                        };
                        let pmeta = params_to_catalog_meta(&s.conn, &cf.params, ret_ty);
                        upsert_module_parameters(&s.conn, oid, &pmeta)?;
                        Ok(())
                    },
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropFunction { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let tbl = name.table_name();
                let cmd_txt = format!("DROP FUNCTION {}", name.display());
                self.run_with_ddl_trigger(
                    "DROP_FUNCTION",
                    schema,
                    tbl,
                    "FUNCTION",
                    &cmd_txt,
                    outputs,
                    |s| {
                        if find_module(&s.conn, schema, tbl, Some("FN"))?.is_some() {
                            drop_module(&s.conn, schema, tbl, "FN", *if_exists)
                        } else if find_module(&s.conn, schema, tbl, Some("IF"))?.is_some() {
                            drop_module(&s.conn, schema, tbl, "IF", *if_exists)
                        } else {
                            drop_module(&s.conn, schema, tbl, "TF", *if_exists)
                        }
                    },
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateTrigger(ct) => self.exec_create_trigger_stmt(ct, outputs),
            Stmt::DropTrigger {
                name,
                if_exists,
                scope,
            } => {
                let schema = name.schema_name().unwrap_or("dbo");
                match scope {
                    Some(TriggerScope::AllServer) => {
                        let cur_db = self.current_db();
                        if cur_db.eq_ignore_ascii_case("master") {
                            drop_trigger(&self.conn, "dbo", name.table_name(), *if_exists)?;
                        } else {
                            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                                "master",
                                &self.runtime.read().login_name,
                            )));
                            let (_, mconn) =
                                self.instance.open_database_connection("master", rt)?;
                            drop_trigger(&mconn, "dbo", name.table_name(), *if_exists)?;
                        }
                    }
                    _ => {
                        let cmd_txt = format!("DROP TRIGGER {}", name.display());
                        self.run_with_ddl_trigger(
                            "DROP_TRIGGER",
                            schema,
                            name.table_name(),
                            "TRIGGER",
                            &cmd_txt,
                            outputs,
                            |s| drop_trigger(&s.conn, schema, name.table_name(), *if_exists),
                        )?;
                    }
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::ToggleTrigger { .. } => self.exec_toggle_trigger_stmt(stmt, outputs),
            Stmt::CreateSequence { .. } | Stmt::DropSequence { .. } | Stmt::AlterSequence { .. } => self.exec_sequence_stmt(stmt, outputs),
            Stmt::AlterSchemaTransfer { .. } => self.exec_alter_schema_transfer_stmt(stmt, outputs),
            Stmt::DeclareCursor { .. } | Stmt::DeclareCursorVar(..) | Stmt::SetCursorVar { .. } | Stmt::OpenCursor { .. } | Stmt::FetchCursor { .. } | Stmt::CloseCursor { .. } | Stmt::DeallocateCursor { .. } => self.exec_cursor_stmt(stmt, outputs),
            _ => self.exec_stmt_secondary(stmt, outputs),
        }
    }

    fn exec_select_stmt(&mut self, sel: &SelectStmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        self.check_select_permissions(sel)?;
        self.check_select_disabled_clustered_indexes(sel)?;
        if sel.body.into_target().is_some() && (self.showplan_text || self.showplan_xml || self.showplan_all) {
            let (bound, _) = pockettsql_binder::binder::bind_select_into(sel, &self.conn, self)?;
            return self.emit_showplan(&bound.sql, outputs);
        }
        self.maybe_sync_dynamic_sys_views(sel)?;
        let (sel_rewritten, mstvf_temps) = self.materialize_mstvfs_in_select(sel)?;
        let eff_sel = sel_rewritten.as_ref().unwrap_or(sel);
        if let Some(dest) = sel.body.into_target() {
            let result = self.acquire_select_logical_locks(eff_sel, &self.conn).and_then(|()| {
                if self.transaction.depth() > 0 && !self.transaction.storage_active() {
                    self.materialize_tx_to_sqlite()?;
                }
                self.exec_select_into(eff_sel, dest, outputs)
            });
            self.drop_mstvf_temps(&mstvf_temps);
            result?;
            if self.transaction.depth() > 0 {
                self.transaction.mark_write();
            }
            return Ok(FlowSignal::None);
        }
        let committed = self.committed_reader(eff_sel)?;
        let reader = committed.as_ref().unwrap_or(&self.conn);
        self.acquire_select_logical_locks(eff_sel, reader)?;

        let planner_cfg = pockettsql_planner::PlannerConfig {
            parallel_db_path: self.instance.parallel_read_db_path(&self.current_db()),
            maxdop: eff_sel.query_hints.maxdop.unwrap_or(0) as usize,
            trancount: self.transaction.depth(),
            force_for_showplan: false,
            work_mem_bytes: self.metrics.work_mem_bytes.load(Ordering::Relaxed),
        };

        if !self.fmtonly
            && (self.showplan_text || self.showplan_xml || self.showplan_all)
            && let Some(plan) = pockettsql_planner::explain_select_plan(
                eff_sel,
                reader,
                self,
                planner_cfg.clone(),
            )
        {
            self.drop_mstvf_temps(&mstvf_temps);
            return self.emit_planner_showplan(eff_sel, &plan, outputs);
        }

        let mut rs_opt = if !self.fmtonly
            && !self.has_staged_ops()
            && !self.has_nondefault_planner_set_options()
        {
            match pockettsql_planner::try_plan_and_execute(
                eff_sel,
                reader,
                self,
                planner_cfg,
            ) {
                Ok(opt) => opt,
                Err(e) => {
                    self.drop_mstvf_temps(&mstvf_temps);
                    return Err(e);
                }
            }
        } else {
            None
        };

        let (mut rs, bound_json_flags, read_error) = if let Some(planned_rs) = rs_opt.take() {
            self.drop_mstvf_temps(&mstvf_temps);
            (planned_rs, None, None)
        } else {
            let rw_sel = pockettsql_planner::rewrite_select(eff_sel);
            let exec_sel = rw_sel.as_ref().unwrap_or(eff_sel);
            let bound = bind_select(exec_sel, reader, self);
            let bound = match bound {
                Ok(b) => b,
                Err(e) => {
                    self.drop_mstvf_temps(&mstvf_temps);
                    return Err(e);
                }
            };
            if self.fmtonly {
                self.drop_mstvf_temps(&mstvf_temps);
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: bound.columns,
                    rows: Vec::new(),
                }));
                self.rowcount = 0;
                return Ok(FlowSignal::None);
            }
            if self.showplan_text || self.showplan_xml || self.showplan_all {
                self.drop_mstvf_temps(&mstvf_temps);
                return self.emit_showplan(&bound.sql, outputs);
            }
            let b_json_flags = sel.for_json.as_ref().map(|_| {
                bound.projection_semantics.iter().map(|info| info.raw_json).collect::<Vec<_>>()
            });
            let rs_res = self.read_bound_query_on(&bound, committed.as_ref());
            self.drop_mstvf_temps(&mstvf_temps);
            let (rs, error) = rs_res?;
            (rs, b_json_flags, error)
        };
        if read_error.is_none() {
            self.return_committed_reader(committed);
        }
        // The raw rows are internal for serialized projections.
        if (sel.for_json.is_some() || sel.for_xml.is_some()) && let Some(err) = &read_error {
            return Err(err.clone());
        }
        let count = rs.rows.len() as u64;
        if let Some(fj) = &sel.for_json {
            let fallback_flags;
            let json_flags = match bound_json_flags.as_deref() {
                Some(flags) => flags,
                None => {
                    fallback_flags = pockettsql_binder::binder::select_json_col_flags(sel);
                    &fallback_flags
                }
            };
            let mut rows = Vec::new();
            if count > 0 {
                rows.push(vec![SqlValue::String(format_resultset_as_json(&rs, fj, json_flags)?)]);
            }
            rs = ResultSet {
                columns: vec![ColumnMeta::new(
                    "JSON_F52E2B61-18A1-11d1-B105-00805F49916B",
                    SqlType::NVarChar(None),
                    true,
                    false,
                )],
                rows,
            };
            // The completion counts source rows, not the single document.
            self.rowcount = count as i32;
        } else if let Some(fx) = &sel.for_xml {
            let xml = format_resultset_as_xml(sel, &rs, fx)?;
            let (name, sql_type) = if fx.type_directive {
                ("", SqlType::Xml)
            } else {
                ("XML_F52E2B61-18A1-11d1-B105-00805F49916B", SqlType::NText)
            };
            // With TYPE the document is an ordinary value, NULL without rows.
            self.rowcount = if fx.type_directive { 1 } else { count as i32 };
            let rows = match xml {
                Some(xml) if fx.type_directive || !xml.is_empty() => vec![vec![SqlValue::String(xml)]],
                None if fx.type_directive => vec![vec![SqlValue::Null]],
                _ => Vec::new(),
            };
            rs = ResultSet { columns: vec![ColumnMeta::new(name, sql_type, true, false)], rows };
        } else {
            if self.textsize < 2_147_483_647 {
                let limit = self.textsize.max(0) as usize;
                for row in &mut rs.rows {
                    for cell in row.iter_mut() {
                        match cell {
                            SqlValue::String(s) if s.len() > limit => {
                                let mut end = limit;
                                while end > 0 && !s.is_char_boundary(end) {
                                    end -= 1;
                                }
                                s.truncate(end);
                            }
                            SqlValue::Binary(b) if b.len() > limit => {
                                b.truncate(limit);
                            }
                            _ => {}
                        }
                    }
                }
            }
            self.rowcount = count as i32;
        }
        // Rows read before a storage lock are discarded with the attempt.
        if let Some(err) = &read_error
            && err.origin == pockettsql_types::error::ErrorOrigin::StorageLock
        {
            return Err(err.clone());
        }
        outputs.push(ExecOutput::ResultSet(rs));
        if let Some(err) = read_error {
            // CATCH consumes this error and starts a separate result stream.
            return Err(if self.try_depth == 0 {
                err.with_origin(pockettsql_types::error::ErrorOrigin::Projection)
            } else {
                err
            });
        }
        if self.stats_io {
            self.emit_stats_io(first_select_table_name(eff_sel), count, outputs);
        }
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count: self.rowcount as u64,
                is_select: true,
            });
        }
        Ok(FlowSignal::None)
    }

    fn exec_update_stmt(&mut self, upd: &UpdateStmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        if self.showplan_text || self.showplan_xml || self.showplan_all {
            let sql = self.update_plan_sql(upd)?;
            return self.emit_showplan(&sql, outputs);
        }
        let target = self.update_target(upd)?;
        let sole = if target.planned { None } else { sole_update(upd) };
        let upd = sole.as_ref().unwrap_or(upd);
        let local = target.table.as_ref().filter(|t| t.object_id > 0);
        self.check_written_table(local, target.checked, "UPDATE", &upd.target)?;
        let verb = std::mem::replace(&mut self.current_dml_verb, "UPDATE");
        let oid = std::mem::replace(&mut self.current_dml_target_oid, local.map(|t| t.object_id));
        let result = self.with_constraint_guard(local, upd.output.is_some() || !upd.xml_modifies.is_empty(), outputs, |session, out| {
            let run = |session: &mut Self, out: &mut Vec<ExecOutput>| if let Some(meta) = &target.table {
                session.with_write_candidate(meta, Some(upd), &mut 0, out, |s, o| s.exec_update_rows(upd, &target, o))
            } else {
                session.exec_update_rows(upd, &target, out)
            };
            match &target.checks {
                Some((table, checks)) => session.with_view_checks(table, checks, &["UPDATE"], out, run),
                None => run(session, out),
            }
        });
        self.current_dml_verb = verb;
        self.current_dml_target_oid = oid;
        result?;
        self.report_written_table(&target, &upd.target, outputs);
        Ok(FlowSignal::None)
    }

    fn exec_delete_stmt(&mut self, del: &DeleteStmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        if self.showplan_text || self.showplan_xml || self.showplan_all {
            let sql = self.delete_plan_sql(del)?;
            return self.emit_showplan(&sql, outputs);
        }
        let target = self.delete_target(del)?;
        let sole = if target.planned { None } else { sole_delete(del) };
        let del = sole.as_ref().unwrap_or(del);
        let local = target.table.as_ref().filter(|t| t.object_id > 0);
        self.check_written_table(local, target.checked, "DELETE", &del.target)?;
        let verb = std::mem::replace(&mut self.current_dml_verb, "DELETE");
        let oid = std::mem::replace(&mut self.current_dml_target_oid, local.map(|t| t.object_id));
        let result = self.with_constraint_guard(None, del.output.is_some(), outputs, |session, out| {
            session.exec_delete_rows(del, &target, out)
        });
        self.current_dml_verb = verb;
        self.current_dml_target_oid = oid;
        result?;
        self.report_written_table(&target, &del.target, outputs);
        Ok(FlowSignal::None)
    }

    pub(super) fn update_plan_sql(&self, upd: &UpdateStmt) -> Result<String, SqlError> {
        if upd.from.is_empty() && upd.var_assignments.is_empty() && let Ok(bound) = bind_update(upd, &self.conn, self) {
            return Ok(bound.sql);
        }
        Ok(pockettsql_binder::plan_update(upd, &self.conn, self)?.sql)
    }

    pub(super) fn delete_plan_sql(&self, del: &DeleteStmt) -> Result<String, SqlError> {
        if del.from.is_empty() && let Ok(bound) = bind_delete(del, &self.conn, self) {
            return Ok(bound.sql);
        }
        Ok(pockettsql_binder::plan_delete(del, &self.conn, self)?.sql)
    }

    fn check_written_table(
        &self, table: Option<&TableMeta>, permissions: bool, action: &str, name: &ObjectName,
    ) -> Result<(), SqlError> {
        let Some(table) = table else { return Ok(()) };
        self.check_table_clustered_index_enabled(table.object_id, &name.display())?;
        if !permissions || self.is_current_principal_sysadmin() {
            return Ok(());
        }
        crate::security::check_object_permission_with_chain(
            &self.conn, &self.current_db(), self.current_user_name(), table.object_id, action,
            self.ownership_chain_schema.as_deref(),
        )
    }

    fn report_written_table(&mut self, target: &WriteTarget, name: &ObjectName, outputs: &mut Vec<ExecOutput>) {
        if self.stats_io {
            let table = target.table.as_ref().map_or(name.table_name(), |t| &t.table_name).to_owned();
            self.emit_stats_io(&table, self.rowcount.max(0) as u64, outputs);
        }
    }

    fn exec_create_trigger_stmt(&mut self, ct: &CreateTriggerStmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        let schema = ct.name.schema_name().unwrap_or("dbo");
        match &ct.scope {
            TriggerScope::Database => {
                self.run_with_ddl_trigger(
                    "CREATE_TRIGGER",
                    schema,
                    ct.name.table_name(),
                    "TRIGGER",
                    &ct.raw_sql,
                    outputs,
                    |s| {
                        upsert_trigger_with_scope(
                            &s.conn,
                            schema,
                            ct.name.table_name(),
                            0,
                            0,
                            &ct.ddl_events,
                            false,
                            false,
                            false,
                            false,
                            &ct.raw_sql,
                            ct.write.replaces(),
                        )?;
                        Ok(())
                    },
                )?;
            }
            TriggerScope::AllServer => {
                let cur_db = self.current_db();
                if cur_db.eq_ignore_ascii_case("master") {
                    upsert_trigger_with_scope(
                        &self.conn,
                        "dbo",
                        ct.name.table_name(),
                        0,
                        100,
                        &ct.ddl_events,
                        false,
                        false,
                        false,
                        false,
                        &ct.raw_sql,
                        ct.write.replaces(),
                    )?;
                } else {
                    let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                        "master",
                        &self.runtime.read().login_name,
                    )));
                    let (_, mconn) =
                        self.instance.open_database_connection("master", rt)?;
                    upsert_trigger_with_scope(
                        &mconn,
                        "dbo",
                        ct.name.table_name(),
                        0,
                        100,
                        &ct.ddl_events,
                        false,
                        false,
                        false,
                        false,
                        &ct.raw_sql,
                        ct.write.replaces(),
                    )?;
                }
            }
            TriggerScope::Table(_) => {
                let parent_oid = match self.resolve_user_table(&ct.table) {
                    Ok(tm) => {
                        let state = match tm.versioning {
                            Versioning::History => Some(1),
                            Versioning::Current if ct.is_instead_of => Some(2),
                            _ => None,
                        };
                        if let Some(state) = state {
                            return Err(SqlError::new(13569, 16, state, format!(
                                "Cannot create a trigger on a system-versioned temporal table '{}'.",
                                tm.full_name(&self.current_db()))));
                        }
                        tm.object_id
                    }
                    Err(e) => {
                        if ct.is_instead_of {
                            let vschema = ct.table.schema_name().unwrap_or("dbo");
                            let vtbl = ct.table.table_name();
                            let vm = find_module(&self.conn, vschema, vtbl, Some("V"))?
                                .or_else(|| {
                                    if ct.table.schema_name().is_none() {
                                        find_module(&self.conn, "dbo", vtbl, Some("V"))
                                            .ok()
                                            .flatten()
                                    } else {
                                        None
                                    }
                                })
                                .ok_or(e)?;
                            vm.object_id
                        } else {
                            return Err(e);
                        }
                    }
                };
                let on_ins = ct.events.contains(&TriggerEvent::Insert);
                let on_upd = ct.events.contains(&TriggerEvent::Update);
                let on_del = ct.events.contains(&TriggerEvent::Delete);
                self.run_with_ddl_trigger(
                    "CREATE_TRIGGER",
                    schema,
                    ct.name.table_name(),
                    "TRIGGER",
                    &ct.raw_sql,
                    outputs,
                    |s| {
                        upsert_trigger_with_scope(
                            &s.conn,
                            schema,
                            ct.name.table_name(),
                            parent_oid,
                            1,
                            &[],
                            on_ins,
                            on_upd,
                            on_del,
                            ct.is_instead_of,
                            &ct.raw_sql,
                            ct.write.replaces(),
                        )?;
                        Ok(())
                    },
                )?;
            }
        }
        outputs.push(ExecOutput::Done);
        Ok(FlowSignal::None)
    }


    fn exec_alter_database_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::AlterDatabase {
                name,
                compatibility_level,
                allow_snapshot_isolation,
                read_committed_snapshot,
                change_tracking,
                change_tracking_retention_minutes,
                change_tracking_auto_cleanup,
                encryption,
                collation,
            } => {
                let target_db = if name.eq_ignore_ascii_case("CURRENT") {
                    self.current_db()
                } else {
                    name.clone()
                };
                if let Some(name) = collation {
                    let info = known_collation(name)?;
                    if ["master", "tempdb", "model", "msdb"].iter().any(|db| target_db.same_name(db)) {
                        return Err(SqlError::new(3708, 16, 5, format!(
                            "Cannot alter the database '{target_db}' because it is a system database.")));
                    }
                    self.instance.set_database_collation(&target_db, info)?;
                    if target_db.same_name(&self.current_db()) {
                        self.runtime.write().collation = info;
                        pockettsql_types::collation::DatabaseCollation::change(info);
                        self.fast_stmts.clear();
                    }
                    let _ = self.instance.sync_connection_db_cache(&self.conn);
                }
                if let Some(lvl) = compatibility_level {
                    self.instance.set_database_compat_level(&target_db, *lvl)?;
                    if target_db.same_name(&self.current_db()) {
                        self.runtime.write().compat_level = *lvl;
                    }
                    let _ = self.instance.sync_connection_db_cache(&self.conn);
                }
                if allow_snapshot_isolation.is_some() || read_committed_snapshot.is_some() {
                    self.instance.set_database_snapshot_options(
                        &target_db,
                        *allow_snapshot_isolation,
                        *read_committed_snapshot,
                    )?;
                }
                if let Some(ct_enabled) = change_tracking {
                    if target_db.same_name(&self.current_db()) {
                        pockettsql_catalog::set_database_change_tracking_options(
                            &self.conn,
                            *ct_enabled,
                            *change_tracking_retention_minutes,
                            *change_tracking_auto_cleanup,
                        )?;
                    } else {
                        let helper_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                            target_db.as_str(),
                            &self.runtime.read().login_name,
                        )));
                        let (_, target_conn) = self
                            .instance
                            .open_database_connection(&target_db, helper_rt)?;
                        pockettsql_catalog::set_database_change_tracking_options(
                            &target_conn,
                            *ct_enabled,
                            *change_tracking_retention_minutes,
                            *change_tracking_auto_cleanup,
                        )?;
                    }
                }
                if let Some(enc_on) = encryption {
                    if self.transaction.depth() != 0 {
                        return Err(SqlError::new(226, 16, 6,
                            "ALTER DATABASE statement not allowed within multi-statement transaction."));
                    }
                    let is_curr = target_db.same_name(&self.current_db());
                    let login = self.runtime.read().login_name.clone();
                    let helper = |name: &str| {
                        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(name, &login)));
                        self.instance.open_database_connection(name, rt).map(|(_, c)| c)
                    };
                    let master = if target_db.eq_ignore_ascii_case("master") {
                        None
                    } else {
                        Some(helper("master")?)
                    };
                    if is_curr {
                        pockettsql_catalog::tde::require_database_encryption_key(&self.conn, &target_db)?;
                        if self.instance.is_directory_mode() {
                            // No user statement may run against master if the switch or reopen fails.
                            let detached = rusqlite::Connection::open_in_memory()
                                .map_err(|e| self.map_sqlite_err(e))?;
                            detached.execute_batch("PRAGMA query_only=ON")
                                .map_err(|e| self.map_sqlite_err(e))?;
                            self.release_read_snapshot();
                            self.fast_stmts.clear();
                            self.conn.replace(detached);
                            let change = self.instance.set_live_database_encryption(&target_db, *enc_on);
                            let (_, reopened) = self.instance.open_database_connection(
                                &target_db, Arc::clone(&self.runtime))?;
                            self.conn.replace(reopened);
                            self.attach_scalar_udf_hook();
                            change?;
                        }
                        pockettsql_catalog::tde::set_database_encryption(
                            &self.conn, master.as_ref(), &target_db, *enc_on)?;
                    } else {
                        pockettsql_catalog::tde::require_database_encryption_key(&helper(&target_db)?, &target_db)?;
                        self.instance.set_live_database_encryption(&target_db, *enc_on)?;
                        pockettsql_catalog::tde::set_database_encryption(
                            &helper(&target_db)?, master.as_ref(), &target_db, *enc_on)?;
                    }
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            _ => unreachable!(),
        }
    }

    fn exec_toggle_trigger_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::ToggleTrigger {
                enable,
                triggers,
                scope,
            } => {
                let disabled = !*enable;
                match scope {
                    TriggerScope::Table(tbl) => {
                        let tm = self.resolve_user_table(tbl)?;
                        if let Some(list) = triggers {
                            for t in list {
                                let sch = t.schema_name().unwrap_or(&tm.schema_name);
                                let cnt = set_trigger_disabled(
                                    &self.conn,
                                    sch,
                                    Some(t.table_name()),
                                    Some(tm.object_id),
                                    1,
                                    disabled,
                                )?;
                                if cnt == 0 {
                                    return Err(SqlError::new(
                                        4920,
                                        16,
                                        1,
                                        format!(
                                            "Cannot alter trigger '{}' on table '{}' because it does not exist or you do not have permission.",
                                            t.display(),
                                            tbl.display()
                                        ),
                                    ));
                                }
                            }
                        } else {
                            let _ = set_trigger_disabled(
                                &self.conn,
                                &tm.schema_name,
                                None,
                                Some(tm.object_id),
                                1,
                                disabled,
                            )?;
                        }
                    }
                    TriggerScope::Database => {
                        if let Some(list) = triggers {
                            for t in list {
                                let sch = t.schema_name().unwrap_or("dbo");
                                let cnt = set_trigger_disabled(
                                    &self.conn,
                                    sch,
                                    Some(t.table_name()),
                                    None,
                                    0,
                                    disabled,
                                )?;
                                if cnt == 0 {
                                    return Err(SqlError::new(
                                        15151,
                                        16,
                                        1,
                                        format!(
                                            "Cannot find the object '{}' because it does not exist or you do not have permission.",
                                            t.display()
                                        ),
                                    ));
                                }
                            }
                        } else {
                            let _ =
                                set_trigger_disabled(&self.conn, "dbo", None, None, 0, disabled)?;
                        }
                    }
                    TriggerScope::AllServer => {
                        let cur_db = self.current_db();
                        if cur_db.eq_ignore_ascii_case("master") {
                            if let Some(list) = triggers {
                                for t in list {
                                    let cnt = set_trigger_disabled(
                                        &self.conn,
                                        "dbo",
                                        Some(t.table_name()),
                                        None,
                                        100,
                                        disabled,
                                    )?;
                                    if cnt == 0 {
                                        return Err(SqlError::new(
                                            15151,
                                            16,
                                            1,
                                            format!(
                                                "Cannot find the object '{}' because it does not exist or you do not have permission.",
                                                t.display()
                                            ),
                                        ));
                                    }
                                }
                            } else {
                                let _ = set_trigger_disabled(
                                    &self.conn, "dbo", None, None, 100, disabled,
                                )?;
                            }
                        } else {
                            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                                "master",
                                &self.runtime.read().login_name,
                            )));
                            let (_, mconn) =
                                self.instance.open_database_connection("master", rt)?;
                            if let Some(list) = triggers {
                                for t in list {
                                    let cnt = set_trigger_disabled(
                                        &mconn,
                                        "dbo",
                                        Some(t.table_name()),
                                        None,
                                        100,
                                        disabled,
                                    )?;
                                    if cnt == 0 {
                                        return Err(SqlError::new(
                                            15151,
                                            16,
                                            1,
                                            format!(
                                                "Cannot find the object '{}' because it does not exist or you do not have permission.",
                                                t.display()
                                            ),
                                        ));
                                    }
                                }
                            } else {
                                let _ = set_trigger_disabled(
                                    &mconn, "dbo", None, None, 100, disabled,
                                )?;
                            }
                        }
                    }
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            _ => unreachable!(),
        }
    }

    fn exec_sequence_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::CreateSequence {
                name,
                start_with,
                increment_by,
                min_value,
                max_value,
                cycle,
                cache,
            } => {
                if *increment_by == 0 {
                    return Err(SqlError::new(
                        11700,
                        16,
                        1,
                        format!(
                            "The increment value for sequence object '{}' cannot be zero.",
                            name.table_name()
                        ),
                    ));
                }
                if cache.is_some_and(|c| c <= 0) {
                    return Err(SqlError::new(
                        11706,
                        16,
                        1,
                        format!(
                            "The cache size for sequence object '{}' must be greater than 0.",
                            name.table_name()
                        ),
                    ));
                }
                let schema = name.schema_name().unwrap_or("dbo");
                let min_v = min_value.unwrap_or(i64::MIN);
                let max_v = max_value.unwrap_or(i64::MAX);
                if min_v >= max_v {
                    return Err(SqlError::new(
                        11701,
                        16,
                        1,
                        format!(
                            "The minimum value for sequence object '{}' must be less than its maximum value.",
                            name.table_name()
                        ),
                    ));
                }
                let range = (max_v as i128 - min_v as i128) as u128;
                if (*increment_by as i128).unsigned_abs() > range {
                    return Err(SqlError::new(
                        11701,
                        16,
                        1,
                        "The absolute value of the increment must be less than or equal to the difference between the minimum and maximum value of the sequence object.",
                    ));
                }
                let start = match start_with {
                    Some(s) => *s,
                    None => {
                        if *increment_by > 0 {
                            min_value.unwrap_or_else(|| if 1 <= max_v { 1 } else { min_v })
                        } else {
                            max_value.unwrap_or_else(|| if -1 >= min_v { -1 } else { max_v })
                        }
                    }
                };
                if start < min_v || start > max_v {
                    return Err(SqlError::new(
                        11703,
                        16,
                        1,
                        format!(
                            "The start value for sequence object '{}' must be between the minimum and maximum value of the sequence object.",
                            name.table_name()
                        ),
                    ));
                }
                let state = SequenceState {
                    current: start,
                    increment: *increment_by,
                    min_val: min_v,
                    max_val: max_v,
                    cycle: *cycle,
                    started: false,
                };
                let db = self.current_db();
                self.instance
                    .create_sequence(&db, &self.conn, schema, name.table_name(), state)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropSequence { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let db = self.current_db();
                self.instance.drop_sequence(
                    &db,
                    &self.conn,
                    schema,
                    name.table_name(),
                    *if_exists,
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::AlterSequence {
                name,
                restart_with,
                increment_by,
                min_value,
                max_value,
                cycle,
            } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let seq_name = name.table_name();
                let row: Option<(i64, i64, i64, i64, i64, i64, i64)> = self
                    .conn
                    .query_row(
                        r#"
                        SELECT sq.object_id, sq.current_value, sq.increment_by, sq.min_value, sq.max_value, sq.is_cycling, sq.has_started
                        FROM __sys_sequences sq
                        JOIN __sys_schemas s ON s.schema_id = sq.schema_id
                        WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                          AND sq.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                        LIMIT 1
                        "#,
                        params![schema, seq_name],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                let Some((oid, mut cur_v, mut inc_v, mut min_v, mut max_v, is_cyc, has_started)) = row else {
                    return Err(SqlError::invalid_object(&name.display()));
                };
                let mut started_b = has_started != 0;
                let mut cycle_b = is_cyc != 0;
                if let Some(inc) = increment_by {
                    if *inc == 0 {
                        return Err(SqlError::new(
                            11700,
                            16,
                            1,
                            format!(
                                "The increment value for sequence object '{}' cannot be zero.",
                                name.table_name()
                            ),
                        ));
                    }
                    inc_v = *inc;
                }
                if let Some(min_opt) = min_value {
                    min_v = min_opt.unwrap_or(i64::MIN);
                }
                if let Some(max_opt) = max_value {
                    max_v = max_opt.unwrap_or(i64::MAX);
                }
                if min_v >= max_v {
                    return Err(SqlError::new(
                        11701,
                        16,
                        1,
                        format!(
                            "The minimum value for sequence object '{}' must be less than its maximum value.",
                            name.table_name()
                        ),
                    ));
                }
                let range = (max_v as i128 - min_v as i128) as u128;
                if (inc_v as i128).unsigned_abs() > range {
                    return Err(SqlError::new(
                        11701,
                        16,
                        1,
                        "The absolute value of the increment must be less than or equal to the difference between the minimum and maximum value of the sequence object.",
                    ));
                }
                if let Some(c) = cycle {
                    cycle_b = *c;
                }
                if let Some(rw_opt) = restart_with {
                    cur_v = rw_opt.unwrap_or(min_v);
                    started_b = false;
                }
                self.conn
                    .execute(
                        "UPDATE __sys_sequences SET current_value = ?1, increment_by = ?2, min_value = ?3, max_value = ?4, is_cycling = ?5, has_started = ?6 WHERE object_id = ?7",
                        params![cur_v, inc_v, min_v, max_v, i32::from(cycle_b), i32::from(started_b), oid],
                    )
                    .map_err(|e| self.map_sqlite_err(e))?;
                let db = self.current_db();
                self.instance.update_sequence_cache(
                    &db,
                    schema,
                    seq_name,
                    Some(SequenceState {
                        current: cur_v,
                        increment: inc_v,
                        min_val: min_v,
                        max_val: max_v,
                        cycle: cycle_b,
                        started: started_b,
                    }),
                );
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            _ => unreachable!(),
        }
    }

    fn exec_alter_schema_transfer_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::AlterSchemaTransfer {
                target_schema,
                object,
            } => {
                let target_sid: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT schema_id FROM __sys_schemas WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                        params![target_schema],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                let Some(target_sid) = target_sid else {
                    return Err(SqlError::new(
                        15151,
                        16,
                        1,
                        format!(
                            "Cannot find the object '{target_schema}', because it does not exist or you do not have permission."
                        ),
                    ));
                };
                let src_schema = object.schema_name().unwrap_or("dbo");
                let obj_name = object.table_name();
                if let Some(tm) = find_table(&self.conn, src_schema, obj_name)? {
                    if !src_schema.same_name(target_schema)
                        && find_table(&self.conn, target_schema, obj_name)?.is_some()
                    {
                        return Err(SqlError::object_already_exists(&format!(
                            "{target_schema}.{obj_name}"
                        )));
                    }
                    self.conn
                        .execute(
                            "UPDATE __sys_tables SET schema_id = ?1 WHERE object_id = ?2",
                            params![target_sid, tm.object_id],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                } else if let Some(mm) = find_module(&self.conn, src_schema, obj_name, None)? {
                    if self.definition_calling(src_schema, obj_name)?.is_some() {
                        return Err(SqlError::new(15348, 16, 1, "Cannot transfer a schemabound object."));
                    }
                    if !src_schema.same_name(target_schema)
                        && find_module(&self.conn, target_schema, obj_name, None)?.is_some()
                    {
                        return Err(SqlError::object_already_exists(&format!(
                            "{target_schema}.{obj_name}"
                        )));
                    }
                    self.conn
                        .execute(
                            "UPDATE __sys_modules SET schema_id = ?1 WHERE object_id = ?2",
                            params![target_sid, mm.object_id],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                } else {
                    let seq_row: Option<(i64, i64, i64, i64, i64, i64, i64)> = self
                        .conn
                        .query_row(
                            r#"
                            SELECT sq.object_id, sq.current_value, sq.increment_by, sq.min_value, sq.max_value, sq.is_cycling, sq.has_started
                            FROM __sys_sequences sq
                            JOIN __sys_schemas s ON s.schema_id = sq.schema_id
                            WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                              AND sq.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                            LIMIT 1
                            "#,
                            params![src_schema, obj_name],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
                        )
                        .optional()
                        .map_err(|e| self.map_sqlite_err(e))?;
                    let Some((oid, cur_v, inc_v, min_v, max_v, is_cyc, has_st)) = seq_row else {
                        return Err(SqlError::new(15151, 16, 1, format!(
                            "Cannot find the object '{obj_name}', because it does not exist or you do not have permission.")));
                    };
                    self.conn
                        .execute(
                            "UPDATE __sys_sequences SET schema_id = ?1 WHERE object_id = ?2",
                            params![target_sid, oid],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                    let db = self.current_db();
                    self.instance
                        .update_sequence_cache(&db, src_schema, obj_name, None);
                    self.instance.update_sequence_cache(
                        &db,
                        target_schema,
                        obj_name,
                        Some(SequenceState {
                            current: cur_v,
                            increment: inc_v,
                            min_val: min_v,
                            max_val: max_v,
                            cycle: is_cyc != 0,
                            started: has_st != 0,
                        }),
                    );
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            _ => unreachable!(),
        }
    }

    fn find_cursor(&mut self, name: &str, is_global: bool, is_var: bool) -> Result<&mut CursorState, SqlError> {
        let key = name.name_key();
        if is_var {
            return self.cursor_vars.get_mut(&key)
                .ok_or_else(|| SqlError::undeclared_variable(&format!("@{name}")))?
                .as_mut()
                .ok_or_else(|| SqlError::new(16950, 16, 2, format!(
                    "The variable '@{name}' does not currently have a cursor allocated to it.")));
        }
        let local = if is_global { None } else { self.cursors.get_mut(&key) };
        match local {
            Some(cursor) => Ok(cursor),
            None => self.global_cursors.get_mut(&key).ok_or_else(|| SqlError::new(
                16916, 16, 1, format!("A cursor with the name '{name}' does not exist."))),
        }
    }

    fn exec_cursor_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::DeclareCursor {
                name,
                is_global,
                scrollable,
                query,
            } => {
                let scope = if *is_global { &self.global_cursors } else { &self.cursors };
                if scope.contains_key(&name.name_key()) {
                    return Err(SqlError::new(16915, 16, 1, format!("A cursor with the name '{name}' already exists.")));
                }
                // DECLARE resolves names, but the rows wait for OPEN.
                if let Err(error) = bind_select(query, &self.conn, self)
                    && matches!(error.number, 207 | 208 | 209 | 4104 | 4121)
                {
                    return Err(error);
                }
                let state = CursorState {
                    query: query.clone(),
                    columns: Vec::new(),
                    rows: Vec::new(),
                    pos: -1,
                    is_open: false,
                    scrollable: *scrollable,
                };
                if *is_global {
                    self.global_cursors.insert(name.name_key(), state);
                } else {
                    self.cursors.insert(name.name_key(), state);
                }
                self.sync_cursor_status();
                Ok(FlowSignal::None)
            }
            Stmt::DeclareCursorVar(var) => {
                self.cursor_vars.insert(var.name_key(), None);
                self.sync_cursor_status();
                Ok(FlowSignal::None)
            }
            Stmt::SetCursorVar {
                var,
                scrollable,
                query,
                ..
            } => {
                let key = var.name_key();
                if !self.cursor_vars.contains_key(&key) {
                    return Err(SqlError::undeclared_variable(&format!("@{var}")));
                }
                self.cursor_vars.insert(
                    key,
                    Some(CursorState {
                        query: query.clone(),
                        columns: Vec::new(),
                        rows: Vec::new(),
                        pos: -1,
                        is_open: false,
                        scrollable: *scrollable,
                    }),
                );
                self.sync_cursor_status();
                Ok(FlowSignal::None)
            }
            Stmt::OpenCursor {
                name,
                is_global,
                is_var,
            } => {
                let cursor = self.find_cursor(name, *is_global, *is_var)?;
                if cursor.is_open {
                    return Err(SqlError::new(16905, 16, 1, "The cursor is already open."));
                }
                let query = cursor.query.clone();
                let (sel_rewritten, mstvf_temps) = self.materialize_mstvfs_in_select(&query)?;
                let eff_query = sel_rewritten.as_ref().unwrap_or(&query);
                let bound = bind_select(eff_query, &self.conn, self);
                let rs_res = bound.and_then(|b| self.run_bound_query(&b));
                self.drop_mstvf_temps(&mstvf_temps);
                let rs = rs_res?;
                let row_cnt = rs.rows.len() as i32;
                let cursor = self.find_cursor(name, *is_global, *is_var)?;
                cursor.columns = rs.columns;
                cursor.rows = rs.rows;
                cursor.pos = -1;
                cursor.is_open = true;
                self.last_cursor_rows = row_cnt;
                self.runtime.write().cursor_rows = row_cnt as i64;
                self.sync_cursor_status();
                Ok(FlowSignal::None)
            }
            Stmt::FetchCursor {
                orientation,
                name,
                is_global,
                is_var,
                into_vars,
            } => {
                let offset_val: Option<isize> = match orientation {
                    FetchOrientation::Absolute(e) | FetchOrientation::Relative(e) => {
                        Some(self.eval_expr_typed(e, Some(&SqlType::BigInt))?.as_i64()?.unwrap_or(0) as isize)
                    }
                    _ => None,
                };
                let (row_opt, cols_meta) = {
                    let c = self.find_cursor(name, *is_global, *is_var)?;
                    if !c.is_open {
                        self.fetch_status = -1;
                        return Err(SqlError::new(16917, 16, 2, "Cursor is not open."));
                    }
                    if !into_vars.is_empty() && into_vars.len() != c.columns.len() {
                        self.fetch_status = -1;
                        return Err(SqlError::new(16924, 16, 1,
                            "Cursorfetch: The number of variables declared in the INTO list must match that of selected columns."));
                    }
                    if !c.scrollable && !matches!(orientation, FetchOrientation::Next) {
                        return Err(SqlError::new(
                            16911,
                            16,
                            1,
                            format!("fetch: The fetch type {} cannot be used with forward only cursors.", match orientation {
                                FetchOrientation::Next => "next",
                                FetchOrientation::Prior => "prior",
                                FetchOrientation::First => "first",
                                FetchOrientation::Last => "last",
                                FetchOrientation::Absolute(_) => "absolute",
                                FetchOrientation::Relative(_) => "relative",
                            }),
                        ));
                    }
                    let len = c.rows.len() as isize;
                    match orientation {
                        FetchOrientation::Next => c.pos += 1,
                        FetchOrientation::Prior => c.pos -= 1,
                        FetchOrientation::First => c.pos = 0,
                        FetchOrientation::Last => c.pos = len - 1,
                        FetchOrientation::Absolute(_) => {
                            let n = offset_val.unwrap_or(0);
                            c.pos = if n > 0 {
                                n - 1
                            } else if n < 0 {
                                len + n
                            } else {
                                -1
                            };
                        }
                        FetchOrientation::Relative(_) => {
                            c.pos += offset_val.unwrap_or(0);
                        }
                    }
                    if len == 0 || c.pos < 0 || c.pos >= len {
                        c.pos = if c.pos < 0 { -1 } else { len };
                        (None, c.columns.clone())
                    } else {
                        (Some(c.rows[c.pos as usize].clone()), c.columns.clone())
                    }
                };
                if let Some(row) = row_opt {
                    if into_vars.is_empty() {
                        outputs.push(ExecOutput::ResultSet(ResultSet {
                            columns: cols_meta,
                            rows: vec![row],
                        }));
                    } else {
                        for (var_name, val) in into_vars.iter().zip(row) {
                            let vkey = var_name.name_key();
                            if let Some((ty, _)) = self.vars.get(&vkey).cloned() {
                                let coerced = coerce_value(val, &ty)?;
                                self.vars.insert(vkey, (ty, coerced));
                            }
                        }
                    }
                    self.fetch_status = 0;
                } else {
                    self.fetch_status = -1;
                }
                Ok(FlowSignal::None)
            }
            Stmt::CloseCursor {
                name,
                is_global,
                is_var,
            } => {
                let cursor = self.find_cursor(name, *is_global, *is_var)?;
                if !cursor.is_open {
                    return Err(SqlError::new(16917, 16, 1, "Cursor is not open."));
                }
                cursor.is_open = false;
                cursor.rows.clear();
                cursor.pos = -1;
                self.last_cursor_rows = 0;
                self.runtime.write().cursor_rows = 0;
                self.sync_cursor_status();
                Ok(FlowSignal::None)
            }
            Stmt::DeallocateCursor {
                name,
                is_global,
                is_var,
            } => {
                self.find_cursor(name, *is_global, *is_var)?;
                let key = name.name_key();
                if *is_var {
                    if let Some(slot) = self.cursor_vars.get_mut(&key) {
                        *slot = None;
                    }
                } else if *is_global || self.cursors.remove(&key).is_none() {
                    self.global_cursors.remove(&key);
                }
                self.last_cursor_rows = 0;
                self.runtime.write().cursor_rows = 0;
                self.sync_cursor_status();
                Ok(FlowSignal::None)
            }

            _ => unreachable!(),
        }
    }

}

/// Whether the statement had started when it failed.
fn failed_at_run_time(error: &SqlError) -> bool {
    use pockettsql_types::error::ErrorOrigin;
    matches!(error.origin, ErrorOrigin::RaiseError | ErrorOrigin::Throw | ErrorOrigin::Projection)
        || matches!(error.number, 220 | 229 | 232 | 241 | 242 | 244 | 245 | 248 | 296 | 512 | 515 | 517 | 535
            | 544 | 545 | 550 | 2601 | 2627 | 2628 | 8114 | 8115 | 8134 | 8152 | 8169)
        || (error.origin == ErrorOrigin::Dml && error.number == 547)
}

fn known_collation(name: &str) -> Result<&'static pockettsql_types::CollationInfo, SqlError> {
    pockettsql_types::CollationInfo::find(name).ok_or_else(|| SqlError::new(448, 16, 3, format!("Invalid collation '{name}'.")))
}

/// tempdb has the collation of the server, not the one of the database.
pub(super) fn keep_server_collation<'a>(columns: impl IntoIterator<Item = &'a mut ColumnDef>) {
    if pockettsql_types::collation::other_database_collation().is_some() {
        for column in columns {
            column.collation.get_or_insert_with(|| pockettsql_types::DEFAULT_COLLATION.to_owned());
        }
    }
}

/// Temporary tables ignore foreign keys. Remove them and report their names.
pub(super) fn skip_foreign_keys(
    table: &ObjectName, columns: &mut [&mut ColumnDef], constraints: Option<&mut Vec<TableConstraint>>,
    outputs: &mut Vec<ExecOutput>,
) -> Result<(), SqlError> {
    let table = table.table_name();
    let mut names = Vec::new();
    for column in columns {
        if let Some(reference) = column.references.take() {
            if reference.repeated {
                return Err(SqlError::new(8148, 16, 0, format!(
                    "More than one column FOREIGN KEY constraint specified for column '{}', table '{table}'.", column.name)));
            }
            names.push(column.fk_constraint_name.take());
        }
    }
    if let Some(constraints) = constraints {
        constraints.retain(|constraint| {
            let TableConstraint::ForeignKey { name, .. } = constraint else { return true };
            names.push(name.clone());
            false
        });
    }
    outputs.extend(names.into_iter().map(|name| ExecOutput::info(1756, 0, 0, format!(
        "Skipping FOREIGN KEY constraint '{}' definition for temporary table. FOREIGN KEY constraints are not enforced on local or global temporary tables.",
        name.as_deref().unwrap_or(table)))));
    Ok(())
}

/// The result columns of a view, with the names of its column list.
pub(crate) fn view_columns(view: &pockettsql_parser::CreateViewStmt, mut columns: Vec<pockettsql_types::ColumnMeta>) -> Vec<pockettsql_types::ColumnMeta> {
    for (column, name) in columns.iter_mut().zip(&view.columns) {
        column.name.clone_from(name);
    }
    columns
}
