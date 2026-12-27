use super::row_locks::WrittenRows;
use pockettsql_binder::binder::{module_query, module_statement};
use pockettsql_catalog::storage_wait::StorageWait;
use pockettsql_types::collation::Name;
use pockettsql_parser::CreateTriggerStmt;
use super::dml_triggers::is_fk_drop_error;
use super::execution_context::save_module_principal;
use super::format_mstvf::*;
use super::helpers::*;
use super::row_writes::{WriteTarget, sole_delete, sole_update};
use super::*;
use pockettsql_binder::binder::updated_columns;

/// Whether the statements that EXEC runs decide on @@ERROR. A system
/// procedure without statements of its own succeeds as one statement.
pub(super) fn runs_statements(call: &pockettsql_parser::ExecStmt) -> bool {
    let name = call.proc_name.table_name().name_key();
    name == "sp_executesql" || !(name.starts_with("sp_") || name.starts_with("xp_"))
}

/// Whether the definition in the statement does not compile. In the batch of
/// the client that ends the transaction too, but not in a text or a module.
/// A module that does not compile leaves the transaction alone.
fn defines_wrongly(stmt: &Stmt, error: &SqlError) -> bool {
    if matches!(stmt, Stmt::CreateProcedure(_) | Stmt::CreateFunction(_) | Stmt::CreateTrigger(_) | Stmt::CreateView(_)) {
        return false;
    }
    let in_a_change = matches!(error.number, 207 | 1909 | 8111);
    if matches!(stmt, Stmt::AlterTable { .. }) {
        return in_a_change;
    }
    stmt_is_ddl_like(stmt) && (in_a_change || matches!(error.number, 1038 | 1919 | 2705 | 2715 | 2724 | 2749 | 8147 | 8148 | 8168))
}

/// Whether @@ERROR after the statement is the one of its last inner statement.
fn runs_a_module(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Exec(call) => runs_statements(call),
        Stmt::Insert(insert) => matches!(&insert.source, pockettsql_parser::InsertSource::Exec(call) if runs_statements(call)),
        _ => false,
    }
}

/// Whether system procedures report this error with RAISERROR.
pub(super) fn raised_by_procedure(number: i32) -> bool {
    (15000..16000).contains(&number) || (22900..23000).contains(&number)
}

/// How often a statement outside of a transaction runs again after a deadlock.
const DEADLOCKS: u64 = 100;

/// Nested statements wait on their own. Repeating a compound statement or a
/// procedure would run its completed statements twice. Database operations
/// span several files and retry their catalog steps.
fn repeatable(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Select(_) | Stmt::SelectAssign(_) | Stmt::SetVar { .. }
            | Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_) | Stmt::Merge(_)
            | Stmt::TruncateTable { .. })
        || (stmt_is_ddl_like(stmt)
            && !matches!(stmt, Stmt::CreateDatabase { .. } | Stmt::DropDatabase { .. }
                | Stmt::AlterDatabase { .. } | Stmt::RestoreDatabase { .. } | Stmt::RestoreLog { .. }))
}

/// The command that the management views show, or `None` for a statement
/// that only holds others.
fn command_name(stmt: &Stmt) -> Option<&'static str> {
    Some(match stmt {
        Stmt::Select(_) | Stmt::SelectAssign(_) => "SELECT",
        Stmt::Insert(_) => "INSERT",
        Stmt::Update(_) => "UPDATE",
        Stmt::Delete(_) => "DELETE",
        Stmt::Merge(_) => "MERGE",
        Stmt::CreateTable(_) => "CREATE TABLE",
        Stmt::AlterTable(_) => "ALTER TABLE",
        Stmt::DropTable { .. } | Stmt::DropTables { .. } => "DROP TABLE",
        Stmt::TruncateTable { .. } => "TRUNCATE TABLE",
        Stmt::CreateIndex(_) => "CREATE INDEX",
        Stmt::AlterIndex { .. } => "ALTER INDEX",
        Stmt::DropIndex { .. } => "DROP INDEX",
        Stmt::BulkInsert { .. } | Stmt::InsertBulk { .. } => "BULK INSERT",
        Stmt::WaitForDelay(_) | Stmt::WaitForTime(_) => "WAITFOR",
        Stmt::Exec(_) => "EXECUTE",
        _ => return None,
    })
}

/// Convert an evaluated `SqlValue` into an AST literal `Expr` for cross-database
/// `INSERT ... SELECT` row handoff inside a multi-DB transaction.
fn sql_value_to_expr(val: SqlValue) -> Expr {
    let signed_int = |v: i64| -> Expr {
        if v < 0 {
            Expr::Unary {
                op: pockettsql_parser::UnaryOp::Minus,
                expr: Box::new(Expr::Int(v.unsigned_abs().to_string())),
            }
        } else {
            Expr::Int(v.to_string())
        }
    };
    match val {
        SqlValue::Null => Expr::Null,
        SqlValue::Bit(b) => Expr::Int(if b { "1" } else { "0" }.into()),
        SqlValue::TinyInt(v) => Expr::Int(v.to_string()),
        SqlValue::SmallInt(v) => signed_int(i64::from(v)),
        SqlValue::Int(v) => signed_int(i64::from(v)),
        SqlValue::BigInt(v) => signed_int(v),
        SqlValue::Real(f) => {
            if f.is_finite() {
                let abs = f64::from(f).abs();
                let lit = Expr::Float(format!("{abs:e}"));
                if f.is_sign_negative() {
                    Expr::Unary { op: pockettsql_parser::UnaryOp::Minus, expr: Box::new(lit) }
                } else {
                    lit
                }
            } else {
                Expr::Null
            }
        }
        SqlValue::Float(f) => {
            if f.is_finite() {
                let lit = Expr::Float(format!("{:e}", f.abs()));
                if f.is_sign_negative() {
                    Expr::Unary { op: pockettsql_parser::UnaryOp::Minus, expr: Box::new(lit) }
                } else {
                    lit
                }
            } else {
                Expr::Null
            }
        }
        SqlValue::Decimal(d) => {
            let s = d.to_string();
            if let Some(rest) = s.strip_prefix('-') {
                Expr::Unary { op: pockettsql_parser::UnaryOp::Minus, expr: Box::new(Expr::Float(rest.to_owned())) }
            } else {
                Expr::Float(s)
            }
        }
        SqlValue::String(s) => Expr::String { value: s, is_unicode: true },
        SqlValue::Binary(b) => Expr::Binary(b),
        other => Expr::String { value: other.to_display_string(), is_unicode: true },
    }
}

/// A table variable is not part of a transaction.
fn writes_table(stmt: &Stmt) -> bool {
    use pockettsql_binder::binder::named_target;
    let target = match stmt {
        Stmt::Insert(ins) => Some(&ins.table),
        Stmt::Update(upd) => Some(named_target(&upd.target, &upd.from, &upd.ctes).ok().flatten().unwrap_or(&upd.target)),
        Stmt::Delete(del) => Some(named_target(&del.target, &del.from, &del.ctes).ok().flatten().unwrap_or(&del.target)),
        Stmt::Merge(merge) => Some(&merge.target),
        Stmt::Select(select) => select.body.into_target(),
        _ => None,
    };
    target.is_some_and(|name| !name.table_name().starts_with('@'))
}

/// Whether INSERT, UPDATE or DELETE writes only to a table variable.
fn writes_table_variable(stmt: &Stmt) -> bool {
    let variable = |name: &ObjectName| name.table_name().starts_with('@');
    let (target, output) = match stmt {
        Stmt::Insert(ins) if !matches!(ins.source, pockettsql_parser::InsertSource::Exec(_)) => (variable(&ins.table), &ins.output),
        Stmt::Update(upd) => (helpers::fn_dml_target_is_table_var(&upd.target, &upd.from), &upd.output),
        Stmt::Delete(del) => (helpers::fn_dml_target_is_table_var(&del.target, &del.from), &del.output),
        _ => return false,
    };
    target && output.as_ref().and_then(|output| output.into_table.as_ref()).is_none_or(|(table, _)| variable(table))
}

