use pockettsql_types::collation::Name;
use crate::transition_output::TransitionOutput;
use super::udf_vm::bind_and_run_udf;
use super::format_mstvf::*;
use super::helpers::*;
use super::*;

fn create_copy(
    conn: &Connection, dest: &ObjectName, columns: Vec<ColumnDef>, rows: &[Vec<SqlValue>],
) -> Result<(), SqlError> {
    let ct = CreateTableStmt {
        name: dest.clone(), columns, constraints: Vec::new(),
        period_system_time: None, system_versioning: false, history_table: None, partitioned_on: None, filegroup: None, text_place: false,
    };
    pockettsql_binder::ddl::create_table_with_initial_rows(conn, &ct, rows)
}

/// Whether a query reads rows and does not only list constants.
pub(super) fn reads_table(body: &pockettsql_parser::SetExpr) -> bool {
    use pockettsql_parser::{SetExpr, TableFactor};
    match body {
        SetExpr::Query(query) => query.from.iter().flat_map(|entry| std::iter::once(&entry.factor).chain(entry.joins.iter().map(|join| &join.right)))
            .any(|factor| match factor {
                TableFactor::Derived { query, .. } => reads_table(&query.body),
                TableFactor::Values { .. } => false,
                _ => true,
            }),
        SetExpr::SetOp { left, right, .. } => reads_table(left) || reads_table(right),
        SetExpr::Parenthesized(query) => reads_table(&query.body),
    }
}

pub(super) fn handles_event(t: &TriggerMeta, event: TriggerEvent) -> bool {
    !t.is_disabled && match event {
        TriggerEvent::Insert => t.on_insert,
        TriggerEvent::Update => t.on_update,
        TriggerEvent::Delete => t.on_delete,
    }
}

// SQLite RETURNING precedes storage AFTER triggers. For tables whose
// stamp is maintained by such a trigger, return the physical key instead
// and read the completed image before running logical T-SQL triggers.
pub(super) struct InsertImages {
    pub(super) returning: String,
    lookup: Option<String>,
}

impl InsertImages {
    fn new(session: &Session, meta: &TableMeta, insert: &InsertStmt) -> Result<Self, SqlError> {
        Self::for_target(session, meta, &sqlite_table_ref(&meta.physical_name), insert)
    }

    pub(super) fn for_table(session: &Session, meta: &TableMeta) -> Result<Self, SqlError> {
        let table = sqlite_table_ref(&meta.physical_name);
        let fields = session.image_columns(meta, &None::<()>, "")?.join(", ");
        if meta.columns.iter().any(|c| c.sql_type == SqlType::RowVersion) {
            let key = meta.storage_rowid()?;
            Ok(Self { returning: key.into(), lookup: Some(format!("SELECT {fields} FROM {table} WHERE {key}=?1")) })
        } else {
            Ok(Self { returning: fields, lookup: None })
        }
    }

    fn for_target(session: &Session, meta: &TableMeta, table: &str, insert: &InsertStmt) -> Result<Self, SqlError> {
        let fields = session.image_columns(meta, &insert.output, "")?.join(", ");
        if meta.columns.iter().any(|c| c.sql_type == SqlType::RowVersion) {
            let key = meta.storage_rowid()?;
            Ok(Self { returning: key.into(), lookup: Some(format!("SELECT {fields} FROM {table} WHERE {key}=?1")) })
        } else {
            Ok(Self { returning: fields, lookup: None })
        }
    }

    pub(super) fn read(&self, session: &Session, meta: &TableMeta, row: &rusqlite::Row<'_>) -> Result<Vec<SqlValue>, SqlError> {
        let decode = |image: &rusqlite::Row<'_>| {
            meta.columns.iter().enumerate().map(|(i, col)| {
                let raw = image.get_ref(i).map_err(|e| session.map_sqlite_err(e))?;
                sqlite_value_to_sql_value(raw, &col.sql_type)
            }).collect()
        };
        let Some(sql) = &self.lookup else { return decode(row); };
        let key: i64 = row.get(0).map_err(|e| session.map_sqlite_err(e))?;
        let mut stmt = session.conn.prepare_cached(sql).map_err(|e| session.map_sqlite_err(e))?;
        let mut images = stmt.query([key]).map_err(|e| session.map_sqlite_err(e))?;
        let stored = images.next().map_err(|e| session.map_sqlite_err(e))?
            .ok_or_else(|| SqlError::internal("Missing INSERT transition row."))?;
        decode(stored)
    }
}

impl Session {
    pub(crate) fn identity_range(&self, object_id: i64, col: &ColumnCatalogMeta) -> Result<pockettsql_types::IdentityRange, SqlError> {
        self.identity_range_in(object_id, col, None)
    }

    fn identity_range_in(&self, object_id: i64, col: &ColumnCatalogMeta, catalog: Option<&str>) -> Result<pockettsql_types::IdentityRange, SqlError> {
        // Acquire the writer before reading the counter. The statement
        // savepoint holds it until the physical insert advances the counter.
        let attached;
        let state = match catalog {
            Some(alias) if alias != "main" && alias != "temp" => {
                attached = format!("{}.__sys_identity_state", sqlite_ident(alias));
                &attached
            }
            _ => pockettsql_catalog::schema::identity_state_table(object_id),
        };
        let sql = format!("UPDATE {state} SET last_value=last_value WHERE object_id=?1 RETURNING last_value");
        let last: Option<i64> = retry_busy(|| self.conn.query_row(
            &sql,
            [object_id], |r| r.get(0),
        )).map_err(|e| self.map_sqlite_err(e))?;
        Ok(pockettsql_types::IdentityRange {
            ty: col.sql_type.clone(),
            base: last.unwrap_or(col.identity_seed),
            increment: col.identity_increment,
            started: last.is_some(),
        })
    }


    pub(super) fn exec_select_into(
        &mut self,
        sel: &SelectStmt,
        dest: &ObjectName,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let (bound, copied) = pockettsql_binder::binder::bind_select_into(sel, &self.conn, self)?;
        let (mut rows, failure) = match self.run_bound_query(&bound) {
            Ok(set) => (set.rows, None),
            // The server creates the table first, and a failed row does not remove it.
            Err(error) if super::stmt_dispatch::failed_at_run_time(&error) => (Vec::new(), Some(error)),
            Err(error) => return Err(error),
        };

        let mut last_identity = None;
        let mut col_defs = Vec::with_capacity(bound.columns.len());
        for (i, c) in bound.columns.iter().enumerate() {
            let identity = copied.filter(|id| id.ordinal == i).map(|id| (id.seed, id.increment));
            col_defs.push(ColumnDef {
                nullable: Some(identity.is_none() && c.nullable),
                identity,
                collation: c.collation.map(|info| info.name.to_owned()),
                user_type: c.user_type,
                ..ColumnDef::new(c.name.clone(), c.sql_type.clone())
            });
        }

        let generated = copied.filter(|identity| identity.generated);
        if let Some(identity) = generated {
            let range = pockettsql_types::IdentityRange {
                ty: bound.columns[identity.ordinal].sql_type.clone(),
                base: identity.seed,
                increment: identity.increment,
                started: false,
            };
            for (row, offset) in rows.iter_mut().zip(0..) {
                row[identity.ordinal] = coerce_value(SqlValue::BigInt(range.at(offset)?), &range.ty)?;
                last_identity = Some(range.at(offset)?);
            }
        }

        let count = i32::try_from(rows.len())
            .map_err(|_| SqlError::arithmetic_overflow("SELECT INTO row count exceeds INT."))?;
        let dest_name = dest.table_name();
        let kept = dest.parts.len() == 1 && self.keeps_new_global(dest_name)?;
        if dest.parts.len() == 1 && dest_name.starts_with("##") && !kept {
            let runtime = Arc::new(RwLock::new(SessionRuntimeInfo::new("tempdb", &self.runtime.read().login_name)));
            let (_, conn) = self.instance.open_database_connection("tempdb", runtime)?;
            create_copy(&conn, dest, col_defs, &rows)?;
        } else if dest.parts.len() == 1 && (dest_name.starts_with('#') || dest_name.starts_with('@')) {
            self.create_temp_storage(dest_name, &col_defs, &[], super::temp_alter::InitialRows::Copied(&rows))?;
        } else if let Some(dest_db) = dest.db_name().filter(|db| !db.same_name(&self.current_db())).map(str::to_owned) {
            self.require_cross_db_access(&dest_db)?;
            if self.cold().replica_boundary {
                return Err(SqlError::internal("Cross-database SELECT INTO is unsupported inside a replication boundary."));
            }
            if self.instance.resolve_database_name(&dest_db)?.is_none() {
                return Err(SqlError::new(2702, 16, 2, format!("Database '{dest_db}' does not exist.")));
            }
            self.instance.require_online(&dest_db)?;
            let own = self.current_db();
            let was_moved = self.cold().moved;
            self.switch_database_internal(&dest_db)?;
            self.cold_mut().moved = true;
            let copy_res = (|| {
                if self.transaction.depth() > 0 && !self.transaction.storage_active() {
                    self.materialize_tx_to_sqlite()?;
                }
                create_copy(&self.conn, dest, col_defs, &rows)?;
                if self.transaction.depth() > 0 {
                    self.transaction.mark_write();
                    self.transaction.mark_ddl();
                } else {
                    self.invalidate_db_schema();
                }
                Ok(())
            })();
            self.cold_mut().moved = was_moved;
            let back = self.switch_database_internal(&own);
            copy_res?;
            back?;
        } else {
            if self.transaction.depth() > 0 && !self.transaction.storage_active() {
                if self.conn.is_autocommit() && self.has_attached_dbs() {
                    self.detach_databases()?;
                }
                self.materialize_tx_to_sqlite()?;
            }
            create_copy(&self.conn, dest, col_defs, &rows)?;
        }
        if let Some(error) = failure {
            if self.transaction.depth() > 0 {
                self.transaction.mark_write();
            }
            return Err(error);
        }
        if let Some(last) = last_identity {
            self.set_last_identity(last);
        }

        self.rowcount = count;
        let count = u64::try_from(count).expect("nonnegative row count");
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count,
                is_select: false,
            });
        }
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn exec_scalar_udf_as_proc(
        &mut self,
        definition: &str,
        fn_object_id: i64,
        fn_schema: &str,
        called: &str,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if self.cold().nestlevel >= 32 {
            return Err(SqlError::new(
                217,
                16,
                1,
                "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32).",
            ));
        }
        let batch = parse_batch(definition)?;
        let Some(Stmt::CreateFunction(cf)) = batch.statements.first() else {
            return Err(SqlError::internal("Corrupt function definition in __sys_modules."));
        };
        let FunctionKind::Scalar { return_type, body } = &cf.kind else {
            return Err(SqlError::internal("Module is not a scalar function."));
        };

        let bindings = super::rpc_arguments::bind(
            &cf.name.display(), &cf.params, |p| &p.name, params, super::rpc_arguments::rpc_name,
            |_| None,
        )?;
        let mut final_raw_args = Vec::with_capacity(cf.params.len());
        for (i, dp) in cf.params.iter().enumerate() {
            bindings.check_direction(i, params, &dp.name, dp.is_output)?;
            if let Some(param) = bindings.given(i, params) {
                let (eff_ty, _) = resolve_sql_type_alias(&self.conn, &dp.sql_type)?;
                let value = coerce_value(param.value.clone(), &eff_ty)?;
                final_raw_args.push(sql_value_to_sqlite_param(&value));
            } else if let Some(def_expr) = &dp.default {
                let (eff_ty, _) = resolve_sql_type_alias(&self.conn, &dp.sql_type)?;
                let dv = self.eval_expr_typed(def_expr, Some(&eff_ty))?;
                final_raw_args.push(sql_value_to_sqlite_param(&dv));
            } else {
                let pname = dp.name.trim_start_matches('@');
                return Err(SqlError::new(
                    201,
                    16,
                    4,
                    format!(
                        "Procedure or function '{}' expects parameter '@{pname}', which was not supplied.",
                        cf.name.table_name()
                    ),
                ));
            }
        }

        let (eff_ret_ty, _) = resolve_sql_type_alias(&self.conn, return_type)?;
        let run_res = super::execution_context::inside_function(
            &self.conn,
            &self.runtime,
            fn_object_id,
            cf.execute_as.as_ref(),
            || {
                bind_and_run_udf(
                    &self.conn,
                    self.session_id,
                    &self.runtime,
                    &cf.params,
                    &final_raw_args,
                    eff_ret_ty.clone(),
                    self.cold().nestlevel + 1,
                    HashMap::new(),
                    body,
                    Some(fn_schema),
                )
            },
        );
        let (sig, _) = run_res.map_err(|error| error.in_module(Some(called.into())).inside_function())?;
        let ret_val = match sig {
            FlowSignal::Return(Some(v)) => coerce_value(v, &eff_ret_ty)?,
            _ => SqlValue::Null,
        };
        outputs.push(ExecOutput::ScalarReturn {
            sql_type: eff_ret_ty,
            value: ret_val,
        });
        outputs.push(ExecOutput::Done);
        Ok(())
    }

    /// SET inside a module or a dynamic batch lasts until it ends.
    pub(super) fn with_module_options<T>(&mut self, execute: impl FnOnce(&mut Self) -> T) -> T {
        let saved_set = (
            self.nocount,
            self.xact_abort,
            self.ansi_nulls,
            self.ansi_warnings,
            self.ansi_padding,
            self.arithabort,
            self.arithignore,
            self.concat_null_yields_null,
            self.quoted_identifier,
            self.implicit_transactions,
            self.cursor_close_on_commit,
            self.ansi_null_dflt_on,
            self.numeric_roundabort,
            self.datefirst,
            self.cold().dateformat.clone(),
            self.cold().language.clone(),
            self.lock_timeout_ms,
            self.rowcount_limit,
            self.textsize,
            self.isolation_level,
        );
        let caller_severity = std::mem::take(&mut self.cold_mut().worst_severity);
        let result = execute(self);
        self.cold_mut().ended_severity = std::mem::replace(&mut self.cold_mut().worst_severity, caller_severity);
        (
            self.nocount,
            self.xact_abort,
            self.ansi_nulls,
            self.ansi_warnings,
            self.ansi_padding,
            self.arithabort,
            self.arithignore,
            self.concat_null_yields_null,
            self.quoted_identifier,
            self.implicit_transactions,
            self.cursor_close_on_commit,
            self.ansi_null_dflt_on,
            self.numeric_roundabort,
            self.datefirst,
            self.cold_mut().dateformat,
            self.cold_mut().language,
            self.lock_timeout_ms,
            self.rowcount_limit,
            self.textsize,
            self.isolation_level,
        ) = saved_set;
        self.sync_runtime_set_options();
        result
    }

    pub(super) fn run_user_procedure(
        &mut self,
        definition: &str,
        params: &[RpcParam],
        proc_object_id: i64,
        proc_schema: &str,
        called: &str,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if self.cold().nestlevel >= 32 {
            return Err(SqlError::new(
                217,
                16,
                1,
                "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32).",
            ));
        }
        use crate::engine::BoundSignature;
        let key = self.signature_key(Some(proc_object_id), definition, "");
        let (batch, cached) = match self.shared.pdef_cache.signature(&key) {
            Some(BoundSignature::Procedure(batch)) => (batch, true),
            _ => (Arc::new(parse_batch(definition)?), false),
        };
        let Some(Stmt::CreateProcedure(cp)) = batch.statements.first() else {
            return Err(SqlError::internal("Corrupt stored procedure definition in __sys_modules."));
        };

        let procedure = cp.name.table_name();
        let missing = |name: &str| SqlError::new(
            201, 16, 4, format!("Procedure or function '{procedure}' expects parameter '@{}', which was not supplied.",
                name.trim_start_matches('@')),
        );
        let bindings = super::rpc_arguments::bind(
            procedure, &cp.params, |p| &p.name, params, super::rpc_arguments::rpc_name,
            |p| (p.default.is_none() && !p.is_cursor && p.table_type.is_none()).then(|| missing(&p.name)),
        )?;
        let mut proc_vars: HashMap<String, (SqlType, SqlValue)> = HashMap::new();
        let mut proc_cursor_vars: HashMap<String, Option<CursorState>> = HashMap::new();
        let mut tvp_payloads: Vec<(String, ObjectName, Option<&RpcParam>)> = Vec::new();
        for (idx, p) in cp.params.iter().enumerate() {
            bindings.check_direction(idx, params, &p.name, p.is_output)?;
            if p.is_cursor {
                proc_cursor_vars.insert(p.name.name_key(), None);
                continue;
            }
            let provided = bindings.given(idx, params);

            if let Some(tt_obj) = &p.table_type {
                if let Some(alias_ty) = self.resolve_alias_obj(tt_obj)? {
                    let val = match provided {
                        Some(rp) => super::rpc_arguments::input(rp, &alias_ty, cached)?,
                        None => match &p.default {
                            Some(def_expr) => self.eval_expr_typed(def_expr, Some(&alias_ty))?,
                            None => {
                                return Err(missing(&p.name));
                            }
                        },
                    };
                    proc_vars.insert(p.name.name_key(), (alias_ty, val));
                    continue;
                }
                tvp_payloads.push((p.name.clone(), tt_obj.clone(), provided));
                continue;
            }

            let val = match provided {
                Some(rp) => super::rpc_arguments::input(rp, &p.sql_type, cached)?,
                None => {
                    if let Some(def_expr) = &p.default {
                        self.eval_expr_typed(def_expr, Some(&p.sql_type))?
                    } else {
                        return Err(missing(&p.name));
                    }
                }
            };
            proc_vars.insert(p.name.name_key(), (p.sql_type.clone(), val));
        }

        if !cached && !self.transaction.schema_changed() {
            self.shared.pdef_cache.publish_signature(key, BoundSignature::Procedure(Arc::clone(&batch)));
        }
        let tables = self.enter_table_scope();
        for (name, table_type, argument) in tvp_payloads {
            if let Err(error) = self.bind_table_parameter(&name, &table_type, argument) {
                self.leave_table_scope(tables);
                return Err(error);
            }
        }

        let cursor_params: Vec<String> = proc_cursor_vars.keys().cloned().collect();
        let cursors = self.enter_cursor_scope(proc_cursor_vars);

        std::mem::swap(&mut self.cold_mut().vars, &mut proc_vars);
        self.hoist_declares(&cp.body);
        self.cold_mut().nestlevel += 1;
        self.cold_mut().proc_stack.push(cp.name.table_name().to_string());
        self.cold_mut().proc_id_stack.push(proc_object_id);
        self.runtime.write().proc_id = proc_object_id;
        let prev_chain = self.cold_mut().ownership_chain_schema.replace(proc_schema.to_string());
        let prev_scope_id = self.cold_mut().scope_identity.take();
        let entry_trancount = self.transaction.depth();
        let caller = self.cold_mut().module_name.replace(called.into());
        let schema = self.cold_mut().module_schema.replace(proc_schema.into());
        let exec_res = self.enter_module_users(proc_object_id, cp.execute_as.as_ref()).and_then(|users| {
            let result = self.with_module_options(|session| {
                session.check_procedure(definition, cp, called)?;
                let prev_froid = std::mem::replace(&mut session.cold_mut().froid_in_scope, false);
                let r = session.exec_stmt_list(&cp.body, outputs);
                session.cold_mut().froid_in_scope = prev_froid;
                r
            });
            self.leave_module_users(users);
            result
        });
        let severity = self.cold().ended_severity;
        self.cold_mut().ownership_chain_schema = prev_chain;
        self.cold_mut().module_name = caller;
        self.cold_mut().module_schema = schema;
        self.cold_mut().proc_id_stack.pop();
        self.runtime.write().proc_id = *self.cold().proc_id_stack.last().unwrap_or(&0);
        self.cold_mut().proc_stack.pop();
        self.cold_mut().nestlevel -= 1;
        let proc_out_cursor_vars = self.leave_cursor_scope(cursors, &cursor_params);
        self.leave_table_scope(tables);
        std::mem::swap(&mut self.cold_mut().vars, &mut proc_vars);
        self.cold_mut().scope_identity = prev_scope_id;

        let sig = exec_res?;
        if let FlowSignal::Goto(label) = sig {
            return Err(SqlError::new(
                133,
                15,
                1,
                format!(
                    "A GOTO statement references the label '{label}' but the label has not been declared."
                ),
            ));
        }
        for (idx, p) in cp.params.iter().enumerate() {
            // A formal OUTPUT parameter may be supplied as input only.
            // Do not shift later positional outputs into its caller slot.
            if !bindings.position(idx).is_some_and(|pos| params[pos].is_output) {
                continue;
            }
            if p.is_cursor && p.is_output {
                if let Some(Some(cs)) = proc_out_cursor_vars.get(&p.name.name_key()) {
                    self.cold_mut().cursor_output_handoff
                        .insert(format!("@{}", p.name.to_ascii_lowercase()), cs.clone());
                }
                continue;
            }
            if p.is_output {
                let (ty, val) = proc_vars
                    .get(&p.name.name_key())
                    .cloned()
                    .unwrap_or_else(|| (p.sql_type.clone(), SqlValue::Null));
                outputs.push(ExecOutput::ReturnValue {
                    name: format!("@{}", p.name),
                    sql_type: ty,
                    value: val,
                });
            }
        }
        let rc = match sig {
            FlowSignal::Return(Some(SqlValue::Int(status))) => status,
            FlowSignal::Return(Some(SqlValue::Null)) => 0,
            FlowSignal::Return(Some(_)) => return Err(SqlError::internal("Expected an INT procedure status.")),
            _ if severity > 10 => 10 - i32::from(severity),
            _ => 0,
        };
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(rc),
        });
        self.check_execution_depth(entry_trancount)
    }

    pub(super) fn has_active_triggers(&self, obj: &ObjectName, ev: TriggerEvent) -> Result<Option<TableMeta>, SqlError> {
        let tbl = obj.table_name();
        if self.is_foreign(obj) || tbl.starts_with('#') || tbl.starts_with('@') {
            return Ok(None);
        }
        let Ok(meta) = self.resolve_user_table(obj) else {
            return Ok(None);
        };
        if meta.object_id <= 0 {
            return Ok(None);
        }
        Ok(self.table_has_triggers(&meta, ev)?.then_some(meta))
    }

    pub(super) fn table_has_triggers(&self, meta: &TableMeta, ev: TriggerEvent) -> Result<bool, SqlError> {
        if self.cold().finds_bad_row || meta.object_id <= 0 {
            return Ok(false);
        }
        Ok(self.triggers_for_table_cached(meta.object_id)?.iter()
            .any(|t| !t.is_instead_of && !self.calls_itself(t.object_id) && handles_event(t, ev)))
    }

    /// A trigger does not run for its own writes, also not for those of a
    /// procedure that it calls. It runs again if another trigger comes between, or
    /// if the database has the option RECURSIVE_TRIGGERS.
    fn calls_itself(&self, trigger: i64) -> bool {
        self.cold().active_trigger_stack.last().is_some_and(|(active, _)| *active == trigger)
            && !self.instance.database_options.is_on(&self.current_db_cached, "is_recursive_triggers_on")
    }

    /// An INSTEAD OF trigger does not run for the write that it makes itself, and
    /// for those of the AFTER triggers of the same table. It cannot run again
    /// for a trigger of another table.
    fn runs_instead(&self, trigger: i64, table: i64) -> Result<bool, SqlError> {
        let Some(at) = self.cold().active_trigger_stack.iter().rposition(|(active, _)| *active == trigger) else { return Ok(true) };
        let own = self.triggers_for_table_cached(table)?;
        if self.cold().active_trigger_stack[at + 1..].iter().all(|(active, _)| own.iter().any(|t| t.object_id == *active)) {
            return Ok(false);
        }
        Err(SqlError::new(570, 16, 1, "INSTEAD OF triggers do not support direct recursion. The trigger execution failed."))
    }

    /// The object belongs to another database.
    pub(super) fn is_foreign(&self, obj: &ObjectName) -> bool {
        obj.db_name().is_some_and(|db| !db.same_name(&self.current_db_cached))
    }

    pub(super) fn resolve_instead_of_target(
        &self,
        obj: &ObjectName,
        ev: TriggerEvent,
    ) -> Result<Option<(TableMeta, Vec<pockettsql_catalog::TriggerMeta>)>, SqlError> {
        let syn_storage;
        let eff = match self.resolve_synonym_obj(obj)? {
            Some(s) => {
                syn_storage = s;
                &syn_storage
            }
            None => obj,
        };
        let tbl = eff.table_name();
        if self.is_foreign(eff) || tbl.starts_with('#') || tbl.starts_with('@') {
            return Ok(None);
        }
        let meta_opt = if let Ok(tm) = self.resolve_user_table(eff) {
            if tm.object_id > 0 { Some(tm) } else { None }
        } else {
            let schema = eff.schema_name().unwrap_or("dbo");
            let vm_opt = self.find_module_cached(schema, tbl, Some("V"))?.or_else(|| {
                if eff.schema_name().is_none() {
                    self.find_module_cached("dbo", tbl, Some("V")).ok().flatten()
                } else {
                    None
                }
            });
            if let Some(vm) = vm_opt {
                let batch = parse_batch(&vm.definition)?;
                if let Some(Stmt::CreateView(cv)) = batch.statements.first() {
                    let bound = bind_select(
                        &pockettsql_binder::binder::module_query(&cv.query, &cv.name, &self.conn, self), &self.conn, self)?;
                    let cols: Vec<ColumnCatalogMeta> = bound
                        .columns
                        .into_iter()
                        .enumerate()
                        .map(|(i, c)| {
                            let cname = cv.columns.get(i).cloned().unwrap_or(c.name);
                            ColumnCatalogMeta {
                                column_id: (i + 1) as i32,
                                name: cname,
                                sql_type: c.sql_type,
                                nullable: c.nullable,
                                is_identity: c.is_identity,
                                identity_seed: 1,
                                identity_increment: 1,
                                is_primary_key: false,
                                is_computed: false,
                                default_expr: None,
                                collation_name: c.collation.map(|info| info.name.to_owned()),
                                masking_function: None,
                                period: None,
                                hidden: false,
                                rowguid: false,
                                user_type: c.user_type,
                            }
                        })
                        .collect();
                    Some(TableMeta {
                        object_id: vm.object_id,
                        schema_id: vm.schema_id,
                        schema_name: vm.schema_name,
                        table_name: vm.name,
                        physical_name: String::new(),
                        filegroup: "PRIMARY".into(),
                        columns: cols,
                        counts_identity: false,
                        versioning: Default::default(),
                    })
                } else {
                    None
                }
            } else {
                None
            }
        };
        let Some(meta) = meta_opt else {
            return Ok(None);
        };
        let mut trigs = Vec::new();
        for t in find_triggers_for_table(&self.conn, meta.object_id)? {
            if t.is_instead_of && handles_event(&t, ev) && self.runs_instead(t.object_id, meta.object_id)? {
                trigs.push(t);
            }
        }
        if trigs.is_empty() {
            Ok(None)
        } else {
            Ok(Some((meta, trigs)))
        }
    }

    fn insert_row_limit(&mut self, ins: &InsertStmt, len: usize) -> Result<usize, SqlError> {
        let total = i64::try_from(len).map_err(|_| SqlError::internal("Too many rows."))?;
        let mut keep = total;
        if let Some(top) = &ins.top {
            let value = self.eval_expr_typed(&top.expr, None)?;
            keep = value.top_count(top.percent.then_some(total))?;
        }
        if ins.top.is_none() && self.rowcount_limit > 0 {
            keep = keep.min(self.rowcount_limit);
        }
        Ok(len.min(usize::try_from(keep).map_err(|_| SqlError::internal("Invalid TOP count."))?))
    }

    pub(super) fn exec_insert_with_triggers(
        &mut self,
        ins: &InsertStmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        pockettsql_binder::binder::validate_insert_output(ins)?;
        let mut owned_sel_ins: Option<InsertStmt> = None;
        let mut mstvf_temps_ins = Vec::new();
        if let pockettsql_parser::InsertSource::Select(sel) = &ins.source {
            let (rw, temps) = self.materialize_mstvfs_in_select(sel)?;
            mstvf_temps_ins = temps;
            if let Some(rsel) = rw {
                let mut cp = ins.clone();
                cp.source = pockettsql_parser::InsertSource::Select(Box::new(rsel));
                owned_sel_ins = Some(cp);
            }
        }
        let ins = owned_sel_ins.as_ref().unwrap_or(ins);
        let ins_res = self.dispatch_insert_source(ins, outputs);
        self.drop_mstvf_temps(&mstvf_temps_ins);
        ins_res
    }

    fn dispatch_insert_source(&mut self, ins: &InsertStmt, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let Some((meta, triggers)) = self.resolve_instead_of_target(&ins.table, TriggerEvent::Insert)? else {
            return self.exec_insert_with_triggers_inner(ins, outputs);
        };
        pockettsql_binder::binder::validate_write_columns(ins.columns.iter())?;
        let projection = TransitionOutput::for_trigger(self, ins.output.as_ref(), &meta, TriggerEvent::Insert, &ins.table.display(), None)?;
        let rows = if let pockettsql_parser::InsertSource::Exec(ex) = &ins.source {
            let mut produced = Vec::new();
            self.run_exec_stmt(ex, &mut produced)?;
            let mut rows = Vec::new();
            for output in produced {
                let ExecOutput::ResultSet(rs) = output else { continue; };
                let bound = pockettsql_binder::binder::bind_row_transition(ins, &meta, &rs.columns, &self.conn, self)?;
                let mut stmt = self.conn.prepare(&bound.sql).map_err(|e| self.map_sqlite_err(e))?;
                for row in rs.rows {
                    if row.len() != bound.width {
                        return Err(SqlError::internal("Inconsistent INSERT EXEC transition width."));
                    }
                    let args = row.iter().chain(&bound.diagnostics).map(sql_value_to_sqlite_param);
                    let mut result = stmt.query(rusqlite::params_from_iter(args)).map_err(|e| self.map_sqlite_err(e))?;
                    let image = result.next().map_err(|e| self.map_sqlite_err(e))?
                        .ok_or_else(|| SqlError::internal("Missing INSERT EXEC transition row."))?;
                    let mut values = Vec::with_capacity(meta.columns.len());
                    for (i, col) in meta.columns.iter().enumerate() {
                        let raw = image.get_ref(i).map_err(|e| self.map_sqlite_err(e))?;
                        values.push(sqlite_value_to_sql_value(raw, &col.sql_type)?);
                    }
                    rows.push(values);
                }
            }
            rows.truncate(self.insert_row_limit(ins, rows.len())?);
            rows
        } else {
            let source = pockettsql_binder::binder::bind_insert_transition(ins, &meta, &self.conn, self)?;
            self.run_bound_query(&source)?.rows
        };
        if let Some(out) = projection {
            out.emit(self, &rows, &[], &[], outputs)?;
        }
        self.count_after(rows.len(), outputs, |s, out| s.run_trigger_list(&meta, triggers, &rows, &[], true, out))
    }

    pub(super) fn identity_insert_key(&self, table: &TableMeta, alias: Option<&str>) -> Result<String, SqlError> {
        let db = match alias {
            _ if table.object_id < 0 => "tempdb".to_owned(),
            None | Some("main") => self.current_db_lower.to_string(),
            Some(name) => self.attached_dbs.borrow().as_deref()
                .and_then(|m| m.iter().find(|(_, (a, _))| a.as_str() == name).map(|(k, _)| k.clone()))
                .ok_or_else(|| SqlError::invalid_object(&table.table_name))?,
        };
        Ok(format!("{}.{}.{}#{}", db, table.schema_name.to_ascii_lowercase(),
            table.table_name.name_key(), table.object_id))
    }

    pub(crate) fn validate_identity_insert(&self, table: &TableMeta, columns: &[String]) -> Result<(), SqlError> {
        self.validate_identity_in(table, columns, None)
    }

    /// OUTPUT INTO gives an identity value also while IDENTITY_INSERT is ON.
    pub(super) fn validate_output_identity(&self, table: &TableMeta, columns: &[String]) -> Result<(), SqlError> {
        if !table.columns.iter().any(|c| c.is_identity && columns.iter().any(|name| name.same_name(&c.name))) {
            return Ok(());
        }
        self.validate_identity_insert(table, columns)
    }

    fn validate_identity_in(&self, table: &TableMeta, columns: &[String], alias: Option<&str>) -> Result<(), SqlError> {
        let Some(id) = table.columns.iter().find(|c| c.is_identity) else { return Ok(()) };
        if !columns.iter().any(|name| name.same_name(&id.name)) {
            if self.cold().identity_insert_table.is_some()
                && self.cold().identity_insert_table == Some(self.identity_insert_key(table, alias)?)
            {
                return Err(SqlError::new(545, 16, 1, format!(
                    "Explicit value must be specified for identity column in table '{}' either when IDENTITY_INSERT is set to ON or when a replication user is inserting into a NOT FOR REPLICATION identity column.",
                    table.table_name)));
            }
        } else {
            let key = self.identity_insert_key(table, alias)?;
            if self.cold().identity_insert_table.as_deref() != Some(key.as_str()) {
                return Err(SqlError::new(544, 16, 1, format!(
                    "Cannot insert explicit value for identity column in table '{}' when IDENTITY_INSERT is set to OFF.",
                    table.table_name
                )));
            }
        }
        Ok(())
    }

    /// The server converts the rows of EXECUTE before it inserts them, with one
    /// message for every value that does not fit the type of its column.
    fn executed_row_error(
        &self, target: &pockettsql_binder::binder::BoundOutputInto, args: &[rusqlite::types::Value], error: rusqlite::Error,
    ) -> SqlError {
        use pockettsql_types::error::ErrorOrigin;
        for (value, source, column) in &target.conversions {
            let converted = self.conn.prepare(&format!("SELECT {value}")).and_then(|mut stmt| {
                let used = stmt.parameter_count().min(args.len());
                stmt.query_row(rusqlite::params_from_iter(&args[..used]), |_| Ok(()))
            });
            let Err(e) = converted else { continue };
            let fault = self.map_sqlite_err(e);
            return match fault.number {
                8152 => fault.with_origin(ErrorOrigin::ExecutedRow),
                210 | 220..=295 | 517 | 8114 | 8115 | 8169 | 8170 => SqlError::new(8114, 16, 1, format!(
                    "Error converting data type {} to {}.", if source.is_decimal() && !matches!(source, SqlType::Money | SqlType::SmallMoney) {
                        "numeric"
                    } else {
                        source.sql_server_name()
                    }, column.sql_server_name())).with_origin(ErrorOrigin::ExecutedRow),
                _ => fault,
            };
        }
        self.map_sqlite_err(error)
    }

    fn index_count(&self, table: i64) -> Result<i64, SqlError> {
        self.conn.query_row("SELECT COUNT(*) FROM __sys_indexes WHERE object_id = ?1", [table], |row| row.get(0))
            .map_err(|e| self.map_sqlite_err(e))
    }

    pub(super) fn exec_insert_with_triggers_inner(
        &mut self,
        ins: &InsertStmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let target = pockettsql_binder::binder::BindContext::new(&self.conn, self)
            .resolve_insert_target(&ins.table)?;
        if let Some(at) = target.table.columns.iter().find(|c| c.is_identity)
            .and_then(|id| ins.columns.iter().position(|name| name.same_name(&id.name)))
        {
            if ins.table.table_name().starts_with('@') {
                return Err(SqlError::new(1077, 16, 1, "INSERT into an identity column not allowed on table variables."));
            }
            if let pockettsql_parser::InsertSource::Values(rows) = &ins.source
                && rows.iter().any(|row| matches!(row.get(at), Some(Expr::Default | Expr::Null)))
            {
                return Err(SqlError::new(339, 16, 1, "DEFAULT or NULL are not allowed as explicit identity values."));
            }
        }
        // A row with too many values gives its own error.
        let fits = |rows: &Vec<Vec<Expr>>| rows.iter().all(|row| row.len() < target.table.columns.iter().filter(|c| !c.is_computed && !c.hidden).count());
        if !ins.columns.is_empty() || !matches!(&ins.source, pockettsql_parser::InsertSource::Values(rows) if !fits(rows)) {
            self.validate_identity_in(&target.table, &ins.columns, target.attached_catalog.as_deref())?;
        }
        let meta_opt = self.has_active_triggers(&ins.table, TriggerEvent::Insert)?;

        if let pockettsql_parser::InsertSource::Exec(exec_stmt) = &ins.source {
            pockettsql_binder::binder::validate_write_columns(ins.columns.iter())?;
            if self.cold().feeds_insert {
                return Err(SqlError::new(8164, 16, 1, "An INSERT EXEC statement cannot be nested."));
            }
            let tmeta = target.table;
            let mut proc_outputs = Vec::new();
            let indexes = self.index_count(tmeta.object_id)?;
            let result = self.with_trancount(TranCount::Execute(i32::from(self.transaction.depth() == 0)),
                |s| {
                    s.cold_mut().feeds_insert = true;
                    s.cold_mut().fetch_result_indices.clear();
                    let result = s.run_exec_stmt(exec_stmt, &mut proc_outputs);
                    s.cold_mut().feeds_insert = false;
                    s.cold_mut().source_failed = result.is_err();
                    result
                });
            let fetch_indices = std::mem::take(&mut self.cold_mut().fetch_result_indices);
            // The caller sees the messages before the row count.
            outputs.extend(proc_outputs.iter()
                .filter(|o| matches!(o, ExecOutput::Error(_) | ExecOutput::Message(_))).cloned());
            result?;
            let after = pockettsql_binder::binder::BindContext::new(&self.conn, self).resolve_insert_target(&ins.table)?.table;
            let shape = |c: &pockettsql_catalog::ColumnCatalogMeta| (c.name.clone(), c.sql_type.clone(), c.nullable);
            if !after.columns.iter().map(shape).eq(tmeta.columns.iter().map(shape)) || self.index_count(tmeta.object_id)? != indexes {
                return Err(SqlError::new(556, 16, 3,
                    "INSERT EXEC failed because the stored procedure altered the schema of the target table."));
            }
            let mut batches = Vec::new();
            let mut total = 0usize;
            for (idx, output) in proc_outputs.into_iter().enumerate() {
                let (ExecOutput::ResultSet(rs) | ExecOutput::Unfinished(rs)) = output else { continue; };
                if rs.rows.iter().any(|row| row.len() != rs.columns.len()) {
                    return Err(SqlError::internal("INSERT EXEC received inconsistent result metadata."));
                }
                let from_fetch = fetch_indices.contains(&idx);
                // Bind each result independently, even an empty one. Later result
                // sets may have the same width but different conversion rules.
                let target = pockettsql_binder::binder::bind_row_insert(
                    &ins.table, &ins.columns, &rs.columns, &self.conn, self)
                    .map_err(|mut e| {
                        if !matches!(e.number, 213 | 257) { return e }
                        if e.number == 213 && from_fetch {
                            e.state = 9;
                        }
                        // The statement has run already, so TRY catches the error.
                        self.rowcount = 0;
                        e.leaves_execution_scope().with_origin(pockettsql_types::error::ErrorOrigin::ExecutedRow)
                    })?;
                total = total.checked_add(rs.rows.len()).ok_or_else(|| SqlError::internal("Too many rows."))?;
                batches.push((target, rs.rows));
            }
            let keep = self.insert_row_limit(ins, total)?;
            let rowcount = i32::try_from(keep).map_err(|_| SqlError::arithmetic_overflow("INSERT EXEC row count exceeds INT."))?;
            let range = batches.first().filter(|_| keep > 0)
                .and_then(|(target, _)| target.generated_identity.as_deref())
                .map(|(oid, id)| self.identity_range_in(*oid, id, target.attached_catalog.as_deref())).transpose()?;
            let identity = tmeta.columns.iter().position(|c| c.is_identity);
            let mut last_id = None;
            let mut full_rows = Vec::new();
            let mut written = 0i64;
            let mut skipped = 0i32;
            let capture = meta_opt.as_ref().map(|meta| InsertImages::new(self, meta, ins)).transpose()?;
            let returning = if let Some(images) = &capture {
                images.returning.clone()
            } else if let Some(pos) = identity {
                sqlite_ident(&tmeta.columns[pos].name)
            } else {
                "1".into()
            };
            for (target, rows) in batches {
                let sql = format!("{} RETURNING {returning}", target.sql);
                let mut stmt = self.conn.prepare(&sql).map_err(|e| self.map_sqlite_err(e))?;
                for row in rows {
                    if written == i64::from(rowcount) { break; }
                    let generated = range.as_ref().map(|r| r.at(written).map(SqlValue::BigInt)).transpose()?;
                    let args: Vec<_> = row.iter().chain(&target.diagnostics).chain(&generated).map(sql_value_to_sqlite_param).collect();
                    let mut result = stmt.query(rusqlite::params_from_iter(&args)).map_err(|e| self.map_sqlite_err(e))?;
                    written += 1;
                    // A key with IGNORE_DUP_KEY can skip the row.
                    let Some(inserted) = result.next().map_err(|e| self.executed_row_error(&target, &args, e))? else {
                        skipped += 1;
                        continue;
                    };
                    if let Some(images) = &capture {
                        let values = images.read(self, &tmeta, inserted)?;
                        if let Some(pos) = identity {
                            last_id = values[pos].as_i64()?;
                        }
                        full_rows.push(values);
                    } else if let Some(pos) = identity {
                        let raw = inserted.get_ref(0).map_err(|e| self.map_sqlite_err(e))?;
                        last_id = sqlite_value_to_sql_value(raw, &tmeta.columns[pos].sql_type)?.as_i64()?;
                    }
                    if result.next().map_err(|e| self.map_sqlite_err(e))?.is_some() {
                        return Err(SqlError::internal("Unexpected extra INSERT EXEC row."));
                    }
                }
            }
            if let Some(id) = last_id {
                self.set_last_identity(id);
            } else if identity.is_none() {
                self.clear_insert_identity();
            }
            let written = usize::try_from(rowcount - skipped).unwrap_or(0);
            return self.count_after(written, outputs, |session, outputs| {
                let Some(meta) = meta_opt else { return Ok(()) };
                let all_cols: Vec<String> = meta.columns.iter().map(|c| c.name.clone()).collect();
                session.fire_triggers(&meta, TriggerEvent::Insert, &full_rows, &[], &all_cols, true, outputs)
            });
        }

        let mut generated_identity = None;
        let mut explicit_id_col = None;
        let has_triggers = meta_opt.is_some();
        let resolved = target.table;
        let target_sql = target.sql;
        if let Some(id_col) = resolved.columns.iter().find(|c| c.is_identity)
        {
            if ins.columns.iter().any(|c| c.same_name(&id_col.name)) {
                explicit_id_col = Some(id_col.clone());
            } else if resolved.custom_identity().is_some() {
                if self.has_staged_ops() {
                    self.materialize_tx_to_sqlite()?;
                }
                generated_identity = Some((id_col.name.clone(), self.identity_range_in(resolved.object_id, id_col, target.attached_catalog.as_deref())?));
            }
        }

        let has_non_persisted_computed = self.has_non_persisted_computed(&resolved)?;
        let identity = generated_identity.as_ref().map(|(name, range)| (name.as_str(), range));
        let meta_opt = meta_opt.or_else(|| (ins.output.is_some() && resolved.columns.iter()
            .any(|c| c.sql_type == SqlType::RowVersion)).then_some(resolved));
        let mut plain;
        let (projection, input) = if let Some(meta) = &meta_opt && let Some(out) = &ins.output {
            let projection = if has_triggers {
                TransitionOutput::for_trigger(self, Some(out), meta, TriggerEvent::Insert, &ins.table.display(), None)?
            } else {
                Some(TransitionOutput::bind(self, out, meta, None, Some(TriggerEvent::Insert), None, None)?)
            };
            plain = ins.clone();
            plain.output = None;
            (projection, &plain)
        } else {
            (None, ins)
        };
        let mut bound = bind_insert_with_identity(input, &self.conn, self, identity)?;
        let spool_temp = self.spool_insert_if_needed(has_non_persisted_computed, &mut bound)?;
        let exec_res = (|| -> Result<(), SqlError> {
            let Some(meta) = meta_opt else {
                self.run_bound_write_capturing_identity(&bound, outputs, explicit_id_col.as_ref())?;
                if !bound.track_identity {
                    self.clear_insert_identity();
                } else if let Some((_, range)) = &generated_identity && self.rowcount > 0
                    && !bound.output_into.as_ref().is_some_and(|target| target.generates_identity)
                {
                    self.set_last_identity(range.at(i64::from(self.rowcount) - 1)?);
                }
                return Ok(());
            };
            let capture = InsertImages::for_target(self, &meta, &target_sql, ins)?;
            let sql_with_ret = format!("{} RETURNING {}", bound.sql, capture.returning);
            let sqlite_params: Vec<rusqlite::types::Value> = bound
                .params
                .iter()
                .map(sql_value_to_sqlite_param)
                .collect();
            let inserted_rows = {
                let mut stmt = self
                    .conn
                    .prepare(&sql_with_ret)
                    .map_err(|e| self.map_sqlite_err(e))?;
                let mut rows_iter = stmt
                    .query(rusqlite::params_from_iter(sqlite_params.iter()))
                    .map_err(|e| self.map_sqlite_err(e))?;
                let mut rows = Vec::new();
                while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err_for_write(e, &bound))? {
                    rows.push(capture.read(self, &meta, row)?);
                }
                rows
            };
            let count = inserted_rows.len() as u64;
            self.rowcount = count as i32;
            let output_id = if let Some(out) = projection {
                out.emit(self, &inserted_rows, &[], &[], outputs)?
            } else {
                None
            };
            if let Some(pos) = meta.columns.iter().position(|c| c.is_identity) {
                if let Some(row) = inserted_rows.last() {
                    let source_id = row[pos].as_i64()?.ok_or_else(|| SqlError::internal("Missing inserted identity."))?;
                    self.set_last_identity(output_id.unwrap_or(source_id));
                }
            } else {
                self.clear_insert_identity();
            }
            if has_triggers {
                let all_cols: Vec<String> = meta.columns.iter().map(|c| c.name.clone()).collect();
                let listed = !matches!(&ins.source, pockettsql_parser::InsertSource::Select(query) if reads_table(&query.body));
                self.fire_triggers(&meta, TriggerEvent::Insert, &inserted_rows, &[], &all_cols, listed, outputs)?;
            }
            if !self.nocount {
                outputs.push(ExecOutput::RowCount {
                    count,
                    is_select: false,
                });
            }
            Ok(())
        })();
        if let Some(temp_ident) = spool_temp {
            let _ = self.conn.execute_batch(&format!("DROP TABLE IF EXISTS temp.{temp_ident}"));
        }
        exec_res
    }

    pub(super) fn run_bulk_instead_of_insert(
        &mut self,
        meta: &TableMeta,
        target_cols: &[String],
        rows: &[Vec<SqlValue>],
        triggers: Vec<TriggerMeta>,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let col_positions: Vec<Option<usize>> = meta
            .columns
            .iter()
            .map(|c| target_cols.iter().position(|name| name.same_name(&c.name)))
            .collect();
        let full_rows: Vec<Vec<SqlValue>> = rows
            .iter()
            .map(|row| {
                meta.columns
                    .iter()
                    .zip(&col_positions)
                    .map(|(col, pos)| match pos.and_then(|i| row.get(i)) {
                        Some(val) if !matches!(val, SqlValue::Null) => {
                            coerce_value(val.clone(), &col.sql_type)
                        }
                        _ => Ok(SqlValue::Null),
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.rowcount = i32::try_from(full_rows.len())
            .map_err(|_| SqlError::arithmetic_overflow("bulk row count"))?;
        self.run_trigger_list(meta, triggers, &full_rows, &[], true, outputs)
    }

    pub(crate) fn bulk_insert_rows_with_triggers(
        &mut self,
        tm: &TableMeta,
        col_names: &[String],
        rows: &[Vec<SqlValue>],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let count = i32::try_from(rows.len())
            .map_err(|_| SqlError::arithmetic_overflow("bulk row count"))?;
        let prev_oid = self.cold_mut().current_dml_target_oid.replace(tm.object_id);
        let res = self.with_write_scope(true, outputs, |session, out| {
            let inserted_rows = session.insert_rows_into_physical_capturing(tm, col_names, rows)?;
            session.rowcount = count;
            session.fire_triggers_for_event(tm, TriggerEvent::Insert, &inserted_rows, &[], out)
        });
        self.cold_mut().current_dml_target_oid = prev_oid;
        res
    }

    pub(crate) fn fire_triggers_for_event(
        &mut self,
        meta: &TableMeta,
        ev: TriggerEvent,
        inserted_rows: &[Vec<SqlValue>],
        deleted_rows: &[Vec<SqlValue>],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let default_cols: Vec<String> = if ev == TriggerEvent::Insert {
            meta.columns.iter().map(|c| c.name.clone()).collect()
        } else {
            Vec::new()
        };
        self.fire_triggers_for_event_with_cols(meta, ev, inserted_rows, deleted_rows, &default_cols, outputs)
    }

    pub(crate) fn refuse_instead_of(&self, view: &ObjectName, events: &[TriggerEvent]) -> Result<(), SqlError> {
        for event in events {
            if self.resolve_instead_of_target(view, *event)?.is_some() {
                return Err(super::row_writes::skipped_trigger(view));
            }
        }
        Ok(())
    }

    pub(crate) fn merge_trigger_events(
        &self, meta: &TableMeta, events: Vec<TriggerEvent>, direct_output: bool, shown: &str,
    ) -> Result<Vec<TriggerEvent>, SqlError> {
        let triggers = self.triggers_for_table_cached(meta.object_id)?;
        let mut active = Vec::new();
        for event in events {
            for trigger in triggers.iter().filter(|t| handles_event(t, event)) {
                if trigger.is_instead_of {
                    return Err(SqlError::internal("MERGE with an enabled INSTEAD OF trigger is unsupported."));
                }
                if direct_output && !self.cold().nested_write {
                    return Err(crate::transition_output::output_without_into(shown));
                }
                if !active.contains(&event) {
                    active.push(event);
                }
            }
        }
        Ok(active)
    }

    pub(crate) fn fire_triggers_for_event_with_cols(
        &mut self,
        meta: &TableMeta,
        ev: TriggerEvent,
        inserted_rows: &[Vec<SqlValue>],
        deleted_rows: &[Vec<SqlValue>],
        updated_col_names: &[String],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        self.fire_triggers(meta, ev, inserted_rows, deleted_rows, updated_col_names, false, outputs)
    }

    /// `listed` is an INSERT whose source reads no table.
    #[allow(clippy::too_many_arguments)]
    fn fire_triggers(
        &mut self, meta: &TableMeta, ev: TriggerEvent, inserted_rows: &[Vec<SqlValue>], deleted_rows: &[Vec<SqlValue>],
        updated_col_names: &[String], listed: bool, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let trigs = self.triggers_for_table_cached(meta.object_id)?;
        let matching: Vec<_> = trigs.into_iter()
            .filter(|t| !t.is_instead_of && !self.calls_itself(t.object_id) && handles_event(t, ev)).collect();
        if matching.is_empty() {
            return Ok(());
        }
        let mut upd_entry = build_columns_updated_entry(meta, updated_col_names);
        if ev == TriggerEvent::Delete {
            upd_entry.0.clear();
        }
        self.runtime.write().trigger_updated_cols.push(upd_entry);
        let res = self.transition_order(meta, inserted_rows, deleted_rows, listed).and_then(|[inserted, deleted]|
            self.run_trigger_list(meta, matching, &inserted, &deleted, false, outputs));
        self.cold_mut().failed_in_trigger = res.is_err();
        self.runtime.write().trigger_updated_cols.pop();
        res
    }

    pub(super) fn run_trigger_list(
        &mut self,
        meta: &TableMeta,
        matching: Vec<pockettsql_catalog::TriggerMeta>,
        inserted_rows: &[Vec<SqlValue>],
        deleted_rows: &[Vec<SqlValue>],
        is_instead_of: bool,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if self.cold().nestlevel >= 32 || self.cold().trigger_depth >= 32 {
            return Err(SqlError::new(
                217,
                16,
                1,
                "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32).",
            ));
        }

        let col_defs: Vec<ColumnDef> = meta
            .columns
            .iter()
            .map(|c| ColumnDef {
                nullable: Some(true),
                is_hidden: c.hidden,
                ..ColumnDef::new(c.name.clone(), c.sql_type.clone())
            })
            .collect();
        let col_names: Vec<String> = meta.columns.iter().map(|c| c.name.clone()).collect();

        let prev_ins = self.cold_mut().temp_tables.remove("inserted");
        let prev_del = self.cold_mut().temp_tables.remove("deleted");

        let result = (|| {
            let ins_meta = self.create_temp_snapshot("inserted", &col_defs)?;
            let del_meta = self.create_temp_snapshot("deleted", &col_defs)?;
            self.insert_rows_into_physical(&ins_meta.physical_name, &col_names, inserted_rows)?;
            self.insert_rows_into_physical(&del_meta.physical_name, &col_names, deleted_rows)?;
            // The storage takes any image, but the columns look like those of the table.
            for name in ["inserted", "deleted"] {
                if !is_instead_of && let Some(image) = self.cold_mut().temp_tables.get_mut(name) {
                    for (shown, column) in image.columns.iter_mut().zip(&meta.columns) {
                        (shown.nullable, shown.is_identity) = (column.nullable, column.is_identity);
                    }
                }
            }
            self.execute_trigger_bodies(matching, is_instead_of, outputs)
        })();
        let cleanup_ins = self.drop_temp_table("inserted", true);
        let cleanup_del = self.drop_temp_table("deleted", true);
        if let Some(p) = prev_ins {
            self.cold_mut().temp_tables.insert("inserted".into(), p);
        }
        if let Some(p) = prev_del {
            self.cold_mut().temp_tables.insert("deleted".into(), p);
        }
        result.and(cleanup_ins).and(cleanup_del)
    }

    fn execute_trigger_bodies(
        &mut self, matching: Vec<TriggerMeta>, is_instead_of: bool, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let mut trig_vars = HashMap::new();
        std::mem::swap(&mut self.cold_mut().vars, &mut trig_vars);
        let prev_scope_id = self.cold_mut().scope_identity.take();
        self.cold_mut().trigger_depth += 1;
        self.cold_mut().nestlevel += 1;
        let nested_write = std::mem::take(&mut self.cold_mut().nested_write);

        let counted = std::mem::replace(&mut self.cold_mut().trancount_shown, TranCount::Depth);
        let entry_count = self.rowcount;
        let in_transaction = self.transaction.depth() > 0;
        let was_doomed = self.transaction.doomed();
        let mut trig_res = Ok(());
        self.last_error = 0;
        for t in matching {
            if !is_instead_of && self.calls_itself(t.object_id) {
                continue;
            }
            self.rowcount = entry_count;
            self.cold_mut().vars.clear();
            self.cold_mut().scope_identity = None;
            self.cold_mut().active_trigger_stack.push((t.object_id, is_instead_of));
            self.cold_mut().proc_stack.push(t.name.clone());
            self.cold_mut().proc_id_stack.push(t.object_id);
            {
                let mut rt = self.runtime.write();
                rt.trigger_stack = self.cold().active_trigger_stack.clone();
                rt.proc_id = t.object_id;
            }
            let parsed = parse_batch(&t.definition);
            if let Ok(batch) = &parsed
                && let Some(Stmt::CreateTrigger(ct)) = batch.statements.first()
            {
                self.hoist_declares(&ct.body);
                let caller = self.cold_mut().module_name.replace(t.name.as_str().into());
                let schema = self.cold_mut().module_schema.replace(t.schema_name.as_str().into());
                let cursors = self.enter_cursor_scope(HashMap::new());
                let chain = self.cold_mut().ownership_chain_schema.replace(t.schema_name.clone());
                // A trigger starts with XACT_ABORT ON whatever its caller set.
                let result = self.enter_module_users(t.object_id, ct.execute_as.as_ref()).and_then(|users| {
                    let result = self.with_module_options(|session| {
                        session.xact_abort = true;
                        session.exec_stmt_list(&ct.body, outputs)
                    });
                    self.leave_module_users(users);
                    result
                });
                self.cold_mut().ownership_chain_schema = chain;
                self.leave_cursor_scope(cursors, &[]);
                self.cold_mut().module_name = caller;
                self.cold_mut().module_schema = schema;
                let result = result.map_err(SqlError::leaves_execution_scope);
                match result {
                    Ok(FlowSignal::Goto(label)) => {
                        trig_res = Err(SqlError::new(
                            133,
                            15,
                            1,
                            format!(
                                "A GOTO statement references the label '{label}' but the label has not been declared."
                            ),
                        ));
                    }
                    Ok(_) => {}
                    Err(mut e) => {
                        e.aborts_batch = true;
                        trig_res = Err(e);
                    }
                }
                if trig_res.is_ok() && in_transaction {
                    let ended = if self.transaction.depth() == 0 {
                        Some((3609, "The transaction ended in the trigger. The batch has been aborted."))
                    } else if self.transaction.doomed() && !was_doomed {
                        Some((3616, "An error was raised during trigger execution. The batch has been aborted and the user transaction, if any, has been rolled back."))
                    } else {
                        None
                    };
                    if let Some((number, message)) = ended {
                        let mut error = SqlError::new(number, 16, 1, message);
                        error.aborts_batch = true;
                        trig_res = Err(error);
                    }
                }
            } else {
                trig_res = Err(parsed.err().unwrap_or_else(|| SqlError::internal("Invalid stored trigger definition.")));
            }
            self.cold_mut().proc_id_stack.pop();
            self.cold_mut().proc_stack.pop();
            self.cold_mut().active_trigger_stack.pop();
            {
                let mut rt = self.runtime.write();
                rt.trigger_stack = self.cold().active_trigger_stack.clone();
                rt.proc_id = *self.cold().proc_id_stack.last().unwrap_or(&0);
            }
            if trig_res.is_err() {
                break;
            }
        }

        // The error of a trigger that fails is the one of the statement itself.
        let last_error = std::mem::take(&mut self.last_error);
        self.cold_mut().trigger_error = if trig_res.is_ok() { last_error } else { 0 };
        self.rowcount = entry_count;
        self.cold_mut().trancount_shown = counted;
        self.cold_mut().nested_write = nested_write;
        self.cold_mut().nestlevel -= 1;
        self.cold_mut().trigger_depth -= 1;
        self.cold_mut().scope_identity = prev_scope_id;
        std::mem::swap(&mut self.cold_mut().vars, &mut trig_vars);
        trig_res
    }

}

impl Session {
    pub(super) fn exec_dbcc(&mut self, stmt: &DbccStmt, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        match stmt {
            DbccStmt::FreeProcCache { no_infomsgs } => {
                self.shared.parse_cache.clear();
                self.shared.plan_cache.clear();
                self.shared.write_plan_cache.clear();
                self.shared.pdef_cache.clear();
                self.conn.clear_fast_stmts();
                super::clear_thread_l1_caches();
                if !*no_infomsgs {
                    outputs.push(ExecOutput::info(
                        2528, 0, 1, "DBCC execution completed. If DBCC printed error messages, contact your system administrator.",
                    ));
                }
                Ok(())
            }
            DbccStmt::DropCleanBuffers { no_infomsgs } => {
                self.conn.clear_fast_stmts();
                self.conn.flush_prepared_statement_cache();
                if !*no_infomsgs {
                    outputs.push(ExecOutput::info(
                        2528, 0, 1, "DBCC execution completed. If DBCC printed error messages, contact your system administrator.",
                    ));
                }
                Ok(())
            }
            DbccStmt::UserOptions { no_infomsgs } => {
                let iso_str = match self.isolation_level {
                    IsolationLevel::ReadUncommitted => "read uncommitted",
                    IsolationLevel::ReadCommitted => "read committed",
                    IsolationLevel::ReadCommittedSnapshot => "read committed snapshot",
                    IsolationLevel::RepeatableRead => "repeatable read",
                    IsolationLevel::Serializable => "serializable",
                    IsolationLevel::Snapshot => "snapshot",
                };
                let mut entries: Vec<(&str, String)> = vec![("textsize", self.textsize.to_string())];
                if self.rowcount_limit != 0 {
                    entries.push(("rowcount", self.rowcount_limit.to_string()));
                }
                entries.extend([
                    ("language", self.cold().language.clone()),
                    ("dateformat", self.cold().dateformat.clone()),
                    ("datefirst", self.datefirst.to_string()),
                    ("lock_timeout", self.lock_timeout_ms.to_string()),
                ]);
                // An option that is off has no row.
                entries.extend([
                    ("quoted_identifier", self.quoted_identifier),
                    ("arithabort", self.arithabort),
                    ("arithignore", self.arithignore),
                    ("numeric_roundabort", self.numeric_roundabort),
                    ("nocount", self.nocount),
                    ("ansi_null_dflt_on", self.ansi_null_dflt_on),
                    ("ansi_null_dflt_off", !self.ansi_null_dflt_on),
                    ("ansi_warnings", self.ansi_warnings),
                    ("xact_abort", self.xact_abort),
                    ("ansi_padding", self.ansi_padding),
                    ("ansi_nulls", self.ansi_nulls),
                    ("concat_null_yields_null", self.concat_null_yields_null),
                    ("cursor_close_on_commit", self.cursor_close_on_commit),
                    ("implicit_transactions", self.implicit_transactions),
                ].into_iter().filter(|(_, on)| *on).map(|(name, _)| (name, "SET".to_owned())));
                entries.push(("isolation level", iso_str.into()));
                let rows = entries
                    .into_iter()
                    .map(|(k, v)| vec![SqlValue::String(k.into()), SqlValue::String(v)])
                    .collect();
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: vec![
                        ColumnMeta::new("Set Option", SqlType::NVarChar(Some(128)), true, false),
                        ColumnMeta::new("Value", SqlType::NVarChar(Some(46)), true, false),
                    ],
                    rows,
                }));
                if !no_infomsgs {
                    outputs.push(ExecOutput::info(
                        2528, 0, 1, "DBCC execution completed. If DBCC printed error messages, contact your system administrator.",
                    ));
                }
                Ok(())
            }
            DbccStmt::ShowStatistics {
                table,
                target,
                option,
            } => {
                let tm = self.resolve_user_table(table)?;
                let (row_count, updated_at): (i64, String) = self
                    .conn
                    .query_row(
                        "SELECT row_count, updated_at FROM __sys_table_stats WHERE object_id = ?1 LIMIT 1",
                        params![tm.object_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?
                    .unwrap_or_else(|| {
                        let cnt: i64 = self
                            .conn
                            .query_row(
                                &format!("SELECT COUNT(*) FROM {}", sqlite_ident(&tm.physical_name)),
                                [],
                                |r| r.get(0),
                            )
                            .unwrap_or(0);
                        (cnt, "1900-01-01 00:00:00".into())
                    });
                let mut col_lookup = target.clone();
                if let Ok(Some(first_key_col)) = self.conn.query_row(
                    r#"
                    SELECT c.name
                    FROM __sys_indexes i
                    JOIN __sys_index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
                    JOIN __sys_columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
                    WHERE i.object_id = ?1 AND i.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                    ORDER BY ic.key_ordinal ASC LIMIT 1
                    "#,
                    params![tm.object_id, target],
                    |r| r.get::<_, String>(0),
                ).optional() {
                    col_lookup = first_key_col;
                }
                let stat_row: Option<(String, i64, Option<String>)> = self
                    .conn
                    .query_row(
                        "SELECT column_name, ndv, histogram_json FROM __sys_column_stats WHERE object_id = ?1 AND column_name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                        params![tm.object_id, col_lookup],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                let (stat_col, ndv, hist_json) = stat_row.unwrap_or_else(|| {
                    (
                        tm.columns
                            .first()
                            .map(|c| c.name.clone())
                            .unwrap_or_else(|| col_lookup.clone()),
                        row_count.max(1),
                        None,
                    )
                });
                let bounds: Vec<String> = hist_json
                    .as_deref()
                    .and_then(|j| serde_json::from_str::<Vec<serde_json::Value>>(j).ok())
                    .map(|arr| {
                        arr.into_iter()
                            .map(|v| match v {
                                serde_json::Value::String(s) => s,
                                other => other.to_string(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let density = if ndv > 0 { 1.0 / (ndv as f64) } else { 0.0 };
                let opt_up = option.as_deref().unwrap_or("");
                let show_header = opt_up.is_empty() || opt_up == "STAT_HEADER";
                let show_density = opt_up.is_empty() || opt_up == "DENSITY_VECTOR";
                let show_hist = opt_up.is_empty() || opt_up == "HISTOGRAM";

                if show_header {
                    outputs.push(ExecOutput::ResultSet(ResultSet {
                        columns: vec![
                            ColumnMeta::new("Name", SqlType::NVarChar(Some(128)), false, false),
                            ColumnMeta::new("Updated", SqlType::NVarChar(Some(64)), true, false),
                            ColumnMeta::new("Rows", SqlType::BigInt, false, false),
                            ColumnMeta::new("Rows Sampled", SqlType::BigInt, false, false),
                            ColumnMeta::new("Steps", SqlType::SmallInt, false, false),
                            ColumnMeta::new("Density", SqlType::Real, false, false),
                            ColumnMeta::new("Average key length", SqlType::Real, false, false),
                            ColumnMeta::new("String Index", SqlType::VarChar(Some(10)), false, false),
                            ColumnMeta::new("Filter Expression", SqlType::NVarChar(Some(4000)), true, false),
                            ColumnMeta::new("Unfiltered Rows", SqlType::BigInt, false, false),
                        ],
                        rows: vec![vec![
                            SqlValue::String(target.clone()),
                            SqlValue::String(updated_at),
                            SqlValue::BigInt(row_count),
                            SqlValue::BigInt(row_count),
                            SqlValue::SmallInt(bounds.len().max(1) as i16),
                            SqlValue::Real(density as f32),
                            SqlValue::Real(8.0),
                            SqlValue::String("NO".into()),
                            SqlValue::Null,
                            SqlValue::BigInt(row_count),
                        ]],
                    }));
                }
                if show_density {
                    outputs.push(ExecOutput::ResultSet(ResultSet {
                        columns: vec![
                            ColumnMeta::new("All density", SqlType::Real, false, false),
                            ColumnMeta::new("Average Length", SqlType::Real, false, false),
                            ColumnMeta::new("Columns", SqlType::NVarChar(Some(128)), false, false),
                        ],
                        rows: vec![vec![
                            SqlValue::Real(density as f32),
                            SqlValue::Real(8.0),
                            SqlValue::String(stat_col),
                        ]],
                    }));
                }
                if show_hist {
                    let steps = if bounds.is_empty() {
                        vec![vec![
                            SqlValue::String("0".into()),
                            SqlValue::Real(0.0),
                            SqlValue::Real(row_count.max(0) as f32),
                            SqlValue::BigInt(ndv.max(0)),
                            SqlValue::Real(1.0),
                        ]]
                    } else {
                        let per_step = (row_count as f32 / bounds.len() as f32).max(1.0);
                        bounds
                            .into_iter()
                            .map(|b| {
                                vec![
                                    SqlValue::String(b),
                                    SqlValue::Real(0.0),
                                    SqlValue::Real(per_step),
                                    SqlValue::BigInt(1),
                                    SqlValue::Real(per_step),
                                ]
                            })
                            .collect()
                    };
                    outputs.push(ExecOutput::ResultSet(ResultSet {
                        columns: vec![
                            ColumnMeta::new("RANGE_HI_KEY", SqlType::NVarChar(Some(256)), true, false),
                            ColumnMeta::new("RANGE_ROWS", SqlType::Real, false, false),
                            ColumnMeta::new("EQ_ROWS", SqlType::Real, false, false),
                            ColumnMeta::new("DISTINCT_RANGE_ROWS", SqlType::BigInt, false, false),
                            ColumnMeta::new("AVG_RANGE_ROWS", SqlType::Real, false, false),
                        ],
                        rows: steps,
                    }));
                }
                Ok(())
            }
            DbccStmt::OpenTran {
                database,
                table_results,
                no_infomsgs,
            } => {
                let db = database.clone().unwrap_or_else(|| self.current_db());
                if *table_results {
                    let rows = if self.transaction.depth() > 0 {
                        vec![vec![
                            SqlValue::String("OLDACT_SPID".into()),
                            SqlValue::String(self.session_id.to_string()),
                        ]]
                    } else {
                        Vec::new()
                    };
                    outputs.push(ExecOutput::ResultSet(ResultSet {
                        columns: vec![
                            ColumnMeta::new("TransactionDescriptor", SqlType::NVarChar(Some(64)), false, false),
                            ColumnMeta::new("TransactionInformation", SqlType::NVarChar(Some(128)), false, false),
                        ],
                        rows,
                    }));
                } else if !*no_infomsgs {
                    if self.transaction.depth() > 0 {
                        outputs.push(ExecOutput::message(format!(
                            "Transaction information for database '{db}'.\nOldest active transaction:\n    SPID (server process ID): {}",
                            self.session_id
                        )));
                    } else {
                        outputs.push(ExecOutput::message(format!(
                            "No active open transactions for database '{db}'."
                        )));
                    }
                }
                Ok(())
            }
            DbccStmt::InputBuffer { spid } => {
                let info = if *spid == self.session_id as i64 || *spid <= 0 {
                    self.runtime.read().input.clone()
                } else {
                    String::new()
                };
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: vec![
                        ColumnMeta::new("EventType", SqlType::NVarChar(Some(30)), true, false),
                        ColumnMeta::new("Parameters", SqlType::SmallInt, true, false),
                        ColumnMeta::new("EventInfo", SqlType::NVarChar(Some(4000)), true, false),
                    ],
                    rows: vec![vec![
                        SqlValue::String("Language Event".into()),
                        SqlValue::SmallInt(0),
                        SqlValue::String(info),
                    ]],
                }));
                Ok(())
            }
            DbccStmt::ShrinkDatabase { database, .. } => {
                let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                let db_id: i32 = self
                    .instance
                    .list_databases()?
                    .into_iter()
                    .find(|(_, n, ..)| n.same_name(database))
                    .map(|(id, ..)| id as i32)
                    .unwrap_or(1);
                let page_count: i32 = self
                    .conn
                    .query_row("PRAGMA page_count", [], |r| r.get(0))
                    .unwrap_or(1);
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: vec![
                        ColumnMeta::new("DbId", SqlType::Int, true, false),
                        ColumnMeta::new("FileId", SqlType::Int, true, false),
                        ColumnMeta::new("CurrentSize", SqlType::Int, true, false),
                        ColumnMeta::new("MinimumSize", SqlType::Int, true, false),
                        ColumnMeta::new("UsedPages", SqlType::Int, true, false),
                        ColumnMeta::new("EstimatedPages", SqlType::Int, true, false),
                    ],
                    rows: vec![vec![
                        SqlValue::Int(db_id),
                        SqlValue::Int(1),
                        SqlValue::Int(page_count),
                        SqlValue::Int(1),
                        SqlValue::Int(page_count),
                        SqlValue::Int(page_count),
                    ]],
                }));
                Ok(())
            }
            DbccStmt::ShrinkFile { file, .. } => {
                let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                let page_count: i32 = self
                    .conn
                    .query_row("PRAGMA page_count", [], |r| r.get(0))
                    .unwrap_or(1);
                let file_id = file.trim().parse::<i32>().unwrap_or(1);
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: vec![
                        ColumnMeta::new("DbId", SqlType::Int, true, false),
                        ColumnMeta::new("FileId", SqlType::Int, true, false),
                        ColumnMeta::new("CurrentSize", SqlType::Int, true, false),
                        ColumnMeta::new("MinimumSize", SqlType::Int, true, false),
                        ColumnMeta::new("UsedPages", SqlType::Int, true, false),
                        ColumnMeta::new("EstimatedPages", SqlType::Int, true, false),
                    ],
                    rows: vec![vec![
                        SqlValue::Int(1),
                        SqlValue::Int(file_id),
                        SqlValue::Int(page_count),
                        SqlValue::Int(1),
                        SqlValue::Int(page_count),
                        SqlValue::Int(page_count),
                    ]],
                }));
                Ok(())
            }
        }
    }
}

pub(super) fn is_fk_drop_error(err: &SqlError) -> bool {
    err.number == 3726 || err.message.to_ascii_uppercase().contains("FOREIGN KEY")
}