impl Session {
    /// T-SQL variables have batch/routine scope, not block scope: a `DECLARE @x`
    /// inside an unexecuted `IF`/`ELSE`/`WHILE`/`TRY` branch still defines `@x`
    /// with value `NULL` across the batch/module (without overwriting parameters).
    pub(super) fn hoist_declares(&mut self, stmts: &[Stmt]) {
        for s in stmts {
            match s {
                Stmt::Declare(decls) => {
                    let user_sch = self.cold().user_schema.as_ref().map(|(s, _)| Arc::clone(s));
                    for d in decls {
                        if let Some(tt_obj) = &d.table_type {
                            let resolved = if tt_obj.parts.len() == 1
                                && let Some(sch) = user_sch.as_deref()
                                && !sch.eq_ignore_ascii_case("dbo")
                            {
                                let qual = ObjectName::from(vec![sch.to_owned(), tt_obj.table_name().to_owned()]);
                                resolve_alias_obj_on_conn(&self.conn, &qual).ok().flatten()
                                    .or_else(|| resolve_alias_obj_on_conn(&self.conn, tt_obj).ok().flatten())
                            } else {
                                resolve_alias_obj_on_conn(&self.conn, tt_obj).ok().flatten()
                            };
                            if let Some(base_ty) = resolved {
                                self.cold_mut().vars
                                    .entry(d.name.name_key())
                                    .or_insert_with(|| (base_ty, SqlValue::Null));
                            }
                        } else {
                            let base_ty = resolve_sql_type_alias(&self.conn, &d.sql_type)
                                .map(|(t, _)| t)
                                .unwrap_or_else(|_| d.sql_type.clone());
                            self.cold_mut().vars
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
        self.last_error = self.cold_mut().raised_number.take().unwrap_or_else(|| error.last_number());
        if !error.left_scope {
            self.cold_mut().worst_severity = self.cold().worst_severity.max(error.severity);
        }
        if failed_at_run_time(error)
            || (error.number != 266 && super::transaction::failure::is_statement_terminating_error(error.number, false))
        {
            self.rowcount = 0;
        }
    }

    /// The innermost statement that fails gives the error its line.
    fn locate_error(&self, error: &mut SqlError, stmt: &Stmt, line: Option<i32>, single_stmt: bool) {
        self.mark_wrong_kind(error);
        self.adapt_to_version(error);
        let module = |name: &ObjectName| Some(Arc::from(name.table_name()));
        match stmt {
            // Binding the arguments happens before the first line.
            Stmt::Exec(call) if error.origin == pockettsql_types::error::ErrorOrigin::ParameterBinding =>
                error.locate(0, Some(&call.proc_name.display().into())),
            // A single-statement dynamic FETCH whose cursor does not exist reports line 0 on SQL Server.
            Stmt::FetchCursor { .. } if error.number == 16916 && self.cold().nestlevel > 0 && self.cold().module_name.is_none() && single_stmt =>
                error.locate(0, None),
            _ => {
                let Some(line) = line else { return };
                if matches!(stmt, Stmt::CreateView(_)) && error.trailing_info.as_ref().is_some_and(|next| next.number == 4413) {
                    error.trailing_info = None;
                }
                let created = match stmt {
                    Stmt::CreateProcedure(stmt) => module(&stmt.name),
                    Stmt::CreateFunction(stmt) => module(&stmt.name),
                    Stmt::CreateTrigger(stmt) => module(&stmt.name),
                    Stmt::CreateView(stmt) => module(&stmt.name),
                    _ => None,
                };
                error.locate(line, created.as_ref().or(self.cold().module_name.as_ref()));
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
        let enter_froid = !self.cold().froid_in_scope;
        let froid_emitted = if enter_froid {
            self.cold_mut().froid_in_scope = true;
            match self.run_froid_prepass(stmts, outputs) {
                Ok(emitted) => emitted,
                Err(e) => {
                    self.cold_mut().froid_in_scope = false;
                    return Err(e);
                }
            }
        } else {
            false
        };
        let res = self.exec_stmt_list_inner(stmts, outputs, progress, sources, froid_emitted);
        if enter_froid {
            self.cold_mut().froid_in_scope = false;
        }
        res
    }

    fn exec_stmt_list_inner(
        &mut self,
        stmts: &pockettsql_parser::StmtList,
        outputs: &mut Vec<ExecOutput>,
        progress: &mut usize,
        sources: Option<&[String]>,
        froid_emitted: bool,
    ) -> Result<FlowSignal, SqlError> {
        // Consume once at the outer list, never inside a trigger. RPC
        // parameter declarations must run before the captured registers.
        let inputs = self.cold_mut().replay_inputs.take();
        let mut pc = match self.cold_mut().entering.take() {
            Some(label) => label_place(stmts, &label).inspect(|_| self.cold_mut().entering = Some(label)).unwrap_or_default(),
            None => 0,
        };
        while pc < stmts.len() {
            if pc + 1 == stmts.len() && let Some(inputs) = inputs {
                inputs.restore(self);
            }
            let cur_stmt = &stmts[pc];
            if matches!(cur_stmt, Stmt::Label(_)) {
                self.cold_mut().entering = None;
            }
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
            if froid_emitted
                && pc == 0
                && outcome.is_ok()
                && matches!(cur_stmt, Stmt::Select(_))
                && matches!(outputs.last(), Some(ExecOutput::RowCount { is_select: true, .. }))
            {
                outputs.pop();
            }
            let single_stmt = stmts.len() == 1;
            for output in outputs.iter_mut().skip(first_output) {
                match output {
                    ExecOutput::Error(error) => self.locate_error(error, cur_stmt, stmts.line(pc), single_stmt),
                    ExecOutput::Message(message) => self.locate_error(message, cur_stmt, stmts.line(pc), single_stmt),
                    _ => {}
                }
            }
            let sig = match outcome {
                Ok(s) => s,
                Err(e) => {
                    let mut e = self.place_unknown_type(cur_stmt, self.every_unknown_type(cur_stmt, e));
                    if matches!(cur_stmt, Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_) | Stmt::Merge(_)) {
                        e = self.in_written_view(cur_stmt, pockettsql_types::hierarchy::in_write(e));
                    }
                    // The batch ends before the server tells which view it could not use.
                    if *e.xact_abort.get_or_insert(self.xact_abort) && e.trailing_info.as_ref().is_some_and(|next| next.number == 4413) {
                        e.trailing_info = None;
                    }
                    self.locate_error(&mut e, cur_stmt, stmts.line(pc), single_stmt);
                    self.shared.metrics.record_error(e.number);
                    let is_dml = matches!(
                        cur_stmt,
                        Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_) | Stmt::Merge(_)
                    ) || matches!(cur_stmt, Stmt::Select(select) if select.body.into_target().is_some());
                    let failure = self.statement_failure(&e, is_dml).in_trigger(self.cold().trigger_depth > 0, &e);
                    let e = failure.diagnostic(e);
                    self.record_statement_error(&e);
                    // TRY hides the error, but not the end of the statement.
                    if is_dml && self.cold().try_depth > 0 && !self.nocount && (matches!(e.number, 217 | 547 | 3906 | 3930) || (e.number == 2714 && e.state == 6) || failed_at_run_time(&e))
                    {
                        outputs.push(ExecOutput::RowCount { count: 0, is_select: false });
                    } else if self.cold().try_depth > 0 && !self.nocount && matches!(cur_stmt, Stmt::Select(_))
                        && outputs.len() > first_output && matches!(outputs.last(), Some(ExecOutput::ResultSet(_)))
                    {
                        outputs.push(ExecOutput::RowCount { count: 0, is_select: true });
                    } else if self.cold().try_depth > 0 && matches!(outputs.last(), Some(ExecOutput::Unfinished(_))) {
                        outputs.push(ExecOutput::Uncounted);
                    }
                    let ends_scope = matches!(cur_stmt, Stmt::Exec(_)) && self.ends_scope_only(&e);
                    if self.may_continue_after(failure) || ends_scope {
                        if ends_scope {
                            self.rowcount = 0;
                        }
                        // A system procedure goes on after its own error, and its RETURN sets both.
                        if matches!(cur_stmt, Stmt::Exec(call) if !runs_statements(call)) && raised_by_procedure(e.number) {
                            self.last_error = 0;
                            self.rowcount = 1;
                        }
                        outputs.push(ExecOutput::Error(e));
                        pc += 1;
                        continue;
                    }
                    self.cold_mut().wrong_definition |= self.cold().nestlevel == 0 && self.cold().trigger_depth == 0 && defines_wrongly(cur_stmt, &e);
                    if self.cold().try_depth == 0 && std::mem::take(&mut self.cold_mut().wrong_definition) {
                        self.apply_uncaught_failure(failure.with_rollback())?;
                    } else {
                        self.apply_uncaught_failure(failure)?;
                    }
                    *progress += pc;
                    return Err(e);
                }
            };
            self.count_after_statement(cur_stmt);
            if matches!(cur_stmt, Stmt::Declare(variables) if variables.iter().any(|v| v.init.is_some())) {
                self.last_error = 0;
            }
            if !matches!(
                cur_stmt,
                Stmt::Declare(_)
                    | Stmt::DeclareTable { .. }
                    | Stmt::NoOp
                    | Stmt::Label(_)
                    | Stmt::Goto(_)
                    | Stmt::If { .. }
                    | Stmt::While { .. }
                    | Stmt::BeginEnd(_)
                    | Stmt::Return(None)
                    | Stmt::RaisError { set_error: true, .. }
            ) && !runs_a_module(cur_stmt) {
                // An error in a trigger that goes on is the one of the statement.
                self.last_error = std::mem::take(&mut self.cold_mut().trigger_error);
            }
            match sig {
                FlowSignal::None => {
                    pc += 1;
                }
                FlowSignal::Goto(target) => {
                    if let Some(pos) = label_place(stmts, &target) {
                        if self.cancel_flag.load(Ordering::Relaxed) {
                            return Err(SqlError::cancelled());
                        }
                        self.cold_mut().entering = Some(target);
                        pc = pos;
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
            Stmt::FetchCursor { .. } => i32::from(self.cold().fetch_status != -1),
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

    pub(super) fn default_schema_of_user(&self) -> Result<Option<(Arc<str>, bool)>, SqlError> {
        let Some(user) = self.cold().user_stack.last() else { return Ok(None) };
        self.conn.prepare_cached(
            "SELECT p.default_schema_name, EXISTS(SELECT 1 FROM main.__sys_schemas s WHERE s.name = p.default_schema_name)
             FROM main.__sys_principals p WHERE p.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                AND p.default_schema_name <> 'dbo' COLLATE SQL_Latin1_General_CP1_CI_AS",
        ).and_then(|mut stmt| stmt.query_row([user], |row| Ok((row.get::<_, String>(0)?.into(), row.get(1)?))).optional())
            .map_err(|e| self.map_sqlite_err(e))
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
        pockettsql_types::stack::check()?;
        if !self.cold().user_stack.is_empty() || self.cold().user_schema.is_some() {
            self.cold_mut().user_schema = self.default_schema_of_user()?;
        }
        let own = match &self.cold().user_schema {
            Some((schema, exists)) if self.cold().module_schema.is_none() =>
                Some(pockettsql_binder::binder::user_statement(stmt, schema, *exists, &self.conn, self)?),
            _ => module_statement(stmt, self.cold().module_schema.as_deref(), &self.conn, self),
        };
        let stmt = own.as_ref().unwrap_or(stmt);
        let result = match self.home_of(stmt)? {
            Some(database) => self.exec_in_database(&database, stmt, outputs),
            None => self.exec_stmt_or_wait(stmt, outputs),
        };
        if !self.transaction.storage_active()
            && self.conn.is_autocommit()
            && self.has_attached_dbs()
        {
            let should_detach = self.transaction.depth() > 0
                || self.attached_dbs.borrow().as_deref().is_some_and(|m| {
                    m.keys().any(|db| {
                        self.instance
                            .database_options
                            .get(db, "user_access")
                            .is_some_and(|v| v != "0")
                    })
                });
            if should_detach {
                let _ = self.detach_databases();
            }
        }
        if self.transaction.depth() == 0 && self.conn.is_autocommit() {
            self.flush_late_captures()?;
        }
        if self.transaction.depth() == 0 && self.instance.has_unsaved_sequences() {
            self.release_read_snapshot();
            self.instance.save_sequences(&self.current_db(), &self.conn);
        }
        result
    }

    /// Resolve a 3-part (or synonym-expanded) name that targets another existing database
    /// without needing `ATTACH DATABASE` (safe inside active SQLite transactions).
    fn resolve_other_db(&self, name: &ObjectName) -> Result<Option<String>, SqlError> {
        let resolved = if name.parts.len() < 3 && !name.table_name().starts_with(['#', '@']) {
            self.resolve_synonym_obj(name)?
        } else {
            None
        };
        let eff = resolved.as_ref().unwrap_or(name);
        if eff.parts.len() != 3 || eff.table_name().starts_with(['#', '@']) {
            return Ok(None);
        }
        let Some(db) = eff.db_name().filter(|db| !db.is_empty() && !db.same_name(&self.current_db_cached)) else {
            return Ok(None);
        };
        self.instance.resolve_database_name(db)
    }

    /// True if any table referenced by `reads` lives in a database other than `current_db`.
    fn reads_other_db(&self, reads: &pockettsql_parser::Reads<'_>) -> bool {
        reads.scopes.iter().flat_map(|s| &s.tables).any(|t| {
            let tbl = t.name.table_name();
            !tbl.starts_with(['#', '@'])
                && t.name.db_name().is_some_and(|db| !db.is_empty() && !db.same_name(&self.current_db_cached))
        })
    }

    /// Database-scoped impersonation (`EXECUTE AS USER` / application role) cannot
    /// cross into another database without server-level trust (SQL Server error 916).
    pub(super) fn require_cross_db_access(&self, target_db: &str) -> Result<(), SqlError> {
        if !self.cold().user_stack.is_empty() || self.cold().app_role_cookie.is_some() {
            return Err(SqlError::new(
                916,
                14,
                2,
                format!(
                    "The server principal \"{}\" is not able to access the database \"{target_db}\" under the current security context.",
                    self.current_user_name()
                ),
            ));
        }
        Ok(())
    }

    /// True if any table referenced by `reads` lives in the current database or in session `temp`.
    fn reads_local_or_temp(&self, reads: &pockettsql_parser::Reads<'_>) -> bool {
        reads.scopes.iter().flat_map(|s| &s.tables).any(|t| {
            let tbl = t.name.table_name();
            if tbl.starts_with('#') {
                return !tbl.starts_with("##");
            }
            if tbl.starts_with('@') {
                return false;
            }
            t.name.db_name().is_none_or(|db| db.is_empty() || db.same_name(&self.current_db_cached))
        })
    }

    /// Inside a transaction, route reads that touch ONLY a single other database
    /// to that database's connection. This observes uncommitted DDL/rows when that
    /// database is already enlisted, and avoids `ATTACH DATABASE` inside an active
    /// SQLite transaction (or locking an unrelated DB on `BEGIN IMMEDIATE`).
    fn enlisted_read_home(&self, stmt: &Stmt) -> Result<Option<String>, SqlError> {
        if self.transaction.depth() == 0
            && self.tx_res().is_none_or(|r| r.enlisted_dbs.is_empty())
        {
            return Ok(None);
        }
        if !matches!(stmt, Stmt::Select(_) | Stmt::SelectAssign(_) | Stmt::SetVar { .. } | Stmt::Declare(_)) {
            return Ok(None);
        }
        let reads = stmt.reads();
        let mut target: Option<String> = None;
        let mut saw_table = false;
        for table in reads.scopes.iter().flat_map(|s| &s.tables) {
            let tbl = table.name.table_name();
            if tbl.starts_with('@') {
                continue;
            }
            if tbl.starts_with('#') {
                return Ok(None);
            }
            saw_table = true;
            let Some(db) = table.name.db_name().filter(|db| !db.is_empty() && !db.same_name(&self.current_db_cached)) else {
                return Ok(None);
            };
            // `tempdb.sys.*` merges session-local `##` temp tables from `self.conn`
            // unless `tempdb` itself has active uncommitted storage in `enlisted_dbs`.
            if db.eq_ignore_ascii_case("tempdb")
                && table.name.schema_name().is_some_and(|s| s.eq_ignore_ascii_case("sys"))
                && !self.tx_res().and_then(|r| r.enlisted_dbs.get("tempdb")).is_some_and(|e| e.storage_active)
            {
                return Ok(None);
            }
            let Some(canon) = self.instance.resolve_database_name(db)? else {
                return Ok(None);
            };
            match &target {
                None => target = Some(canon),
                Some(prev) if prev.same_name(&canon) => {}
                Some(_) => return Ok(None),
            }
        }
        if let Some(canon) = target {
            let key = canon.to_ascii_lowercase();
            if self.transaction.storage_active()
                || self.tx_res().and_then(|r| r.enlisted_dbs.get(&key)).is_some_and(|e| e.storage_active)
            {
                return Ok(Some(canon));
            }
            return Ok(None);
        }
        // Handle table-less metadata queries like `SELECT OBJECT_ID('tempdb..kperm')`
        // when the referenced database is enlisted or the current DB has an active SQLite tx.
        if !saw_table && let Stmt::Select(sel) = stmt && let SetExpr::Query(q) = &sel.body {
            let mut meta_db: Option<String> = None;
            let mut ambiguous = false;
            for item in &q.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    Self::collect_object_id_dbs(expr, &self.current_db_cached, &mut |db| {
                        if let Ok(Some(canon)) = self.instance.resolve_database_name(db) {
                            let key = canon.to_ascii_lowercase();
                            if self.transaction.storage_active()
                                || self.tx_res().and_then(|r| r.enlisted_dbs.get(&key)).is_some_and(|e| e.storage_active)
                            {
                                match &meta_db {
                                    None => meta_db = Some(canon),
                                    Some(prev) if prev.same_name(&canon) => {}
                                    Some(_) => ambiguous = true,
                                }
                            }
                        }
                    });
                }
            }
            if !ambiguous && let Some(canon) = meta_db {
                return Ok(Some(canon));
            }
        }
        Ok(None)
    }

    fn collect_object_id_dbs(expr: &Expr, current_db: &str, visit: &mut impl FnMut(&str)) {
        match expr {
            Expr::FunctionCall { name, args, .. } => {
                if name.table_name().eq_ignore_ascii_case("OBJECT_ID")
                    && let Some(pockettsql_parser::FunctionArg::Expr(Expr::String { value, .. })) = args.first()
                    && let Ok(obj) = pockettsql_parser::parse_object_name(value)
                    && obj.parts.len() == 3
                    && !obj.table_name().starts_with('#')
                    && let Some(db) = obj.db_name().filter(|db| !db.is_empty() && !db.same_name(current_db))
                {
                    visit(db);
                }
                for arg in args {
                    if let pockettsql_parser::FunctionArg::Expr(e) = arg {
                        Self::collect_object_id_dbs(e, current_db, visit);
                    }
                }
            }
            Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
                Self::collect_object_id_dbs(left, current_db, visit);
                Self::collect_object_id_dbs(right, current_db, visit);
            }
            Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } | Expr::Collate { expr, .. } => {
                Self::collect_object_id_dbs(expr, current_db, visit);
            }
            Expr::Case { operand, when_clauses, else_clause } => {
                if let Some(op) = operand {
                    Self::collect_object_id_dbs(op, current_db, visit);
                }
                for (w, t) in when_clauses {
                    Self::collect_object_id_dbs(w, current_db, visit);
                    Self::collect_object_id_dbs(t, current_db, visit);
                }
                if let Some(e) = else_clause {
                    Self::collect_object_id_dbs(e, current_db, visit);
                }
            }
            _ => {}
        }
    }

    /// Route cross-database DDL/DML and enlisted-DB reads while a transaction
    /// (or IMPLICIT_TRANSACTIONS) is active, without calling ATTACH on an active tx.
    fn cross_db_tx_home(&self, stmt: &Stmt) -> Result<Option<String>, SqlError> {
        match stmt {
            Stmt::Insert(i) if !matches!(i.source, pockettsql_parser::InsertSource::Exec(_)) => {
                if let Some(db) = self.resolve_other_db(&i.table)? {
                    if let pockettsql_parser::InsertSource::Select(sel) = &i.source {
                        let sel_stmt = Stmt::Select((**sel).clone());
                        if self.reads_local_or_temp(&sel_stmt.reads()) {
                            return Ok(None);
                        }
                    }
                    return Ok(Some(db));
                }
                if let Some((into, _)) = i.output.as_ref().and_then(|o| o.into_table.as_ref())
                    && !self.transaction.storage_active()
                    && let Some(db) = self.resolve_other_db(into)?
                {
                    return Ok(Some(db));
                }
                Ok(None)
            }
            Stmt::Update(u) => {
                let target = pockettsql_binder::binder::named_target(&u.target, &u.from, &u.ctes)?
                    .unwrap_or(&u.target);
                if let Some(db) = self.resolve_other_db(target)? {
                    return Ok(Some(db));
                }
                Ok(None)
            }
            Stmt::Delete(d) => {
                let target = pockettsql_binder::binder::named_target(&d.target, &d.from, &d.ctes)?
                    .unwrap_or(&d.target);
                if let Some(db) = self.resolve_other_db(target)? {
                    return Ok(Some(db));
                }
                Ok(None)
            }
            Stmt::Merge(m) => self.resolve_other_db(&m.target),
            Stmt::Select(q) if q.body.into_target().is_some() => {
                let into = q.body.into_target().unwrap();
                if let Some(db) = self.resolve_other_db(into)?
                    && !self.reads_local_or_temp(&stmt.reads())
                {
                    return Ok(Some(db));
                }
                Ok(None)
            }
            Stmt::CreateTable(t) => self.resolve_other_db(&t.name),
            Stmt::AlterTable(t) => self.resolve_other_db(&t.name),
            Stmt::CreateIndex(i) => self.resolve_other_db(&i.table),
            Stmt::DropTables { names, .. } => {
                let Some(first) = names.first() else { return Ok(None) };
                if names.iter().all(|n| n.db_name().zip(first.db_name()).is_some_and(|(a, b)| a.same_name(b))) {
                    self.resolve_other_db(first)
                } else {
                    Ok(None)
                }
            }
            Stmt::DropStatistics { targets } if targets.len() == 1 => self.resolve_other_db(&targets[0].0),
            Stmt::DropTable { name, .. }
            | Stmt::TruncateTable { name, .. }
            | Stmt::UpdateStatistics { target: name }
            | Stmt::DropIndex { table: Some(name), .. }
            | Stmt::AlterIndex { table: name, .. }
            | Stmt::CreateStatistics { table: name, .. }
            | Stmt::DbccCheckIdent { table: name, .. } => self.resolve_other_db(name),
            _ => self.enlisted_read_home(stmt),
        }
    }

    /// The other database that has to run the statement.
    fn home_of(&mut self, stmt: &Stmt) -> Result<Option<String>, SqlError> {
        use super::execution_mode::Dispatch;
        if !matches!(self.execution_mode().dispatch(stmt), Dispatch::Execute) {
            return Ok(None);
        }
        let can_move = !self.cold().moved && !self.cold().replica_boundary
            && self.cold().user_stack.is_empty() && self.cold().app_role_cookie.is_none();
        if self.transaction.depth() > 0 || self.implicit_transactions {
            if !can_move {
                if let Some(home) = pockettsql_binder::binder::statement_home(stmt, &self.conn, self)?
                    && home.fires
                {
                    return Err(SqlError::internal(format!(
                        "This statement fires triggers in the database '{}'. That is unsupported inside a transaction, a module of another database or EXECUTE AS.",
                        home.database)));
                }
                return Ok(None);
            }
            return self.cross_db_tx_home(stmt);
        }
        let Some(home) = pockettsql_binder::binder::statement_home(stmt, &self.conn, self)? else { return Ok(None) };
        let moves = can_move && !self.transaction.storage_active() && self.conn.is_autocommit();
        if !moves && home.fires {
            return Err(SqlError::internal(format!(
                "This statement fires triggers in the database '{}'. That is unsupported inside a transaction, a module of another database or EXECUTE AS.",
                home.database)));
        }
        Ok(moves.then_some(home.database))
    }

    pub(super) fn exec_in_database(&mut self, database: &str, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        let own = self.current_db();
        let _keep_own_pin = self.db_pin.clone();
        let stmt = pockettsql_binder::binder::moved_statement(stmt, &self.conn, self);
        self.switch_database_internal(database)?;
        self.cold_mut().moved = true;
        let result = self.exec_stmt_or_wait(&stmt, outputs);
        self.cold_mut().moved = false;
        self.switch_database_internal(&own).and(result)
    }

    /// Materialize a `SELECT` source into `VALUES` rows (or an empty `SELECT` when
    /// zero rows match) so cross-DB reads can be detached before acquiring a write
    /// transaction or handed off across enlisted connections.
    fn materialize_insert_source(
        &mut self,
        ins: &InsertStmt,
        sel: &SelectStmt,
    ) -> Result<InsertStmt, SqlError> {
        let bound = bind_select(sel, &self.conn, self)?;
        let rs = self.run_bound_query(&bound)?;
        let mut rewritten = ins.clone();
        if rs.rows.is_empty() {
            let nulls = vec![
                SelectItem::Expr { expr: Expr::Null, alias: None };
                rs.columns.len().max(1)
            ];
            let empty_sel = SelectStmt {
                ctes: Vec::new(),
                xml_namespaces: Vec::new(),
                body: SetExpr::Query(pockettsql_parser::QuerySpec {
                    distinct: false,
                    top: None,
                    projection: nulls,
                    into: None,
                    from: Vec::new(),
                    where_clause: Some(Expr::BinaryOp {
                        left: Box::new(Expr::Int("1".into())),
                        op: pockettsql_parser::BinaryOp::Eq,
                        right: Box::new(Expr::Int("0".into())),
                    }),
                    group_by: Vec::new(),
                    group_by_sets: None,
                    group_all: false,
                    having: None,
                    window_defs: Vec::new(),
                }),
                order_by: Vec::new(),
                offset: None,
                fetch: None,
                for_json: None,
                for_xml: None,
                max_recursion: None,
                query_hints: Default::default(),
            };
            rewritten.source = pockettsql_parser::InsertSource::Select(Box::new(empty_sel));
        } else {
            let value_rows = rs.rows.into_iter().map(|row| {
                row.into_iter().map(sql_value_to_expr).collect::<Vec<_>>()
            }).collect::<Vec<_>>();
            rewritten.source = pockettsql_parser::InsertSource::Values(value_rows);
        }
        rewritten.ctes.clear();
        Ok(rewritten)
    }

    /// Execute `INSERT INTO other_db..t SELECT ...` inside an active transaction
    /// when the SELECT reads uncommitted local tables or session `#temp` tables:
    /// materialize the source rows on the current database first, then insert
    /// them on the target database's enlisted connection.
    fn exec_cross_db_insert_select(
        &mut self,
        ins: &InsertStmt,
        sel: &SelectStmt,
        dest_db: &str,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        let rewritten = self.materialize_insert_source(ins, sel)?;
        self.exec_in_database(dest_db, &Stmt::Insert(rewritten), outputs)
    }

    fn exec_stmt_or_wait(
        &mut self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        let start = outputs.len();
        let _wait = StorageWait::enter(self.storage_limit(), &self.cancel_flag);
        if let Some(name) = command_name(stmt) {
            self.activity.set_command(name);
        }
        let _clock = self.hold_clock(!matches!(stmt, Stmt::If { .. } | Stmt::While { .. }
            | Stmt::BeginEnd(_) | Stmt::TryCatch { .. } | Stmt::Exec(_)));
        self.cold_mut().sent_rows = None;
        self.failed_at_start.set(false);
        let mut result = self.exec_stmt_once(stmt, outputs);
        for attempt in 0..DEADLOCKS {
            if !matches!(&result, Err(e) if e.number == 1205) || !self.runs_again() || !repeatable(stmt) {
                break;
            }
            // Sessions that gave way at the same time must not meet again.
            std::thread::sleep(std::time::Duration::from_millis(1 + (attempt + self.session_id) % 8));
            outputs.truncate(start);
            result = self.exec_stmt_once(stmt, outputs);
        }
        match result {
            Err(e) if e.origin == pockettsql_types::error::ErrorOrigin::StorageLock => {
                if repeatable(stmt) && self.restart_as_writer()? {
                    outputs.truncate(start);
                    return self.exec_stmt_once(stmt, outputs);
                }
                self.wait_for_storage(stmt, outputs, start)
            }
            Err(e) => Err(self.first_bad_row(stmt, e, outputs)?),
            result => result,
        }
    }

    /// Two sessions can wait for each other in a way that the lock manager
    /// does not see, so no wait for storage is endless.
    pub(super) fn storage_limit(&self) -> std::time::Duration {
        std::time::Duration::from_millis(u64::try_from(self.lock_timeout_ms).unwrap_or(30_000).min(30_000))
    }

    /// Every reading of the clock in a statement returns the same time.
    #[inline]
    pub(super) fn hold_clock(&self, hold: bool) -> pockettsql_catalog::ClockScope {
        if self.transaction.depth() == 0 && self.cold().trigger_depth == 0 {
            self.clock.end_transaction();
        }
        self.clock.enter(hold)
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
        let deadline = std::time::Instant::now() + StorageWait::left();
        let mut delay = std::time::Duration::from_millis(1);
        while repeatable(stmt)
            && !self.transaction.doomed()
            // A WAL snapshot older than another commit can never be upgraded.
            && !self.transaction.storage_active()
            && std::time::Instant::now() < deadline
        {
            self.check_attention()?;
            if self.look_for_writer(delay.as_millis() as i64)? {
                std::thread::sleep(delay);
            }
            delay = (delay * 2).min(std::time::Duration::from_millis(20));
            outputs.truncate(start);
            match self.exec_stmt_once(stmt, outputs) {
                Err(e) if e.origin == pockettsql_types::error::ErrorOrigin::StorageLock => {}
                result => return result,
            }
        }
        self.check_attention()?;
        Err(SqlError::lock_timeout(false))
    }

    fn exec_stmt_once(
        &mut self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        use super::execution_mode::Dispatch;
        self.runtime.read().capture.begin();
        let _reads = self.runtime.read().clock.attempt(matches!(stmt, Stmt::Select(select) if select.body.into_target().is_none()));
        if let Some(trace) = &mut self.cold_mut().transaction_trace {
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
            Stmt::DropTable { name, .. }
            | Stmt::AlterTable(pockettsql_parser::ast::AlterTableStmt { name, .. })
            | Stmt::CreateIndex(pockettsql_parser::ast::CreateIndexStmt { table: name, .. })
            | Stmt::TruncateTable { name, .. }
            | Stmt::AlterIndex { table: name, .. }
            | Stmt::DropIndex { table: Some(name), .. }
            | Stmt::CreateStatistics { table: name, .. } => {
                name.parts.len() == 1
                    && name.table_name().starts_with('#')
                    && !name.table_name().starts_with("##")
            }
            Stmt::DropStatistics { targets } => !targets.is_empty() && targets.iter().all(|(name, _)| {
                name.parts.len() == 1
                    && name.table_name().starts_with('#')
                    && !name.table_name().starts_with("##")
            }),
            Stmt::DropTables { names, .. } => names.iter().all(|name| {
                name.parts.len() == 1
                    && name.table_name().starts_with('#')
                    && !name.table_name().starts_with("##")
            }),
            _ => false,
        };
        if self.transaction.doomed() {
            // A table variable is outside the transaction.
            self.cold_mut().variable_write = writes_table_variable(stmt);
            let writes_log = !self.cold().variable_write && matches!(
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
                    | Stmt::PermissionStmt { .. }
                    | Stmt::CreateUser { .. }
                    | Stmt::AlterUser { .. }
                    | Stmt::DropUser { .. }
                    | Stmt::CreateRole { .. }
                    | Stmt::AlterRole { .. }
                    | Stmt::DropRole { .. }
                    | Stmt::CreateTypeTable { .. }
                    | Stmt::CreateTypeAlias { .. }
                    | Stmt::DropType { .. }
                    | Stmt::CreateSynonym { .. }
                    | Stmt::DropSynonym { .. }
                    | Stmt::CreateDefault { .. }
                    | Stmt::DropDefault { .. }
                    | Stmt::CreateRule { .. }
                    | Stmt::DropRule { .. }
                    | Stmt::CreateStatistics { .. }
                    | Stmt::UpdateStatistics { .. }
                    | Stmt::DropStatistics { .. }
                    | Stmt::AlterSchemaTransfer { .. }
                    | Stmt::ToggleTrigger { .. }
                    | Stmt::DbccCheckIdent { .. }
            ) || into.is_some();
            if writes_log {
                self.require_committable().map_err(|mut error| {
                    // DROP of an object ends the batch and the transaction.
                    error.aborts_batch = matches!(stmt, Stmt::DropTable { .. } | Stmt::DropTables { .. } | Stmt::DropIndex { .. }
                        | Stmt::DropView { .. } | Stmt::DropProcedure { .. } | Stmt::DropFunction { .. } | Stmt::DropTrigger { .. }
                        | Stmt::DropSequence { .. } | Stmt::DropSynonym { .. } | Stmt::DropDefault { .. } | Stmt::DropRule { .. } | Stmt::DropStatistics { .. });
                    error
                })?;
            }
        }
        if self.instance.lock_manager.has_holders() {
            self.check_schema_access(stmt)?;
        }
        let read_only = if executes { self.read_only_target(stmt) } else { None };
        if let Some(database) = &read_only {
            self.refuse_new_object(database, stmt)?;
        }
        self.validate_catalog_scope(stmt)?;
        // Everybody can create and change temporary objects, also global ones.
        let is_temporary = is_local_temp || match stmt {
            Stmt::CreateTable(table) => is_temp_or_var_obj(&table.name),
            Stmt::AlterTable(table) => is_temp_or_var_obj(&table.name),
            Stmt::CreateIndex(index) => is_temp_or_var_obj(&index.table),
            Stmt::DropIndex { table: Some(name), .. } | Stmt::AlterIndex { table: name, .. } | Stmt::TruncateTable { name, .. }
            | Stmt::DropTable { name, .. } | Stmt::DropProcedure { name, .. } | Stmt::CreateStatistics { table: name, .. } => is_temp_or_var_obj(name),
            Stmt::DropStatistics { targets } => !targets.is_empty() && targets.iter().all(|(name, _)| is_temp_or_var_obj(name)),
            Stmt::CreateProcedure(procedure) => is_temp_or_var_obj(&procedure.name),
            _ => into.is_some_and(is_temp_or_var_obj),
        };
        if (into.is_some() || is_object_ddl_stmt(stmt)) && !is_temporary && !self.is_current_principal_sysadmin() {
            let req_perm = match stmt {
                Stmt::CreateTable(_) | Stmt::Select(_) => Some("CREATE TABLE"),
                Stmt::CreateView(_) => Some("CREATE VIEW"),
                Stmt::CreateProcedure(_) => Some("CREATE PROCEDURE"),
                Stmt::CreateFunction(_) => Some("CREATE FUNCTION"),
                Stmt::CreateSchema { .. } => Some("CREATE SCHEMA"),
                Stmt::CreateSynonym { .. } => Some("CREATE SYNONYM"),
                Stmt::CreateTypeAlias { .. } | Stmt::CreateTypeTable { .. } => Some("CREATE TYPE"),
                Stmt::CreateSequence { .. } => Some("CREATE SEQUENCE"),
                Stmt::CreateDefault { .. } => Some("CREATE DEFAULT"),
                Stmt::CreateRule { .. } => Some("CREATE RULE"),
                _ => Some("ALTER"),
            };
            let ddl_target = match stmt {
                Stmt::AlterTable(t) => Some(&t.name),
                Stmt::DropTable { name, .. }
                | Stmt::TruncateTable { name, .. }
                | Stmt::DropView { name, .. }
                | Stmt::DropProcedure { name, .. }
                | Stmt::DropFunction { name, .. }
                | Stmt::DropDefault { name, .. }
                | Stmt::DropRule { name, .. } => Some(name),
                Stmt::DropTables { names, .. } => names.first(),
                Stmt::CreateIndex(i) => Some(&i.table),
                Stmt::AlterIndex { table, .. } | Stmt::CreateStatistics { table, .. } => Some(table),
                Stmt::DropIndex { table, .. } => table.as_ref(),
                _ => None,
            };
            crate::security::check_ddl_permission(
                &self.conn,
                &self.current_db(),
                self.current_user_name(),
                req_perm,
                ddl_target,
            ).map_err(|e| crate::security::denied_ddl(stmt).unwrap_or(e))?;
        }
        self.check_object_names(stmt)?;
        self.check_new_module(stmt)?;
        {
            let depth = self.transaction.depth();
            let mut runtime = self.runtime.write();
            runtime.open_transactions = depth;
            runtime.change_context = runtime.next_change_context.take();
            if depth == 0 {
                runtime.current_tx_id = self.instance.allocate_tx_id();
            }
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
        if track {
            // A condition was evaluated before the statement that it guards.
            let seen = std::mem::take(&mut self.runtime.write().arithmetic_notice);
            outputs.extend(ExecOutput::arithmetic_notices(seen));
        }
        let first = outputs.len();
        let nulls = Arc::clone(&self.runtime.read().null_eliminated);
        let earlier = nulls.swap(false, Ordering::Relaxed);
        let indexed = match stmt {
            Stmt::CreateTable(table) => Some(&table.name),
            Stmt::AlterTable(table) => Some(&table.name),
            Stmt::CreateIndex(index) => Some(&index.table),
            _ => None,
        };
        let mut res = if let Some(database) = read_only {
            self.run_read_only(&database, stmt, outputs, |s, out| s.with_statement_locks(stmt, |s| s.exec_stmt_inner(stmt, out)))
        } else { match indexed.filter(|_| executes) {
            Some(table) => self.with_key_warnings(table, outputs, |s, out| s.exec_stmt_inner(stmt, out)),
            None if executes => self.with_statement_locks(stmt, |s| s.exec_stmt_inner(stmt, outputs)),
            None => self.exec_stmt_inner(stmt, outputs),
        } };
        if res.is_err() {
            self.observe_storage_error();
        }
        if nulls.swap(earlier, Ordering::Relaxed) && self.ansi_warnings {
            match &mut res {
                Ok(_) => {
                    let last = matches!(outputs.last(), Some(ExecOutput::RowCount { .. } | ExecOutput::Uncounted | ExecOutput::Done));
                    let at = if last && outputs.len() > first { outputs.len() - 1 } else { outputs.len() };
                    outputs.insert(at, ExecOutput::null_eliminated());
                }
                Err(error) if error.trailing_info.is_none() => if let ExecOutput::Message(message) = ExecOutput::null_eliminated() {
                    error.trailing_info = Some(message);
                },
                Err(_) => {}
            }
        }
        if track {
            let seen = std::mem::take(&mut self.runtime.write().arithmetic_notice);
            let mut notices = ExecOutput::arithmetic_notices(seen);
            match &mut res {
                Ok(_) => {
                    let last = matches!(outputs.last(), Some(ExecOutput::RowCount { .. } | ExecOutput::Uncounted | ExecOutput::Done));
                    let at = if last && outputs.len() > first { outputs.len() - 1 } else { outputs.len() };
                    outputs.splice(at..at, notices);
                }
                Err(error) if error.trailing_info.is_none() => if let Some(ExecOutput::Message(message)) = notices.next() {
                    error.trailing_info = Some(message);
                },
                Err(_) => {}
            }
        }
        if executes && res.is_ok() && stmt_is_ddl_like(stmt) {
            if is_local_temp { self.forget_plans() } else { self.invalidate_db_schema() }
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
        self.switch_database_inner(name, true)
    }

    /// Internal cross-database switch (for `exec_in_database`, cross-DB `SELECT INTO`,
    /// and `EXEC` database-context call/restore). Preserves the caller's security context.
    pub(super) fn switch_database_internal(&mut self, name: &str) -> Result<(), SqlError> {
        self.switch_database_inner(name, false)
    }

    fn switch_database_inner(&mut self, name: &str, reset_security: bool) -> Result<(), SqlError> {
        if name.same_name(&self.current_db_cached) {
            return Ok(());
        }
        let Some(canonical_target) = self.instance.resolve_database_name(name)? else {
            return Err(SqlError::new(911, 16, 1, format!(
                "Database '{name}' does not exist. Make sure that the name is entered correctly.")));
        };
        if self.cold().own_execute
            && self.transaction.depth() == 1
            && !self.transaction.storage_active()
            && self.tx_res().is_none_or(|r| r.enlisted_dbs.is_empty())
            && self.conn.is_autocommit()
        {
            // The module has not written yet.
            self.cold_mut().own_execute = false;
            self.commit_tx()?;
        }
        if self.db_pin.is_none() {
            return Err(SqlError::internal("Cannot change databases during archive replay"));
        }
        if self.transaction.depth() > 0 {
            if self.cold().replica_boundary {
                return Err(SqlError::new(50000, 16, 1,
                    "Switching databases inside a replication boundary is not supported by PocketTSQL."));
            }
            return self.switch_database_in_tx(&canonical_target, reset_security);
        }
        if self.transaction.storage_active() || !self.conn.is_autocommit() {
            return Err(SqlError::new(50000, 16, 1,
                "Switching databases inside a transaction is not supported by PocketTSQL."));
        }
        self.release_read_snapshot();
        let login = self.runtime.read().login_name.clone();
        let pin = self.instance.acquire_db_access(
            &canonical_target,
            self.session_id,
            &login,
            &self.db_access_revoked,
            &self.cancel_flag,
        )?;
        let (previous, collation) = {
            let rt = self.runtime.read();
            (rt.compat_level, rt.collation)
        };
        let opened = (|| {
            let slot = RuntimeSlot::new(Arc::clone(&self.runtime));
            let (canonical, mut conn) = self
                .instance
                .open_database_connection_with_slot(&canonical_target, slot.clone())?;
            if !self.cold().temp_tables.is_empty() {
                // Copy the schema as one consistent image, including generated
                // triggers, indexes, identity counters and rowversion state.
                let backup = rusqlite::backup::Backup::new_with_names(&self.conn, "temp", &mut conn, "temp")
                    .map_err(|e| self.map_sqlite_err(e))?;
                if !matches!(backup.step(-1).map_err(|e| self.map_sqlite_err(e))?, rusqlite::backup::StepResult::Done) {
                    return Err(SqlError::internal("Could not transfer the session TEMP schema."));
                }
            }
            Ok((canonical, conn, slot))
        })();
        let (canonical, conn, slot) = opened.inspect_err(|_| {
            let mut rt = self.runtime.write();
            rt.db_name.clear();
            rt.db_name.push_str(&self.current_db_cached);
            rt.compat_level = previous;
            rt.collation = collation;
        })?;
        self.conn.clear_fast_stmts();
        self.conn.replace(conn, slot);
        self.db_pin = Some(pin);
        self.attach_scalar_udf_hook();
        *self.attached_dbs.borrow_mut() = None;
        if reset_security
            && let Some(c) = self.cold.as_deref_mut()
        {
            c.user_stack.clear();
            c.app_role_cookie = None;
            c.user_schema = None;
        }
        {
            let mut rt = self.runtime.write();
            if reset_security {
                rt.open_symmetric_keys.clear();
                rt.current_user_name = "dbo".into();
                rt.impersonating_db_user = false;
            }
            self.db_collation = rt.collation;
            self.default_collation = rt.collation.name == pockettsql_types::DEFAULT_COLLATION;
            pockettsql_types::collation::DatabaseCollation::change(rt.collation);
        }
        self.refresh_db_schema_handle(&canonical);
        Ok(())
    }

    /// Switch the active database while keeping the open transaction alive across
    /// all participating databases. Each participating database keeps its own
    /// live SQLite connection, transaction, and savepoints in `tx_resources.enlisted_dbs`.
    fn switch_database_in_tx(&mut self, canonical: &str, reset_security: bool) -> Result<(), SqlError> {
        self.transaction.require_usable()?;
        self.release_read_snapshot();
        if self.has_staged_ops() {
            if self.tx_res().is_some_and(|r| r.staged_ops.iter().any(|op| matches!(op, StagedTxOp::Write(_)))) {
                self.materialize_tx_to_sqlite()?;
            } else {
                // Savepoint-only queue: `transaction.mark_count()` tracks all active
                // savepoints and any DB that later starts storage will catch them up.
                if let Some(r) = self.tx_resources.as_deref_mut() {
                    r.staged_ops.clear();
                }
            }
        }
        let target_lower = canonical.to_ascii_lowercase();
        let (prev_compat, prev_collation) = {
            let rt = self.runtime.read();
            (rt.compat_level, rt.collation)
        };
        let already_enlisted = self
            .tx_res()
            .is_some_and(|r| r.enlisted_dbs.contains_key(&target_lower));
        let new_target = if already_enlisted {
            None
        } else {
            // Never open a second connection to a database that an active SQLite
            // transaction in this same session still holds via `ATTACH DATABASE`
            // (which would self-deadlock on SQLite's RESERVED/WRITE lock).
            if self
                .attached_dbs
                .borrow()
                .as_deref()
                .is_some_and(|m| m.contains_key(&target_lower))
            {
                if self.conn.is_autocommit() {
                    self.detach_databases()?;
                } else {
                    return Err(SqlError::internal(format!(
                        "Database '{canonical}' is already attached inside the active storage transaction of '{}'.",
                        self.current_db_cached
                    )));
                }
            }
            if let Some(holder) = self.tx_res().and_then(|r| {
                r.enlisted_dbs.values().find(|e| {
                    e.storage_active && e.attached_dbs.contains_key(&target_lower)
                })
            }) {
                return Err(SqlError::internal(format!(
                    "Database '{canonical}' is already attached inside the active storage transaction of '{}'.",
                    holder.canonical_db
                )));
            }
            let login = self.runtime.read().login_name.clone();
            let pin = self.instance.acquire_db_access(
                canonical,
                self.session_id,
                &login,
                &self.db_access_revoked,
                &self.cancel_flag,
            )?;
            let opened = (|| {
                let slot = RuntimeSlot::new(Arc::clone(&self.runtime));
                let (canon, mut conn) = self.instance.open_database_connection_with_slot(canonical, slot.clone())?;
                // Copy session TEMP tables when `temp` does not hold an uncommitted write
                // transaction on `self.conn` (SQLite's backup API rejects locked TEMP pages).
                let temp_locked = self.conn.transaction_state(Some("temp")).ok()
                    == Some(rusqlite::TransactionState::Write);
                if !self.cold().temp_tables.is_empty() && !temp_locked {
                    let backup = rusqlite::backup::Backup::new_with_names(&self.conn, "temp", &mut conn, "temp")
                        .map_err(|e| self.map_sqlite_err(e))?;
                    if !matches!(backup.step(-1).map_err(|e| self.map_sqlite_err(e))?, rusqlite::backup::StepResult::Done) {
                        return Err(SqlError::internal("Could not transfer the session TEMP schema."));
                    }
                }
                Ok((canon, conn, slot))
            })();
            let (canon, conn, slot) = opened.inspect_err(|_| {
                let mut rt = self.runtime.write();
                rt.db_name.clear();
                rt.db_name.push_str(&self.current_db_cached);
                rt.compat_level = prev_compat;
                rt.collation = prev_collation;
            })?;
            Some((canon, conn, slot, pin))
        };

        // Swap current connection into `enlisted_dbs`.
        self.conn.clear_fast_stmts();
        let prev_conn = std::mem::replace(&mut self.conn, SessionConn::detached());
        let attached_map = self
            .attached_dbs
            .borrow_mut()
            .take()
            .map(|b| *b)
            .unwrap_or_default();
        let (touched_rows, bulk_untrusted) = {
            let res = self.tx_res_mut();
            res.committed_reader = None;
            (
                std::mem::take(&mut res.touched_rows),
                std::mem::take(&mut res.bulk_untrusted),
            )
        };
        let prev_enlisted = super::transaction::EnlistedDb {
            canonical_db: self.current_db_cached.to_string(),
            db_lower: self.current_db_lower.to_string(),
            conn: prev_conn,
            db_pin: self.db_pin.take(),
            attached_dbs: attached_map,
            storage_active: self.transaction.storage_active(),
            has_writes: self.transaction.has_writes(),
            has_ddl: self.transaction.schema_changed(),
            touched_rows,
            bulk_untrusted,
            collation: prev_collation,
            compat_level: prev_compat,
        };
        self.tx_res_mut()
            .enlisted_dbs
            .insert(prev_enlisted.db_lower.clone(), prev_enlisted);

        if let Some((canon, raw_conn, slot, pin)) = new_target {
            self.conn.replace(raw_conn, slot);
            self.db_pin = Some(pin);
            *self.attached_dbs.borrow_mut() = None;
            self.transaction.set_storage_active(false);
            self.transaction.set_writes(false);
            self.attach_scalar_udf_hook();
            {
                let rt = self.runtime.read();
                self.db_collation = rt.collation;
                self.default_collation = rt.collation.name == pockettsql_types::DEFAULT_COLLATION;
                pockettsql_types::collation::DatabaseCollation::change(rt.collation);
            }
            self.refresh_db_schema_handle(&canon);
        } else {
            let enlisted = self
                .tx_res_mut()
                .enlisted_dbs
                .remove(&target_lower)
                .expect("checked enlisted_dbs.contains_key");
            self.conn = enlisted.conn;
            self.db_pin = enlisted.db_pin;
            *self.attached_dbs.borrow_mut() = if enlisted.attached_dbs.is_empty() {
                None
            } else {
                Some(Box::new(enlisted.attached_dbs))
            };
            {
                let res = self.tx_res_mut();
                res.touched_rows = enlisted.touched_rows;
                res.bulk_untrusted = enlisted.bulk_untrusted;
            }
            self.transaction.set_storage_active(enlisted.storage_active);
            self.transaction.set_writes(enlisted.has_writes);
            {
                let mut rt = self.runtime.write();
                rt.db_name.clone_from(&enlisted.canonical_db);
                rt.compat_level = enlisted.compat_level;
                rt.collation = enlisted.collation;
                self.db_collation = enlisted.collation;
                self.default_collation = enlisted.collation.name == pockettsql_types::DEFAULT_COLLATION;
                pockettsql_types::collation::DatabaseCollation::change(enlisted.collation);
            }
            self.refresh_db_schema_handle(&enlisted.canonical_db);
            // `refresh_db_schema_handle` clears `ddl`, so restore per-DB DDL state after it.
            self.transaction.set_ddl(enlisted.has_ddl);
        }
        if reset_security {
            self.cold_mut().user_stack.clear();
            self.cold_mut().app_role_cookie = None;
            self.cold_mut().user_schema = None;
            let mut rt = self.runtime.write();
            rt.open_symmetric_keys.clear();
            rt.current_user_name = "dbo".into();
            rt.impersonating_db_user = false;
        }
        Ok(())
    }

    /// An attention can stop a search of the catalog, which then does not find
    /// a name. The client gets the attention and not that error.
    pub(super) fn exec_stmt_inner(
        &mut self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        let result = self.exec_started_stmt(stmt, outputs);
        match result {
            Err(error) if !error.is_attention() && self.cancel_flag.load(Ordering::Acquire) => Err(SqlError::cancelled()),
            result => result,
        }
    }

    fn exec_started_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        self.handle_db_eviction()?;
        if self.cancel_flag.load(Ordering::Relaxed) {
            return Err(SqlError::cancelled());
        }
        self.prepare_statement_transaction(stmt)?;
        self.check_statement_permissions(stmt)?;
        if self.transaction.depth() == 0
            && matches!(stmt, Stmt::Insert(insert) if matches!(insert.source, pockettsql_parser::InsertSource::Exec(_)))
        {
            return self.exec_insert_from_module(stmt, outputs);
        }
        if writes_table(stmt) {
            return self.with_trancount(TranCount::Write, |s| s.exec_checked_stmt(stmt, outputs));
        }
        self.share_trancount();
        self.exec_checked_stmt(stmt, outputs)
    }

    /// INSERT ... EXECUTE is one unit with everything that the module writes.
    fn exec_insert_from_module(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        self.begin_tx()?;
        self.cold_mut().own_execute = true;
        let result = self.with_trancount(TranCount::Write, |s| s.exec_checked_stmt(stmt, outputs));
        if std::mem::take(&mut self.cold_mut().own_execute) && self.transaction.depth() > 0 {
            if result.is_ok() && !self.transaction.doomed() {
                self.commit_tx()?;
            } else {
                self.rollback_after_error()?;
            }
        }
        result
    }

    fn exec_checked_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        let missing = self.missing_procedures(stmt)?;
        let signal = self.exec_known_stmt(stmt, outputs)?;
        outputs.extend(missing.into_iter().map(|message| ExecOutput::Message(Box::new(message))));
        Ok(signal)
    }

    fn exec_known_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        if let Some(result) = self.exec_divided_write(stmt, outputs) {
            return result;
        }
        match stmt {
            Stmt::UpdateStatistics { target } => {
                let meta = self.resolve_user_table(target).map_err(|e| if e.number == 208 {
                    SqlError::new(2706, 16, 6, format!("Table '{}' does not exist.", target.table_name()))
                } else { e })?;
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
                if !self.create_temp_statistics(name, table, columns)? {
                    let meta = execute_create_statistics(&self.conn, name, table, columns, where_clause.as_ref())?;
                    let _ = pockettsql_planner::update_table_statistics(&self.conn, &meta);
                }
                self.rowcount = 0;
                if !self.nocount {
                    outputs.push(ExecOutput::Done);
                }
                Ok(FlowSignal::None)
            }
            Stmt::DropStatistics { targets } => {
                for (table, name) in targets {
                    if !self.drop_temp_statistics(table, name)? {
                        execute_drop_statistics(&self.conn, table, name)?;
                    }
                }
                self.rowcount = 0;
                if !self.nocount {
                    outputs.push(ExecOutput::Done);
                }
                Ok(FlowSignal::None)
            }
            Stmt::NoOp => Ok(FlowSignal::None),
            Stmt::Select(sel) => self.exec_select_stmt(sel, outputs),
            Stmt::Insert(ins) => self.exec_insert_stmt(ins, outputs),
            Stmt::InsertBulk { .. } => self.exec_insert_bulk_stmt(stmt),
            Stmt::Update(upd) => self.exec_update_checked(upd, outputs),
            Stmt::Delete(del) => self.exec_delete_checked(del, outputs),
            Stmt::CreateDatabase { .. }
            | Stmt::DropDatabase { .. }
            | Stmt::AlterDatabase { .. }
            | Stmt::AlterScopedConfiguration { .. }
            | Stmt::UseDatabase { .. }
            | Stmt::CreateLogin { .. }
            | Stmt::AlterLogin { .. }
            | Stmt::DropLogin { .. }
            | Stmt::AlterAuthorization { .. }
            | Stmt::IgnoredDatabases(_)
            | Stmt::ChangeContext(_) => self.exec_database_and_principal_stmt(stmt, outputs),
            Stmt::CreateMasterKey { .. }
            | Stmt::CreateCertificate { .. }
            | Stmt::CreateDatabaseEncryptionKey { .. }
            | Stmt::DropDatabaseEncryptionKey
            | Stmt::CreateColumnMasterKey { .. }
            | Stmt::DropColumnMasterKey { .. }
            | Stmt::CreateColumnEncryptionKey { .. }
            | Stmt::DropColumnEncryptionKey { .. } => self.exec_tde_stmt(stmt),
            Stmt::CreateSymmetricKey { .. }
            | Stmt::OpenSymmetricKey { .. }
            | Stmt::CloseSymmetricKey { .. }
            | Stmt::DropSymmetricKey { .. }
            | Stmt::CreateAsymmetricKey { .. }
            | Stmt::DropAsymmetricKey { .. } => self.exec_crypto_or_approle_stmt(stmt, outputs),
            Stmt::CreateSchema { .. }
            | Stmt::DropSchema { .. }
            | Stmt::CreateTable(_)
            | Stmt::DropTable { .. }
            | Stmt::DropTables { .. }
            | Stmt::CreateView(_)
            | Stmt::DropView { .. }
            | Stmt::CreateProcedure(_)
            | Stmt::DropProcedure { .. }
            | Stmt::CreateFunction(_)
            | Stmt::DropFunction { .. }
            | Stmt::DropTrigger { .. } => self.exec_ddl_primary_stmt(stmt, outputs),
            Stmt::CreateTrigger(ct) => self.exec_create_trigger_stmt(ct, outputs),
            Stmt::ToggleTrigger { .. } => self.exec_toggle_trigger_stmt(stmt, outputs),
            Stmt::CreateSequence { .. } | Stmt::DropSequence { .. } | Stmt::AlterSequence { .. } => self.exec_sequence_stmt(stmt, outputs),
            Stmt::AlterSchemaTransfer { .. } => self.exec_alter_schema_transfer_stmt(stmt, outputs),
            Stmt::DeclareCursor { .. } | Stmt::DeclareCursorVar(..) | Stmt::SetCursorVar { .. } | Stmt::OpenCursor { .. } | Stmt::FetchCursor { .. } | Stmt::CloseCursor { .. } | Stmt::DeallocateCursor { .. } => self.exec_cursor_stmt(stmt, outputs),
            _ => self.exec_stmt_secondary(stmt, outputs),
        }
    }

    fn exec_insert_stmt(&mut self, ins: &pockettsql_parser::InsertStmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        if let Some(dest_db) = self.resolve_other_db(&ins.table)? {
            self.require_cross_db_access(&dest_db)?;
            if self.transaction.depth() > 0
                && !self.cold().moved
                && !self.cold().replica_boundary
                && let pockettsql_parser::InsertSource::Select(sel) = &ins.source
            {
                return self.exec_cross_db_insert_select(ins, sel, &dest_db, outputs);
            }
        } else if self.transaction.depth() > 0
            && !self.transaction.storage_active()
            && self.conn.is_autocommit()
            && !self.cold().moved
            && !self.cold().replica_boundary
            && let pockettsql_parser::InsertSource::Select(sel) = &ins.source
            && self.reads_other_db(&Stmt::Select((**sel).clone()).reads())
        {
            // Evaluate cross-DB SELECT while still autocommit, detach the
            // source DB so BEGIN IMMEDIATE on `current_db` never locks it.
            let rewritten = self.materialize_insert_source(ins, sel)?;
            self.detach_databases()?;
            return self.exec_stmt_inner(&Stmt::Insert(rewritten), outputs);
        }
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
                        self.cold().ownership_chain_schema.as_deref(),
                    )?;
                }
                target_meta_opt = Some(tm);
            }
        }
        let prev_verb = self.cold().current_dml_verb;
        let prev_oid = self.cold().current_dml_target_oid;
        self.cold_mut().current_dml_verb = "INSERT";
        self.cold_mut().current_dml_target_oid = target_oid;
        let allocate = target_meta_opt.as_ref().is_some_and(|t| t.custom_identity().is_some())
            || ins.table.db_name().is_some()
            || ins.table.table_name().starts_with("##")
            || self.cold().temp_tables.get(&ins.table.table_name().name_key())
                .is_some_and(|t| t.custom_identity().is_some());
        let materialized_ins;
        let ins = if ins.top.is_none()
            && let pockettsql_parser::InsertSource::Select(sel) = &ins.source
            && {
                let meta_ref = target_meta_opt.as_ref().or_else(|| {
                    is_temp_or_var_obj(&ins.table)
                        .then(|| self.cold().temp_tables.get(&ins.table.table_name().name_key()))
                        .flatten()
                });
                match meta_ref {
                    Some(tm) => self.has_non_persisted_computed(tm)?,
                    None => false,
                }
            }
        {
            let mut sel_owned = (**sel).clone();
            if !ins.ctes.is_empty() && sel_owned.ctes.is_empty() {
                sel_owned.ctes = ins.ctes.clone();
            }
            materialized_ins = self.materialize_insert_source(ins, &sel_owned)?;
            &materialized_ins
        } else {
            ins
        };
        let res = self.skipping_duplicates(outputs, |s, out| {
            match &through {
                Some(t) if !t.written.checks.is_empty() => s.with_view_checks(&t.written.table, &t.written.checks, &["INSERT"], out,
                    |s, out| s.guarded_insert(ins, target_meta_opt.as_ref(), allocate, out)),
                _ => s.guarded_insert(ins, target_meta_opt.as_ref(), allocate, out),
            }
        });
        self.cold_mut().current_dml_verb = prev_verb;
        self.cold_mut().current_dml_target_oid = prev_oid;
        res?;
        if self.stats_io {
            self.emit_stats_io(ins.table.table_name(), self.rowcount.max(0) as u64, outputs);
        }
        Ok(FlowSignal::None)
    }

    fn exec_insert_bulk_stmt(&mut self, stmt: &Stmt) -> Result<FlowSignal, SqlError> {
        let Stmt::InsertBulk {
            table,
            columns,
            keep_identity,
            check_constraints,
            keep_nulls,
            fire_triggers,
        } = stmt
        else {
            unreachable!()
        };
        let schema = table.schema_name().unwrap_or("dbo").to_string();
        let tname = table.table_name().to_string();
        let is_temp = tname.starts_with('#') && !tname.starts_with("##");
        let target = if is_temp {
            self.cold().temp_tables.get(&tname.to_ascii_lowercase()).cloned()
        } else {
            find_table(&self.conn, &schema, &tname)?
        }.ok_or_else(|| SqlError::invalid_object(&table.display()))?;
        self.cold_mut().pending_bulk = Some(PendingBulkInsert {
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
            fire_triggers: *fire_triggers,
            is_temp,
        });
        Ok(FlowSignal::None)
    }

    fn exec_update_checked(&mut self, upd: &pockettsql_parser::UpdateStmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        let target = pockettsql_binder::binder::named_target(&upd.target, &upd.from, &upd.ctes)?
            .unwrap_or(&upd.target);
        if let Some(dest_db) = self.resolve_other_db(target)? {
            self.require_cross_db_access(&dest_db)?;
        }
        self.exec_update_stmt(upd, outputs)
    }

    fn exec_delete_checked(&mut self, del: &pockettsql_parser::DeleteStmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        let target = pockettsql_binder::binder::named_target(&del.target, &del.from, &del.ctes)?
            .unwrap_or(&del.target);
        if let Some(dest_db) = self.resolve_other_db(target)? {
            self.require_cross_db_access(&dest_db)?;
        }
        self.exec_delete_stmt(del, outputs)
    }

    fn exec_database_and_principal_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::CreateDatabase { name, collation } => {
                if self.transaction.depth() > 0 {
                    return Err(SqlError::new(226, 16, 5,
                        "CREATE DATABASE statement not allowed within multi-statement transaction."));
                }
                let collation = collation.as_deref().map(known_collation).transpose()?
                    .unwrap_or_else(pockettsql_types::CollationInfo::server);
                self.instance.create_database_with(name, collation.name)?;
                let _ = self.instance.sync_connection_db_cache(&self.conn);
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropDatabase { name, if_exists } => {
                let can_drop = self.has_server_admin_context()
                    && (self.has_server_permission("ALTER ANY DATABASE")
                        || (!["master", "tempdb", "model", "msdb"]
                            .iter()
                            .any(|s| name.same_name(s))
                            && {
                                let login = self.runtime.read().login_name.clone();
                                self.instance
                                    .resolve_database_name(name)?
                                    .is_some_and(|canon| {
                                        self.instance.is_login_db_owner_or_member(&canon, &login)
                                    })
                            }));
                if !can_drop {
                    return Err(SqlError::new(
                        3701,
                        11,
                        1,
                        format!(
                            "Cannot drop the database '{name}', because it does not exist or you do not have permission."
                        ),
                    ));
                }
                // An earlier three-part name keeps the file open in this session.
                self.release_read_snapshot();
                self.detach_databases()?;
                self.instance.drop_database(name, *if_exists)?;
                let _ = self.instance.sync_connection_db_cache(&self.conn);
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::AlterDatabase { name, .. } => {
                if self.transaction.depth() > 0 {
                    return Err(SqlError::new(226, 16, 6,
                        "ALTER DATABASE statement not allowed within multi-statement transaction."));
                }
                let target_name = if name.eq_ignore_ascii_case("CURRENT") {
                    self.current_db()
                } else {
                    name.clone()
                };
                let can_alter = self.has_server_admin_context()
                    && (self.has_server_permission("ALTER ANY DATABASE")
                        || (!["master", "tempdb", "model", "msdb"]
                            .iter()
                            .any(|s| target_name.same_name(s))
                            && {
                                let login = self.runtime.read().login_name.clone();
                                self.instance
                                    .resolve_database_name(&target_name)?
                                    .is_some_and(|canon| {
                                        self.instance.is_login_db_owner_or_member(&canon, &login)
                                    })
                            }));
                if !can_alter {
                    return Err(SqlError::new(
                        5011,
                        14,
                        5,
                        format!(
                            "User does not have permission to alter database '{target_name}', the database does not exist, or the database is not in a state that allows access checks."
                        ),
                    )
                    .followed_by(SqlError::new(5069, 16, 1, "ALTER DATABASE statement failed.")));
                }
                if !self.check_database_change(stmt, outputs)? {
                    outputs.push(ExecOutput::Done);
                    return Ok(FlowSignal::None);
                }
                self.exec_alter_database_stmt(stmt, outputs)
            }
            Stmt::AlterScopedConfiguration { secondary, setting, plan } => {
                self.change_scoped_configuration(*secondary, setting.as_ref(), *plan)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::UseDatabase { name } => {
                let (old_db, old) = (self.current_db(), self.database_collation());
                if !name.same_name(&self.current_db_cached) {
                    self.require_cross_db_access(name)?;
                }
                self.switch_database(name)?;
                let new = self.database_collation();
                if !self.cold().quiet_database_change {
                    outputs.push(ExecOutput::EnvDbChange {
                        old_db,
                        new_db: self.current_db(),
                        collations: (old != new).then_some((old, new)),
                    });
                }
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
            Stmt::AlterAuthorization { class, target, principal } => {
                if class.as_deref().is_some_and(|c| c.eq_ignore_ascii_case("SCHEMA")) {
                    let pid: Option<i64> = self.conn.query_row(
                        "SELECT principal_id FROM __sys_principals WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                        params![principal],
                        |r| r.get(0),
                    ).optional().map_err(|e| self.map_sqlite_err(e))?;
                    let Some(pid) = pid else {
                        return Err(SqlError::new(15151, 16, 1, format!(
                            "Cannot find the user '{principal}', because it does not exist or you do not have permission.")));
                    };
                    let changed = self.conn.execute(
                        "UPDATE __sys_schemas SET principal_id = ?1 WHERE name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                        params![pid, target],
                    ).map_err(|e| self.map_sqlite_err(e))?;
                    if changed == 0 {
                        return Err(SqlError::new(15151, 16, 1, format!(
                            "Cannot find the schema '{target}', because it does not exist or you do not have permission.")));
                    }
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropLogin { name, if_exists } => {
                self.instance.drop_login(name, *if_exists)?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::IgnoredDatabases(names) => {
                outputs.extend(names.iter().map(|name| ExecOutput::info(2701, 0, 99, format!(
                    "Database name '{name}' ignored, referencing object in tempdb."))));
                Ok(FlowSignal::None)
            }
            Stmt::ChangeContext(context) => {
                let value = self.eval_expr_typed(context, None)?;
                let bytes = match value {
                    SqlValue::Binary(bytes) => Some(bytes),
                    SqlValue::Null => None,
                    _ => return Err(SqlError::invalid_syntax("The context must be varbinary(128).")),
                };
                self.runtime.write().next_change_context = bytes;
                Ok(FlowSignal::None)
            }
            _ => unreachable!(),
        }
    }

    fn exec_tde_stmt(&mut self, stmt: &Stmt) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::CreateMasterKey { password } => {
                pockettsql_catalog::tde::create_master_key(&self.conn, password)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateCertificate { name, subject } => {
                pockettsql_catalog::tde::create_certificate(&self.conn, name, subject)?;
                Ok(FlowSignal::None)
            }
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
            _ => unreachable!(),
        }
    }

    fn exec_ddl_primary_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::CreateSchema { name, elements } => {
                execute_create_schema(&self.conn, name)?;
                // Tables come first, in the order of their foreign keys.
                let mut waiting: Vec<usize> = (0..elements.len()).collect();
                waiting.sort_by_key(|&index| match &elements[index] {
                    Stmt::CreateTable(_) => 0,
                    Stmt::CreateView(_) => 1,
                    _ => 2,
                });
                let mut created = Vec::new();
                while !waiting.is_empty() {
                    let mut failed = Vec::new();
                    for &index in &waiting {
                        if !failed.is_empty() && !matches!(elements[index], Stmt::CreateTable(_)) {
                            break;
                        }
                        match self.exec_stmt(&elements[index], &mut Vec::new()) {
                            Ok(_) => created.push(index),
                            Err(error) => failed.push((index, error)),
                        }
                    }
                    let left = waiting.len();
                    waiting.retain(|index| !created.contains(index));
                    if failed.is_empty() || waiting.len() < left && failed.iter().all(|(_, error)| error.number == 1767) {
                        continue;
                    }
                    let Some((index, mut error)) = failed.into_iter().next() else { break };
                    for index in created.into_iter().rev() {
                        let text = match &elements[index] {
                            Stmt::CreateTable(table) => format!("DROP TABLE {}", table.name.quoted()),
                            Stmt::CreateView(view) => format!("DROP VIEW {}", view.name.quoted()),
                            _ => continue,
                        };
                        self.exec_stmt_list(&parse_batch(&text)?.statements, &mut Vec::new())?;
                    }
                    execute_drop_schema(&self.conn, name, true)?;
                    error.locate(elements.line(index).unwrap_or(1), None);
                    if let Some(summary) = error.constraint_summary() {
                        error = error.with_origin(pockettsql_types::error::ErrorOrigin::Engine).followed_by(summary);
                    }
                    let mut last = SqlError::new(2759, 16, 0, "CREATE SCHEMA failed due to previous errors.");
                    last.locate(elements.line(elements.len() - 1).unwrap_or(1), None);
                    return Err(error.followed_by(last));
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropSchema { name, if_exists } => {
                execute_drop_schema(&self.conn, name, *if_exists)?;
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
                let kept = ct.name.parts.len() == 1 && self.keeps_new_global(tbl)?;
                if ct.name.parts.len() == 1 && tbl.starts_with("##") && !kept {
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
                            Err(e) if self.cold().try_depth > 0 => return Err(e),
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
                let source = bind_select(&module_query(&cv.query, &cv.name, &self.conn, self), &self.conn, self)?;
                pockettsql_binder::binder::validate_view_projection(cv, &source.columns)?;
                let columns = view_columns(cv, source.columns);
                let bound = self.bind_to_schema(stmt)?;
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
                        s.drop_view_indexes(id, None)?;
                        s.save_dependencies(id, &bound)?;
                        pockettsql_catalog::schema::save_module_columns(&s.conn, id, &columns)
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
                let principal = self.module_principal(cp.execute_as.as_ref())?;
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
                        save_module_principal(&s.conn, oid, principal)?;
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
                let mut returned = Vec::new();
                match &cf.kind {
                    FunctionKind::Scalar { body, .. }
                    | FunctionKind::MultiStatementTable { body, .. } => {
                        validate_function_body(body)?;
                        validate_function_result(cf)?;
                    }
                    FunctionKind::InlineTable { query } => {
                        returned = pockettsql_binder::binder::validate_inline_function(
                            cf, &module_query(query, &cf.name, &self.conn, self), &self.conn, self)?;
                    }
                }
                if let FunctionKind::MultiStatementTable { columns, constraints, .. } = &cf.kind {
                    returned = self.returned_columns(columns, constraints)?;
                }
                let bound = self.bind_to_schema(stmt)?;
                let schema = cf.name.schema_name().unwrap_or("dbo");
                let principal = self.module_principal(cf.execute_as.as_ref())?;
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
                        save_module_principal(&s.conn, oid, principal)?;
                        let ret_ty = match &cf.kind {
                            FunctionKind::Scalar { return_type, .. } => Some(return_type),
                            _ => None,
                        };
                        let pmeta = params_to_catalog_meta(&s.conn, &cf.params, ret_ty);
                        upsert_module_parameters(&s.conn, oid, &pmeta)?;
                        pockettsql_catalog::schema::save_module_columns(&s.conn, oid, &returned)?;
                        s.save_dependencies(oid, &bound)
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
            _ => unreachable!(),
        }
    }

    fn exec_select_stmt(&mut self, sel: &SelectStmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        self.check_select_disabled_clustered_indexes(sel)?;
        if sel.body.into_target().is_some() && (self.showplan_text || self.showplan_xml || self.showplan_all) {
            let (bound, _) = pockettsql_binder::binder::bind_select_into(sel, &self.conn, self)?;
            return self.emit_showplan(&bound.sql, outputs);
        }
        self.maybe_sync_dynamic_sys_views(sel)?;
        let (sel_rewritten, mstvf_temps) = match self.materialize_mstvfs_in_select(sel) {
            Err(error) if error.in_function && sel.body.into_target().is_none() => {
                // The client knows the columns before the function runs.
                if let Some(columns) = self.columns_without_functions(sel) {
                    outputs.push(ExecOutput::ResultSet(ResultSet { columns, rows: Vec::new() }));
                    if self.cold().try_depth == 0 {
                        return Err(error.with_origin(pockettsql_types::error::ErrorOrigin::Projection));
                    }
                }
                return Err(error);
            }
            result => result?,
        };
        let eff_sel = sel_rewritten.as_ref().unwrap_or(sel);
        if let Some(dest) = sel.body.into_target() {
            let result = (|| {
                let reads_other = self.reads_other_db(&Stmt::Select(eff_sel.clone()).reads());
                let dest_is_other = dest.db_name().is_some_and(|db| !db.same_name(&self.current_db_cached));
                if dest_is_other && let Some(db) = dest.db_name() {
                    self.require_cross_db_access(db)?;
                }
                if self.transaction.depth() > 0 && !self.transaction.storage_active() && !reads_other && !dest_is_other {
                    self.materialize_tx_to_sqlite()?;
                }
                self.exec_select_into(eff_sel, dest, outputs)
            })();
            self.drop_mstvf_temps(&mstvf_temps);
            result?;
            if self.transaction.depth() > 0 {
                self.transaction.mark_write();
            }
            return Ok(FlowSignal::None);
        }
        let committed = self.committed_reader(&eff_sel.table_references())?;
        let reader = committed.as_ref().unwrap_or(&self.conn);

        let planner_cfg = pockettsql_planner::PlannerConfig {
            parallel_db_path: self.instance.parallel_read_db_path(&self.current_db()),
            maxdop: eff_sel.query_hints.maxdop.unwrap_or(0) as usize,
            trancount: self.transaction.depth(),
            force_for_showplan: false,
            work_mem_bytes: self.shared.metrics.work_mem_bytes.load(Ordering::Relaxed),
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
            && self.runtime.read().skipped_rows.is_empty()
        {
            match pockettsql_planner::try_plan_and_execute(
                eff_sel,
                reader,
                self,
                planner_cfg,
            ) {
                Ok(opt) => opt,
                // The ordinary way sends the columns, and the rows before the one that fails.
                Err(e) if failed_at_run_time(&e) => None,
                Err(e) => {
                    self.drop_mstvf_temps(&mstvf_temps);
                    return Err(e);
                }
            }
        } else {
            None
        };

        let (mut rs, semantics, read_error) = if let Some(planned_rs) = rs_opt.take() {
            self.drop_mstvf_temps(&mstvf_temps);
            (planned_rs, Vec::new(), None)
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
            let rs_res = self.read_bound_query_on(&bound, committed.as_ref());
            self.drop_mstvf_temps(&mstvf_temps);
            let (rs, error) = rs_res?;
            (rs, bound.projection_semantics, error)
        };
        if read_error.is_none() {
            self.return_committed_reader(committed);
        }
        // The raw rows are internal for serialized projections.
        let document = match (&sel.for_json, &sel.for_xml) {
            (Some(_), _) => Some(("JSON_F52E2B61-18A1-11d1-B105-00805F49916B", SqlType::NVarChar(None))),
            (_, Some(fx)) if fx.type_directive => Some(("", SqlType::Xml)),
            (_, Some(_)) => Some(("XML_F52E2B61-18A1-11d1-B105-00805F49916B", SqlType::NText)),
            _ => None,
        }.map(|(name, ty)| vec![ColumnMeta::new(name, ty, true, false)]);
        // The client knows the column of the document before a row fails.
        let mut fail = |err: SqlError| {
            if let Some(columns) = document.as_ref().filter(|_| !self.cold().feeds_insert && failed_at_run_time(&err)) {
                outputs.push(ExecOutput::ResultSet(ResultSet { columns: columns.clone(), rows: Vec::new() }));
                if self.cold().try_depth == 0 {
                    return err.with_origin(pockettsql_types::error::ErrorOrigin::Projection);
                }
            }
            err
        };
        if let Some(err) = read_error.as_ref().filter(|_| document.is_some()) {
            return Err(fail(err.clone()));
        }
        let count = rs.rows.len() as u64;
        if let Some(fj) = &sel.for_json {
            if self.cold().feeds_insert {
                return Err(SqlError::new(13602, 16, 5, "The FOR JSON clause is not allowed in a INSERT statement."));
            }
            let mut rows = Vec::new();
            if count > 0 {
                rows.push(vec![SqlValue::String(format_resultset_as_json(sel, &rs, fj, &semantics).map_err(&mut fail)?)]);
            }
            rs = ResultSet {
                columns: document.unwrap_or_default(),
                rows,
            };
            // The completion counts source rows, not the single document.
            self.rowcount = count as i32;
        } else if let Some(fx) = &sel.for_xml {
            if self.cold().feeds_insert && !fx.type_directive {
                return Err(SqlError::new(6819, 16, 5, "The FOR XML clause is not allowed in a INSERT statement."));
            }
            let xml = format_resultset_as_xml(sel, &rs, fx, &semantics).map_err(&mut fail)?;
            // With TYPE the document is an ordinary value, NULL without rows.
            self.rowcount = if fx.type_directive { 1 } else { count as i32 };
            let rows = match xml {
                Some(xml) if fx.type_directive || !xml.is_empty() => vec![vec![SqlValue::String(xml)]],
                None if fx.type_directive => vec![vec![SqlValue::Null]],
                _ => Vec::new(),
            };
            rs = ResultSet { columns: document.unwrap_or_default(), rows };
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
            return Err(if self.cold().try_depth == 0 {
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
        let positioned;
        let mut position = None;
        let upd = match &upd.where_clause {
            Some(current @ Expr::CurrentOf { .. }) => {
                let target = self.update_target(upd)?;
                let mut stmt = upd.clone();
                let assigned = updated_columns(upd);
                stmt.where_clause = Some(self.current_row_condition(
                    current, written_name(&upd.target, upd.alias.as_deref(), &target), &assigned, outputs)?);
                position = Some(current);
                positioned = stmt;
                &positioned
            }
            _ => upd,
        };
        let target = self.update_target(upd)?;
        let sole = if target.planned { None } else { sole_update(upd) };
        let upd = sole.as_ref().unwrap_or(upd);
        let local = target.table.as_ref().filter(|t| t.object_id > 0);
        let names: Vec<String> = upd.assignments.iter().map(|(name, _)| name.clone()).collect();
        self.check_written_table(local, target.checked, "UPDATE", &upd.target, &names)?;
        if !target.fires_instead() {
            self.lock_written_rows(&WrittenRows {
                target: &upd.target, alias: upd.alias.as_deref(), from: &upd.from, ctes: &upd.ctes,
                filter: upd.where_clause.as_ref(), top: upd.top.as_ref(), hints: &upd.hints,
            })?;
        }
        self.announce_write(local, |s, table| s.update_mode(table, upd))?;
        let verb = std::mem::replace(&mut self.cold_mut().current_dml_verb, "UPDATE");
        let oid = std::mem::replace(&mut self.cold_mut().current_dml_target_oid, local.map(|t| t.object_id));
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
        self.cold_mut().current_dml_verb = verb;
        self.cold_mut().current_dml_target_oid = oid;
        result?;
        self.report_written_table(&target, &upd.target, outputs);
        if let Some(position) = position {
            self.current_row_written(position)?;
        }
        Ok(FlowSignal::None)
    }

    fn exec_delete_stmt(&mut self, del: &DeleteStmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        if self.showplan_text || self.showplan_xml || self.showplan_all {
            let sql = self.delete_plan_sql(del)?;
            return self.emit_showplan(&sql, outputs);
        }
        let positioned;
        let del = match &del.where_clause {
            Some(current @ Expr::CurrentOf { .. }) => {
                let target = self.delete_target(del)?;
                let mut stmt = del.clone();
                stmt.where_clause = Some(self.current_row_condition(
                    current, written_name(&del.target, del.alias.as_deref(), &target), &[], outputs)?);
                positioned = stmt;
                &positioned
            }
            _ => del,
        };
        let target = self.delete_target(del)?;
        let sole = if target.planned { None } else { sole_delete(del) };
        let del = sole.as_ref().unwrap_or(del);
        let local = target.table.as_ref().filter(|t| t.object_id > 0);
        self.check_written_table(local, target.checked, "DELETE", &del.target, &[])?;
        if !target.fires_instead() {
            self.lock_written_rows(&WrittenRows {
                target: &del.target, alias: del.alias.as_deref(), from: &del.from, ctes: &del.ctes,
                filter: del.where_clause.as_ref(), top: del.top.as_ref(), hints: &del.hints,
            })?;
        }
        let verb = std::mem::replace(&mut self.cold_mut().current_dml_verb, "DELETE");
        let oid = std::mem::replace(&mut self.cold_mut().current_dml_target_oid, local.map(|t| t.object_id));
        let result = self.with_constraint_guard(None, del.output.is_some(), outputs, |session, out| {
            session.exec_delete_rows(del, &target, out)
        });
        self.cold_mut().current_dml_verb = verb;
        self.cold_mut().current_dml_target_oid = oid;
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
        &self, table: Option<&TableMeta>, permissions: bool, action: &str, name: &ObjectName, columns: &[String],
    ) -> Result<(), SqlError> {
        let Some(table) = table else { return Ok(()) };
        self.check_table_clustered_index_enabled(table.object_id, &name.display())?;
        if permissions { self.require_named(table.object_id, action, columns) } else { Ok(()) }
    }

    fn report_written_table(&mut self, target: &WriteTarget, name: &ObjectName, outputs: &mut Vec<ExecOutput>) {
        if self.stats_io {
            let table = target.table.as_ref().map_or(name.table_name(), |t| &t.table_name).to_owned();
            self.emit_stats_io(&table, self.rowcount.max(0) as u64, outputs);
        }
    }

    /// A table has one INSTEAD OF trigger for each kind of write.
    fn check_single_instead_of(&self, trigger: &CreateTriggerStmt, schema: &str, table: i64) -> Result<(), SqlError> {
        let own = find_module(&self.conn, schema, trigger.name.table_name(), Some("TR"))?.map_or(0, |m| m.object_id);
        let writes = |event| trigger.events.contains(&event);
        if self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM __sys_fks WHERE parent_object_id = ?1
                AND (?2 AND delete_referential_action = 1 OR ?3 AND (delete_referential_action > 1 OR update_referential_action <> 0)))",
            params![table, writes(TriggerEvent::Delete), writes(TriggerEvent::Update)], |row| row.get::<_, bool>(0),
        ).map_err(|e| SqlError::internal(e.to_string()))? {
            let mut error = SqlError::new(2113, 16, 1, format!(
                "Cannot {} INSTEAD OF DELETE or INSTEAD OF UPDATE TRIGGER '{}' on table '{}'. This is  because the table has a FOREIGN KEY with cascading DELETE or UPDATE.",
                if own == 0 { "create" } else { "alter" }, trigger.name.table_name(), trigger.table.table_name()));
            error.aborts_batch = true;
            return Err(error);
        }
        let taken: (bool, bool, bool) = self.conn.query_row(
            "SELECT COALESCE(MAX(on_insert), 0), COALESCE(MAX(on_update), 0), COALESCE(MAX(on_delete), 0) FROM __sys_triggers \
             WHERE parent_object_id = ?1 AND is_instead_of = 1 AND object_id <> ?2",
            params![table, own], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).map_err(|e| SqlError::internal(e.to_string()))?;
        for (event, name, taken) in [
            (TriggerEvent::Insert, "INSERT", taken.0), (TriggerEvent::Update, "UPDATE", taken.1), (TriggerEvent::Delete, "DELETE", taken.2),
        ] {
            if taken && trigger.events.contains(&event) {
                return Err(SqlError::new(2111, 16, 1, format!(
                    "Cannot create trigger '{}' on table '{}' because an INSTEAD OF {name} trigger already exists on this object.",
                    trigger.name.table_name(), trigger.table.table_name())));
            }
        }
        Ok(())
    }

    fn exec_create_trigger_stmt(&mut self, ct: &CreateTriggerStmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        let schema = ct.name.schema_name().unwrap_or("dbo");
        let principal = self.module_principal(ct.execute_as.as_ref())?;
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
                        let oid = upsert_trigger_with_scope(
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
                        save_module_principal(&s.conn, oid, principal)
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
                        if ct.is_instead_of {
                            s.check_single_instead_of(ct, schema, parent_oid)?;
                        }
                        let oid = upsert_trigger_with_scope(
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
                        save_module_principal(&s.conn, oid, principal)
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
                ..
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
                        self.db_collation = info;
                        self.default_collation = info.name == pockettsql_types::DEFAULT_COLLATION;
                        pockettsql_types::collation::DatabaseCollation::change(info);
                        self.conn.clear_fast_stmts();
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
                self.change_database_options(&target_db, stmt, outputs)?;
                if change_tracking.is_some() || change_tracking_retention_minutes.is_some() || change_tracking_auto_cleanup.is_some() {
                    if target_db.same_name(&self.current_db()) {
                        pockettsql_catalog::set_database_change_tracking_options(
                            &self.conn,
                            &target_db,
                            *change_tracking,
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
                            &target_db,
                            *change_tracking,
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
                            self.conn.clear_fast_stmts();
                            self.conn.replace(detached, RuntimeSlot::new(Arc::clone(&self.runtime)));
                            let change = self.instance.set_live_database_encryption(&target_db, *enc_on);
                            let slot = RuntimeSlot::new(Arc::clone(&self.runtime));
                            let (_, reopened) = self.instance.open_database_connection_with_slot(
                                &target_db, slot.clone())?;
                            self.conn.replace(reopened, slot);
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
                    self.instance.set_database_options(&target_db, &[("is_encrypted".into(), i32::from(*enc_on).to_string())])?;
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
                altered,
                triggers,
                scope,
            } => {
                let disabled = !*enable;
                match scope {
                    TriggerScope::Table(tbl) => {
                        let tm = self.resolve_user_table(tbl).map_err(|error| if error.number == 208 {
                            SqlError::new(if *altered { 4902 } else { 1088 }, 16, if *altered { 1 } else { 21 }, format!(
                                "Cannot find the object \"{}\" because it does not exist or you do not have permissions.", tbl.display()))
                        } else {
                            error
                        })?;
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
                                if cnt == 0 && *altered {
                                    return Err(SqlError::new(4920, 16, 0, format!(
                                        "ALTER TABLE failed because trigger '{}' on table '{}' does not exist.", t.display(), tbl.display())));
                                }
                                if cnt == 0 {
                                    return Err(SqlError::new(1088, 16, 119, format!(
                                        "Cannot find the object \"{}\" because it does not exist or you do not have permissions.", t.display())));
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
            Stmt::CreateSequence { name, sql_type, start_with, increment_by, min_value, max_value, cycle, cache } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let shown = name.display();
                let (ty, user_type_id) = match sql_type {
                    Some(ty) => {
                        let (resolved, _) = pockettsql_catalog::resolve_sql_type_alias(&self.conn, ty)?;
                        let utid = pockettsql_catalog::schema::user_type(&self.conn, ty)?;
                        (resolved, utid)
                    }
                    None => (SqlType::BigInt, None),
                };
                let Some((low, high)) = sequence_bounds(&ty) else {
                    return Err(SqlError::new(11702, 16, 2, format!(
                        "The sequence object '{shown}' must be of data type int, bigint, smallint, tinyint, or decimal or numeric with a scale of 0, or any user-defined data type that is based on one of the above integer data types.")));
                };
                for (value, argument) in [
                    (start_with, "START WITH"),
                    (&Some(*increment_by), "INCREMENT BY"),
                    (min_value, "MINVALUE"),
                    (max_value, "MAXVALUE"),
                ] {
                    if value.is_some_and(|v| !(low..=high).contains(&v)) {
                        return Err(SqlError::new(11708, 16, 1, format!(
                            "An invalid value was specified for argument '{argument}' for the given data type.")));
                    }
                }
                let (min, max) = (min_value.unwrap_or(low), max_value.unwrap_or(high));
                check_sequence(&shown, *increment_by, min, max, cache.size())?;
                let start = start_with.unwrap_or(if *increment_by > 0 { min } else { max });
                if !(min..=max).contains(&start) {
                    return Err(SqlError::new(11703, 16, 1, format!(
                        "The start value for sequence object '{shown}' must be between the minimum and maximum value of the sequence object.")));
                }
                let state = SequenceState::new(start, *increment_by, min, max).with(*cycle, false, covered_values(*cache));
                let cache_cap = state.cache;
                self.remember_sequence(schema, name.table_name(), false);
                self.instance.create_sequence(&self.current_db(), &self.conn, (schema, name.table_name()), state, (&ty, user_type_id), cache.size())?;
                if !*cycle
                    && *cache != pockettsql_parser::SequenceCache::Off
                    && i128::from(cache_cap) > available_sequence_values(start, *increment_by, min, max)
                {
                    outputs.push(ExecOutput::info(
                        11729,
                        0,
                        1,
                        format!(
                            "The sequence object '{}' cache size is greater than the number of available values.",
                            name.table_name()
                        ),
                    ));
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropSequence { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let db = self.current_db();
                let user: Option<String> = self.conn.query_row(
                    "SELECT default_constraint_name FROM __sys_columns WHERE default_expr = ?1 COLLATE NOCASE AND object_id > 0 LIMIT 1",
                    [format!("NEXT VALUE FOR {schema}.{}", name.table_name())], |row| row.get(0),
                ).optional().map_err(|e| self.map_sqlite_err(e))?.flatten();
                if let Some(user) = user {
                    return Err(SqlError::new(3729, 16, 1, format!(
                        "Cannot DROP SEQUENCE '{}' because it is being referenced by object '{user}'.", name.display())));
                }
                self.remember_sequence(schema, name.table_name(), false);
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
            Stmt::AlterSequence { name, restart_with, increment_by, min_value, max_value, cycle, cache } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let seq_name = name.table_name();
                let shown = name.display();
                let db = self.current_db();
                let row: Option<(i64, i64, SqlType, bool)> = self.conn.query_row(
                    "SELECT sq.object_id, coalesce(sq.start_value, sq.current_value), sq.system_type_id, sq.precision, sq.is_cached
                     FROM __sys_sequences sq JOIN __sys_schemas s ON s.schema_id = sq.schema_id
                     WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                       AND sq.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![schema, seq_name],
                    |r| Ok((r.get(0)?, r.get(1)?, match r.get::<_, u8>(2)? {
                        48 => SqlType::TinyInt, 52 => SqlType::SmallInt, 56 => SqlType::Int,
                        106 | 108 => SqlType::fixed_decimal(r.get(3)?, 0, false), _ => SqlType::BigInt,
                    }, r.get::<_, i64>(4)? != 0)),
                ).optional().map_err(|e| self.map_sqlite_err(e))?;
                let (Some((oid, start, ty, was_cached)), Some(mut state)) = (row, self.instance.sequence(&db, schema, seq_name)) else {
                    return Err(SqlError::invalid_object(&shown));
                };
                let (low, high) = sequence_bounds(&ty).unwrap_or((i64::MIN, i64::MAX));
                if let Some(value) = increment_by {
                    if !(low..=high).contains(value) {
                        return Err(SqlError::new(11708, 16, 1,
                            "An invalid value was specified for argument 'INCREMENT BY' for the given data type."));
                    }
                    state.increment = *value;
                }
                if let Some(value) = min_value { state.min_val = value.unwrap_or(low); }
                if let Some(value) = max_value { state.max_val = value.unwrap_or(high); }
                if let Some(value) = cycle { state.cycle = *value; }
                if let Some(value) = cache { state.cache = covered_values(*value); }
                check_sequence(&shown, state.increment, state.min_val, state.max_val, cache.and_then(|c| c.size()))?;
                if let Some(value) = restart_with {
                    state.current = value.unwrap_or(start);
                    state.started = false;
                }
                if !(state.min_val..=state.max_val).contains(&state.current) {
                    return Err(SqlError::new(11704, 16, 1, format!(
                        "The current value '{}' for sequence object '{shown}' must be between the minimum and maximum value of the sequence object.", state.current)));
                }
                let state = SequenceState::new(state.current, state.increment, state.min_val, state.max_val)
                    .with(state.cycle, state.started, state.cache);
                self.conn.execute(
                    "UPDATE __sys_sequences SET current_value = ?1, increment_by = ?2, min_value = ?3, max_value = ?4, is_cycling = ?5, has_started = ?6,
                        start_value = ?7 WHERE object_id = ?8",
                    params![state.current, state.increment, state.min_val, state.max_val, state.cycle, state.started,
                        restart_with.flatten().unwrap_or(start), oid],
                ).map_err(|e| self.map_sqlite_err(e))?;
                if let Some(cache) = cache {
                    self.conn.execute("UPDATE __sys_sequences SET is_cached = ?1, cache_size = ?2 WHERE object_id = ?3",
                        params![*cache != pockettsql_parser::SequenceCache::Off, cache.size(), oid]).map_err(|e| self.map_sqlite_err(e))?;
                }
                let (is_cyc, cache_cap, cur_v, inc_v, min_v, max_v) = (state.cycle, state.cache, state.current, state.increment, state.min_val, state.max_val);
                self.remember_sequence(schema, seq_name, restart_with.is_some());
                self.instance.update_sequence_cache(&db, schema, seq_name, Some(state));
                let is_cached = match cache {
                    Some(c) => *c != pockettsql_parser::SequenceCache::Off,
                    None => was_cached,
                };
                if !is_cyc
                    && is_cached
                    && i128::from(cache_cap) > available_sequence_values(cur_v, inc_v, min_v, max_v)
                {
                    outputs.push(ExecOutput::info(
                        11729,
                        0,
                        1,
                        format!(
                            "The sequence object '{seq_name}' cache size is greater than the number of available values."
                        ),
                    ));
                }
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
                if self.bound_module(object)?.is_some() {
                    return Err(SqlError::new(15348, 16, 1, "Cannot transfer a schemabound object."));
                }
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
                    let oid: Option<i64> = self.conn.query_row(
                        "SELECT sq.object_id FROM __sys_sequences sq JOIN __sys_schemas s ON s.schema_id = sq.schema_id
                         WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                           AND sq.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                        params![src_schema, obj_name], |r| r.get(0),
                    ).optional().map_err(|e| self.map_sqlite_err(e))?;
                    let Some(oid) = oid else {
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
                    self.remember_sequence(src_schema, obj_name, false);
                    self.remember_sequence(target_schema, obj_name, false);
                    let state = self.instance.sequence(&db, src_schema, obj_name);
                    self.instance.update_sequence_cache(&db, src_schema, obj_name, None);
                    self.instance.update_sequence_cache(&db, target_schema, obj_name, state);
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            _ => unreachable!(),
        }
    }
}

/// The table that a statement writes, and its name in the scope of the statement.
fn written_name<'a>(name: &'a ObjectName, alias: Option<&'a str>, target: &'a WriteTarget) -> Option<(&'a TableMeta, &'a str)> {
    let table = target.table.as_ref()?;
    Some((table, if target.planned { alias.unwrap_or(name.table_name()) } else { &table.physical_name }))
}

/// Whether the statement had started when it failed.
pub(super) fn failed_at_run_time(error: &SqlError) -> bool {
    use pockettsql_types::error::ErrorOrigin;
    error.in_function
        || matches!(error.origin, ErrorOrigin::RaiseError | ErrorOrigin::Throw | ErrorOrigin::Projection)
        || matches!(error.number, 220 | 229 | 232 | 235 | 241 | 242 | 244 | 245 | 248 | 281 | 289 | 295 | 296 | 512 | 515 | 517 | 535 | 537
            | 544 | 545 | 550 | 2601 | 2627 | 2628 | 6522 | 8114 | 8115 | 8134 | 8152 | 8169
            | 3623 | 4199 | 8672 | 9400..=9499 | 9809 | 9810 | 9812 | 9818..=9820 | 9828 | 13607..=13609 | 13611..=13613 | 13621..=13625 | 13638)
        || (error.number == 8116 && matches!(error.state, 8 | 9))
        || (matches!(error.number, 214 | 536) && error.is_raised_by_a_row())
        || (error.origin == ErrorOrigin::Dml && matches!(error.number, 547 | 16917 | 16929 | 16931..=16933 | 16947))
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

impl Session {
    /// The error of a view that a statement writes and that no longer fits its tables.
    fn in_written_view(&self, stmt: &Stmt, error: SqlError) -> SqlError {
        let target = match stmt {
            Stmt::Insert(insert) => &insert.table,
            Stmt::Update(update) => &update.target,
            Stmt::Delete(delete) => &delete.target,
            _ => return error,
        };
        if !matches!(error.number, 207 | 208 | 4121) || error.in_function || error.trailing_info.is_some() {
            return error;
        }
        let Ok(batch) = parse_batch(&format!("SELECT * FROM {}", target.display())) else { return error };
        let Some(Stmt::Select(query)) = batch.statements.first() else { return error };
        match bind_select(query, &self.conn, self) {
            Err(broken) if broken.trailing_info.as_ref().is_some_and(|next| next.number == 4413) => broken,
            _ => error,
        }
    }


    /// The columns of the table that a function returns.
    fn returned_columns(
        &self, columns: &[ColumnDef], constraints: &[TableConstraint],
    ) -> Result<Vec<pockettsql_types::ColumnMeta>, SqlError> {
        let declared = pockettsql_binder::ddl::declared_columns(columns, constraints, &self.conn)?;
        declared.into_iter().zip(columns).map(|(column, written)| {
            let nullable = column.nullable.unwrap_or(true);
            let mut meta = pockettsql_types::ColumnMeta::new(column.name, column.sql_type, nullable, column.identity.is_some())
                .with_collation(column.collation.as_deref());
            meta.user_type = pockettsql_catalog::schema::user_type(&self.conn, &written.sql_type)?;
            Ok(meta)
        }).collect()
    }
}

pub(crate) fn view_columns(view: &pockettsql_parser::CreateViewStmt, mut columns: Vec<pockettsql_types::ColumnMeta>) -> Vec<pockettsql_types::ColumnMeta> {
    for (column, name) in columns.iter_mut().zip(&view.columns) {
        column.name.clone_from(name);
    }
    columns
}

/// The values of a type that a sequence can have.
fn sequence_bounds(ty: &SqlType) -> Option<(i64, i64)> {
    Some(match ty {
        SqlType::TinyInt => (0, 255),
        SqlType::SmallInt => (i64::from(i16::MIN), i64::from(i16::MAX)),
        SqlType::Int => (i64::from(i32::MIN), i64::from(i32::MAX)),
        SqlType::BigInt => (i64::MIN, i64::MAX),
        SqlType::Decimal { precision, scale: 0 } | SqlType::Numeric { precision, scale: 0 } => {
            let high = 10_i64.checked_pow(u32::from(*precision)).map_or(i64::MAX, |v| v - 1);
            (-high, high)
        }
        _ => return None,
    })
}

fn covered_values(cache: pockettsql_parser::SequenceCache) -> i64 {
    use pockettsql_parser::SequenceCache::*;
    match cache {
        Default => pockettsql_catalog::DEFAULT_SEQUENCE_CACHE,
        Size(size) => size,
        Off => 1,
    }
}

fn check_sequence(shown: &str, increment: i64, min: i64, max: i64, cache: Option<i64>) -> Result<(), SqlError> {
    let error = |number, text: String| Err(SqlError::new(number, 16, 1, text));
    if increment == 0 {
        return error(11700, format!("The increment for sequence object '{shown}' cannot be zero."));
    }
    if min >= max {
        return error(11705, format!("The minimum value for sequence object '{shown}' must be less than its maximum value."));
    }
    if i128::from(increment).unsigned_abs() > (i128::from(max) - i128::from(min)).unsigned_abs() {
        return Err(SqlError::new(11701, 16, 2, format!("The absolute value of the increment for sequence object '{shown}' must be less than or equal to the difference between the minimum and maximum value of the sequence object.")));
    }
    if cache.is_some_and(|size| size <= 0) {
        return error(11706, format!("The cache size for sequence object '{shown}' must be greater than 0."));
    }
    Ok(())
}

fn available_sequence_values(current: i64, increment: i64, min: i64, max: i64) -> i128 {
    let inc = i128::from(increment);
    if inc > 0 {
        if current > max {
            0
        } else {
            (i128::from(max) - i128::from(current)) / inc + 1
        }
    } else if inc < 0 {
        if current < min {
            0
        } else {
            (i128::from(current) - i128::from(min)) / (-inc) + 1
        }
    } else {
        0
    }
}
