use super::udf_vm::bind_and_run_udf;
use super::format_mstvf::*;
use super::helpers::*;
use super::*;

impl Session {
    pub(super) fn exec_select_into(
        &mut self,
        sel: &SelectStmt,
        dest: &ObjectName,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let bound = bind_select(sel, &self.conn, self)?;
        let rs = self.run_bound_query(&bound)?;

        let mut col_defs = Vec::with_capacity(bound.columns.len());
        for (i, c) in bound.columns.iter().enumerate() {
            let cname = if c.name.is_empty() {
                format!("col_{}", i + 1)
            } else {
                c.name.clone()
            };
            col_defs.push(ColumnDef {
                name: cname,
                sql_type: c.sql_type.clone(),
                nullable: Some(true),
                identity: None,
                default: None,
                is_primary_key: false,
                is_unique: false,
                references: None,
                fk_constraint_name: None,
                collation: None,
                computed_expr: None,
                persisted: false,
                check_expr: None,
                check_constraint_name: None,
                pk_constraint_name: None,
                uq_constraint_name: None,
                is_row_start: false,
                is_row_end: false,
                masking_function: None,
                encrypted_with: None,
            });
        }

        let dest_name = dest.table_name();
        let meta = if dest.parts.len() == 1 && (dest_name.starts_with('#') || dest_name.starts_with('@')) {
            self.create_temp_table(dest_name, &col_defs, &[], false)?
        } else {
            let ct = CreateTableStmt {
                name: dest.clone(),
                columns: col_defs,
                constraints: Vec::new(),
                period_system_time: None,
                system_versioning: false,
                history_table: None,
                filegroup: None,
            };
            execute_create_table(&self.conn, &ct)?;
            self.resolve_user_table(dest)?
        };

        if !rs.rows.is_empty() && !meta.columns.is_empty() {
            let cols_sql: Vec<String> = meta.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
            let placeholders: Vec<String> = (1..=meta.columns.len()).map(|i| format!("?{i}")).collect();
            let ins_sql = format!(
                "INSERT INTO {} ({}) VALUES ({})",
                sqlite_ident(&meta.physical_name),
                cols_sql.join(", "),
                placeholders.join(", ")
            );
            let mut stmt = self
                .conn
                .prepare(&ins_sql)
                .map_err(|e| self.map_sqlite_err(e))?;
            for row in &rs.rows {
                let params: Vec<rusqlite::types::Value> =
                    row.iter().map(sql_value_to_sqlite_param).collect();
                stmt.execute(rusqlite::params_from_iter(params.iter()))
                    .map_err(|e| self.map_sqlite_err(e))?;
            }
        }

        let count = rs.rows.len() as u64;
        self.rowcount = count as i32;
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count,
                is_select: false,
            });
        }
        Ok(())
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn eval_update_var_assignments(
        &mut self,
        upd: &UpdateStmt,
    ) -> Result<(usize, Vec<(String, SqlType, SqlValue)>), SqlError> {
        let mut declared = Vec::with_capacity(upd.var_assignments.len());
        for (vname, _) in &upd.var_assignments {
            let key = vname.to_ascii_lowercase();
            let Some((ty, cur)) = self.vars.get(&key).cloned() else {
                return Err(SqlError::undeclared_variable(&format!("@{vname}")));
            };
            declared.push((key, ty, cur));
        }

        let col_map: HashMap<String, Expr> = upd
            .assignments
            .iter()
            .map(|(col, rhs)| (col.to_ascii_lowercase(), rhs.clone()))
            .collect();

        let projection: Vec<SelectItem> = upd
            .var_assignments
            .iter()
            .map(|(_, expr)| SelectItem::Expr {
                expr: pockettsql_binder::subst::subst_expr(expr, &col_map),
                alias: None,
            })
            .collect();

        let from = if upd.from.is_empty() {
            vec![TableRef {
                factor: TableFactor::Table {
                    name: upd.target.clone(),
                    alias: upd.alias.clone(),
                    hints: Vec::new(),
                    system_time: None,
                    tablesample: None,
                },
                joins: Vec::new(),
            }]
        } else {
            upd.from.clone()
        };

        let sel = SelectStmt {
            xml_namespaces: Vec::new(),
            ctes: upd.ctes.clone(),
            body: SetExpr::Query(QuerySpec {
                distinct: false,
                top: upd.top.clone(),
                projection,
                into: None,
                from,
                where_clause: upd.where_clause.clone(),
                group_by: Vec::new(),
                group_by_sets: None,
                having: None,
                window_defs: Vec::new(),
            }),
            order_by: Vec::new(),
            offset: None,
            fetch: None,
            max_recursion: None,
            for_json: None,
            for_xml: None,
            query_hints: Default::default(),
        };

        let bound = bind_select(&sel, &self.conn, self)?;
        let rs = self.run_bound_query(&bound)?;
        let matched = rs.rows.len();
        if let Some(last_row) = rs.rows.last() {
            for (i, (_, _, slot)) in declared.iter_mut().enumerate() {
                if let Some(v) = last_row.get(i) {
                    *slot = v.clone();
                }
            }
        }
        Ok((matched, declared))
    }

    pub(super) fn exec_scalar_udf_as_proc(
        &mut self,
        definition: &str,
        fn_object_id: i64,
        params: &[RpcParam],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if self.nestlevel >= 32 {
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

        let mut raw_args: Vec<Option<rusqlite::types::Value>> = vec![None; cf.params.len()];
        let mut seen_named = false;
        for (pos_idx, call_p) in params.iter().enumerate() {
            if let Some(ref raw_name) = call_p.name {
                seen_named = true;
                let clean = raw_name.trim_start_matches('@');
                let target_idx = cf
                    .params
                    .iter()
                    .position(|dp| dp.name.trim_start_matches('@').eq_ignore_ascii_case(clean))
                    .ok_or_else(|| {
                        SqlError::new(
                            8145,
                            16,
                            1,
                            format!("@{clean} is not a parameter for function {}.", cf.name.display()),
                        )
                    })?;
                let (eff_ty, _) = resolve_sql_type_alias(&self.conn, &cf.params[target_idx].sql_type)?;
                let v = coerce_value(call_p.value.clone(), &eff_ty)?;
                raw_args[target_idx] = Some(sql_value_to_sqlite_param(&v));
            } else {
                if seen_named {
                    return Err(SqlError::new(
                        119,
                        15,
                        1,
                        "Must pass parameter number and subsequent parameters as '@name = value'. After the form '@name = value' has been used, all subsequent parameters must be passed in the form '@name = value'.",
                    ));
                }
                if pos_idx >= cf.params.len() {
                    return Err(SqlError::new(
                        8144,
                        16,
                        2,
                        format!("Procedure or function {} has too many arguments specified.", cf.name.display()),
                    ));
                }
                let (eff_ty, _) = resolve_sql_type_alias(&self.conn, &cf.params[pos_idx].sql_type)?;
                let v = coerce_value(call_p.value.clone(), &eff_ty)?;
                raw_args[pos_idx] = Some(sql_value_to_sqlite_param(&v));
            }
        }

        let mut final_raw_args = Vec::with_capacity(cf.params.len());
        for (i, dp) in cf.params.iter().enumerate() {
            if let Some(val) = raw_args[i].take() {
                final_raw_args.push(val);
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

        let prev_proc_id = {
            let mut rt = self.runtime.write();
            let prev = rt.proc_id;
            rt.proc_id = fn_object_id;
            prev
        };
        let run_res = bind_and_run_udf(
            &self.conn,
            self.session_id,
            &self.runtime,
            &cf.params,
            &final_raw_args,
            return_type.clone(),
            self.nestlevel + 1,
            HashMap::new(),
            body,
        );
        self.runtime.write().proc_id = prev_proc_id;
        let (sig, _) = run_res?;
        let (eff_ret_ty, _) = resolve_sql_type_alias(&self.conn, return_type)?;
        let ret_val = match sig {
            FlowSignal::Return(Some(v)) => coerce_value(v, &eff_ret_ty)?,
            _ => SqlValue::Null,
        };
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: eff_ret_ty,
            value: ret_val,
        });
        outputs.push(ExecOutput::RowCount {
            count: 0,
            is_select: false,
        });
        Ok(())
    }

    pub(super) fn run_user_procedure(
        &mut self,
        definition: &str,
        params: &[RpcParam],
        proc_object_id: i64,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if self.nestlevel >= 32 {
            return Err(SqlError::new(
                217,
                16,
                1,
                "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32).",
            ));
        }
        let batch = parse_batch(definition)?;
        let Some(Stmt::CreateProcedure(cp)) = batch.statements.first() else {
            return Err(SqlError::internal("Corrupt stored procedure definition in __sys_modules."));
        };

        let mut proc_vars: HashMap<String, (SqlType, SqlValue)> = HashMap::new();
        let mut proc_cursor_vars: HashMap<String, Option<CursorState>> = HashMap::new();
        let mut tvp_payloads: Vec<(String, ObjectName, Option<&RpcParam>)> = Vec::new();
        for (idx, p) in cp.params.iter().enumerate() {
            if p.is_cursor {
                proc_cursor_vars.insert(p.name.to_ascii_lowercase(), None);
                continue;
            }
            let provided = params
                .iter()
                .find(|rp| {
                    rp.name
                        .as_deref()
                        .map(|n| n.trim_start_matches('@').eq_ignore_ascii_case(&p.name))
                        .unwrap_or(false)
                })
                .or_else(|| params.get(idx).filter(|rp| rp.name.is_none()));

            if let Some(tt_obj) = &p.table_type {
                if let Some(alias_ty) = self.resolve_alias_obj(tt_obj)? {
                    let val = match provided {
                        Some(rp) => coerce_value(rp.value.clone(), &alias_ty)?,
                        None => match &p.default {
                            Some(def_expr) => self.eval_expr_typed(def_expr, Some(&alias_ty))?,
                            None => {
                                return Err(SqlError::new(
                                    201,
                                    16,
                                    4,
                                    format!(
                                        "Procedure or function '{}' expects parameter '@{}', which was not supplied.",
                                        cp.name.display(),
                                        p.name
                                    ),
                                ));
                            }
                        },
                    };
                    proc_vars.insert(p.name.to_ascii_lowercase(), (alias_ty, val));
                    continue;
                }
                tvp_payloads.push((p.name.clone(), tt_obj.clone(), provided));
                continue;
            }

            let val = match provided {
                Some(rp) => coerce_value(rp.value.clone(), &p.sql_type)?,
                None => {
                    if let Some(def_expr) = &p.default {
                        self.eval_expr_typed(def_expr, Some(&p.sql_type))?
                    } else {
                        return Err(SqlError::new(
                            201,
                            16,
                            4,
                            format!(
                                "Procedure or function '{}' expects parameter '@{}', which was not supplied.",
                                cp.name.display(),
                                p.name
                            ),
                        ));
                    }
                }
            };
            proc_vars.insert(p.name.to_ascii_lowercase(), (p.sql_type.clone(), val));
        }

        let at_keys: Vec<String> = self
            .temp_tables
            .keys()
            .filter(|k| k.starts_with('@'))
            .cloned()
            .collect();
        let mut saved_at_tables: HashMap<String, TableMeta> = HashMap::new();
        for k in at_keys {
            if let Some(tm) = self.temp_tables.remove(&k) {
                saved_at_tables.insert(k, tm);
            }
        }

        for (pname, tt_obj, provided_opt) in tvp_payloads {
            let meta = self.create_var_from_table_type(&pname, &tt_obj)?;
            if let Some(rp) = provided_opt
                && let Some(rows) = &rp.tvp_rows
                && !rows.is_empty()
            {
                let col_names: Vec<String> = if rp.tvp_cols.len() == meta.columns.len()
                    && rp.tvp_cols.iter().all(|(n, _)| !n.is_empty())
                {
                    rp.tvp_cols.iter().map(|(n, _)| n.clone()).collect()
                } else {
                    meta.columns.iter().map(|c| c.name.clone()).collect()
                };
                self.insert_rows_into_physical(&meta.physical_name, &col_names, rows)?;
            }
        }

        let pre_proc_local_temps: HashSet<String> = self
            .temp_tables
            .keys()
            .filter(|k| k.starts_with('#') && !k.starts_with("##"))
            .cloned()
            .collect();

        let saved_local_cursors = std::mem::take(&mut self.cursors);
        let saved_cursor_vars = std::mem::replace(&mut self.cursor_vars, proc_cursor_vars);
        self.sync_cursor_status();

        std::mem::swap(&mut self.vars, &mut proc_vars);
        self.hoist_declares(&cp.body);
        self.nestlevel += 1;
        self.proc_stack.push(cp.name.table_name().to_string());
        self.proc_id_stack.push(proc_object_id);
        self.runtime.write().proc_id = proc_object_id;
        let proc_schema = cp.name.schema_name().unwrap_or("dbo").to_string();
        let prev_chain = self.ownership_chain_schema.replace(proc_schema);
        let prev_scope_id = self.scope_identity.take();
        let entry_trancount = self.trancount;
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
            self.dateformat.clone(),
            self.language.clone(),
            self.lock_timeout_ms,
            self.rowcount_limit,
            self.textsize,
        );
        let exec_res = self.exec_stmt_list(&cp.body, outputs);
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
            self.dateformat,
            self.language,
            self.lock_timeout_ms,
            self.rowcount_limit,
            self.textsize,
        ) = saved_set;
        self.sync_runtime_set_options();
        self.ownership_chain_schema = prev_chain;
        if exec_res.is_err() && self.error_origin_proc.is_none() {
            self.error_origin_proc = self.proc_stack.last().cloned();
        }
        self.proc_id_stack.pop();
        self.runtime.write().proc_id = *self.proc_id_stack.last().unwrap_or(&0);
        self.proc_stack.pop();
        self.nestlevel -= 1;
        self.cursors = saved_local_cursors;
        let proc_out_cursor_vars = std::mem::replace(&mut self.cursor_vars, saved_cursor_vars);
        self.sync_cursor_status();
        self.cleanup_table_vars();
        let proc_local_temps: Vec<String> = self
            .temp_tables
            .keys()
            .filter(|k| k.starts_with('#') && !k.starts_with("##") && !pre_proc_local_temps.contains(*k))
            .cloned()
            .collect();
        for k in proc_local_temps {
            let _ = self.drop_temp_table(&k, true);
        }
        for (k, tm) in saved_at_tables {
            self.temp_tables.insert(k, tm);
        }
        std::mem::swap(&mut self.vars, &mut proc_vars);
        self.scope_identity = prev_scope_id;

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
        for p in &cp.params {
            if p.is_cursor && p.is_output {
                if let Some(Some(cs)) = proc_out_cursor_vars.get(&p.name.to_ascii_lowercase()) {
                    self.cursor_output_handoff
                        .insert(format!("@{}", p.name.to_ascii_lowercase()), cs.clone());
                }
                continue;
            }
            if p.is_output {
                let (ty, val) = proc_vars
                    .get(&p.name.to_ascii_lowercase())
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
            FlowSignal::Return(Some(v)) => v.as_i64()?.unwrap_or(0) as i32,
            _ => 0,
        };
        outputs.push(ExecOutput::ReturnValue {
            name: "RETURN_VALUE".into(),
            sql_type: SqlType::Int,
            value: SqlValue::Int(rc),
        });
        if self.trancount != entry_trancount {
            return Err(SqlError::new(
                266,
                16,
                2,
                format!(
                    "Transaction count after EXECUTE indicates a mismatching number of BEGIN and COMMIT statements. Previous count = {entry_trancount}, current count = {}.",
                    self.trancount
                ),
            ));
        }
        Ok(())
    }

    pub(super) fn has_active_triggers(&self, obj: &ObjectName, ev: TriggerEvent) -> Result<Option<TableMeta>, SqlError> {
        if self.trigger_depth >= 32 || self.nestlevel >= 32 {
            return Ok(None);
        }
        let tbl = obj.table_name();
        if obj.db_name().is_some() || tbl.starts_with('#') || tbl.starts_with('@') {
            return Ok(None);
        }
        let Ok(meta) = self.resolve_user_table(obj) else {
            return Ok(None);
        };
        if meta.object_id <= 0 {
            return Ok(None);
        }
        let trigs = self.triggers_for_table_cached(meta.object_id)?;
        let matches = trigs.iter().any(|t| !t.is_instead_of && match ev {
            TriggerEvent::Insert => t.on_insert,
            TriggerEvent::Update => t.on_update,
            TriggerEvent::Delete => t.on_delete,
        });
        if matches {
            Ok(Some(meta))
        } else {
            Ok(None)
        }
    }

    pub(super) fn resolve_instead_of_target(
        &self,
        obj: &ObjectName,
        ev: TriggerEvent,
    ) -> Result<Option<(TableMeta, Vec<pockettsql_catalog::TriggerMeta>)>, SqlError> {
        if self.trigger_depth >= 32 || self.nestlevel >= 32 {
            return Ok(None);
        }
        let syn_storage;
        let eff = match self.resolve_synonym_obj(obj)? {
            Some(s) => {
                syn_storage = s;
                &syn_storage
            }
            None => obj,
        };
        let tbl = eff.table_name();
        if eff.db_name().is_some() || tbl.starts_with('#') || tbl.starts_with('@') {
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
                    let bound = bind_select(&cv.query, &self.conn, self)?;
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
                                collation_name: None,
                                masking_function: None,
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
        let trigs: Vec<_> = find_triggers_for_table(&self.conn, meta.object_id)?
            .into_iter()
            .filter(|t| {
                t.is_instead_of
                    && !t.is_disabled
                    && !self.active_instead_of.contains(&t.object_id)
                    && match ev {
                        TriggerEvent::Insert => t.on_insert,
                        TriggerEvent::Update => t.on_update,
                        TriggerEvent::Delete => t.on_delete,
                    }
            })
            .collect();
        if trigs.is_empty() {
            Ok(None)
        } else {
            Ok(Some((meta, trigs)))
        }
    }

    pub(super) fn exec_insert_with_triggers(
        &mut self,
        ins: &InsertStmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if let Some((io_meta, io_trigs)) = self.resolve_instead_of_target(&ins.table, TriggerEvent::Insert)? {
            let canon_key = format!(
                "{}.{}.{}",
                self.current_db_lower,
                io_meta.schema_name.to_ascii_lowercase(),
                io_meta.table_name.to_ascii_lowercase()
            );
            let allow_id = self.identity_insert_table.as_deref() == Some(canon_key.as_str());
            let target_cols: Vec<String> = if ins.columns.is_empty() {
                io_meta
                    .columns
                    .iter()
                    .filter(|c| {
                        !c.is_computed
                            && !matches!(c.sql_type, SqlType::RowVersion)
                            && (!c.is_identity || allow_id)
                    })
                    .map(|c| c.name.clone())
                    .collect()
            } else {
                ins.columns.clone()
            };
            let mut full_rows: Vec<Vec<SqlValue>> = Vec::new();
            match &ins.source {
                pockettsql_parser::InsertSource::Values(rows) => {
                    for row_exprs in rows {
                        let mut full = vec![SqlValue::Null; io_meta.columns.len()];
                        for (col_name, expr) in target_cols.iter().zip(row_exprs.iter()) {
                            if let Some(pos) = io_meta.columns.iter().position(|c| c.name.eq_ignore_ascii_case(col_name)) {
                                full[pos] = self.eval_expr_typed(expr, Some(&io_meta.columns[pos].sql_type))?;
                            }
                        }
                        full_rows.push(full);
                    }
                }
                pockettsql_parser::InsertSource::Select(sel) => {
                    let (rw, temps) = self.materialize_mstvfs_in_select(sel)?;
                    let eff = rw.as_ref().unwrap_or(sel);
                    let rs_res = bind_select(eff, &self.conn, self).and_then(|b| self.run_bound_query(&b));
                    self.drop_mstvf_temps(&temps);
                    let rs = rs_res?;
                    for src_row in rs.rows {
                        let mut full = vec![SqlValue::Null; io_meta.columns.len()];
                        for (col_name, val) in target_cols.iter().zip(src_row) {
                            if let Some(pos) = io_meta.columns.iter().position(|c| c.name.eq_ignore_ascii_case(col_name)) {
                                full[pos] = coerce_value(val, &io_meta.columns[pos].sql_type)?;
                            }
                        }
                        full_rows.push(full);
                    }
                }
                pockettsql_parser::InsertSource::Exec(ex) => {
                    let mut p_out = Vec::new();
                    self.run_exec_stmt(ex, &mut p_out)?;
                    for o in p_out {
                        if let ExecOutput::ResultSet(rs) = o {
                            for src_row in rs.rows {
                                let mut full = vec![SqlValue::Null; io_meta.columns.len()];
                                for (col_name, val) in target_cols.iter().zip(src_row) {
                                    if let Some(pos) = io_meta.columns.iter().position(|c| c.name.eq_ignore_ascii_case(col_name)) {
                                        full[pos] = val;
                                    }
                                }
                                full_rows.push(full);
                            }
                        }
                    }
                }
                pockettsql_parser::InsertSource::DefaultValues => {
                    full_rows.push(vec![SqlValue::Null; io_meta.columns.len()]);
                }
            }
            if let Some(top) = &ins.top {
                let n = self
                    .eval_expr_typed(&top.expr, Some(&SqlType::BigInt))?
                    .as_i64()?
                    .unwrap_or(0);
                let keep = if top.percent {
                    ((full_rows.len() as f64) * (n as f64) / 100.0).ceil().max(0.0) as usize
                } else {
                    n.max(0) as usize
                };
                full_rows.truncate(keep);
            }
            let count = full_rows.len() as u64;
            self.rowcount = count as i32;
            if !self.nocount {
                outputs.push(ExecOutput::RowCount { count, is_select: false });
            }
            return self.run_trigger_list(&io_meta, io_trigs, &full_rows, &[], true, outputs);
        }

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
        let ins_res = self.exec_insert_with_triggers_inner(ins, outputs);
        self.drop_mstvf_temps(&mstvf_temps_ins);
        ins_res
    }

    pub(super) fn exec_insert_with_triggers_inner(
        &mut self,
        ins: &InsertStmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let meta_opt = self.has_active_triggers(&ins.table, TriggerEvent::Insert)?;

        if let pockettsql_parser::InsertSource::Exec(exec_stmt) = &ins.source {
            let mut proc_outputs = Vec::new();
            self.run_exec_stmt(exec_stmt, &mut proc_outputs)?;
            let tmeta = self.resolve_user_table(&ins.table)?;
            let target_cols: Vec<String> = if ins.columns.is_empty() {
                tmeta
                    .columns
                    .iter()
                    .filter(|c| !c.is_identity && !c.is_computed)
                    .map(|c| c.name.clone())
                    .collect()
            } else {
                ins.columns.clone()
            };
            let mut inserted_rows = Vec::new();
            for o in proc_outputs {
                if let ExecOutput::ResultSet(rs) = o {
                    for row in rs.rows {
                        inserted_rows.push(row);
                    }
                }
            }
            if let Some(top) = &ins.top {
                let n = self
                    .eval_expr_typed(&top.expr, Some(&SqlType::BigInt))?
                    .as_i64()?
                    .unwrap_or(0);
                let keep = if top.percent {
                    ((inserted_rows.len() as f64) * (n as f64) / 100.0).ceil().max(0.0) as usize
                } else {
                    n.max(0) as usize
                };
                inserted_rows.truncate(keep);
            }
            let pre_max_rowid: i64 = if ins.output.is_some() || meta_opt.is_some() {
                self.conn
                    .query_row(
                        &format!("SELECT COALESCE(MAX(rowid), 0) FROM {}", sqlite_ident(&tmeta.physical_name)),
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0)
            } else {
                0
            };
            let pk_count = tmeta.columns.iter().filter(|c| c.is_primary_key).count();
            let mut exec_target_cols = target_cols;
            if let Some(id_col) = tmeta.columns.iter().find(|c| c.is_identity)
                && (!id_col.is_primary_key
                    || pk_count > 1
                    || id_col.identity_seed != 1
                    || id_col.identity_increment != 1)
                && !exec_target_cols
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(&id_col.name))
                && !inserted_rows.is_empty()
            {
                let agg_fn = if id_col.identity_increment < 0 { "MIN" } else { "MAX" };
                let cur_hwm: Option<i64> = self
                    .conn
                    .query_row(
                        &format!(
                            "SELECT {agg_fn}({}) FROM {}",
                            sqlite_ident(&id_col.name),
                            sqlite_ident(&tmeta.physical_name)
                        ),
                        [],
                        |r| r.get(0),
                    )
                    .ok()
                    .flatten();
                let seq_max: Option<i64> = if id_col.identity_increment > 0 {
                    self.conn
                        .query_row(
                            "SELECT seq FROM sqlite_sequence WHERE name = ?1",
                            params![tmeta.physical_name],
                            |r| r.get(0),
                        )
                        .ok()
                } else {
                    None
                };
                let hwm = match (cur_hwm, seq_max) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => a.or(b),
                };
                let mut next_val = match hwm {
                    Some(v) => v + id_col.identity_increment,
                    None => id_col.identity_seed,
                };
                exec_target_cols.push(id_col.name.clone());
                let mut last_id = None;
                for row in &mut inserted_rows {
                    let id_v = next_val;
                    next_val += id_col.identity_increment;
                    last_id = Some(id_v);
                    while row.len() < exec_target_cols.len() - 1 {
                        row.push(SqlValue::Null);
                    }
                    row.truncate(exec_target_cols.len() - 1);
                    row.push(match id_col.sql_type {
                        pockettsql_types::SqlType::BigInt => SqlValue::BigInt(id_v),
                        _ => SqlValue::Int(id_v as i32),
                    });
                }
                if let Some(id) = last_id {
                    self.set_last_identity(id);
                }
            }
            self.insert_rows_into_physical(&tmeta.physical_name, &exec_target_cols, &inserted_rows)?;
            let count = inserted_rows.len() as u64;
            self.rowcount = count as i32;
            let full_rows = if (ins.output.is_some() || meta_opt.is_some()) && count > 0 {
                let all_col_sql: Vec<String> = tmeta.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
                let qsql = format!(
                    "SELECT {} FROM {} WHERE rowid > ?1 ORDER BY rowid ASC",
                    all_col_sql.join(", "),
                    sqlite_ident(&tmeta.physical_name)
                );
                let mut stmt = self.conn.prepare(&qsql).map_err(|e| self.map_sqlite_err(e))?;
                let mut rows_iter = stmt.query(params![pre_max_rowid]).map_err(|e| self.map_sqlite_err(e))?;
                let mut out_full = Vec::with_capacity(inserted_rows.len());
                while let Some(r) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                    let mut vals = Vec::with_capacity(tmeta.columns.len());
                    for (ci, cm) in tmeta.columns.iter().enumerate() {
                        let raw = r.get_ref(ci).map_err(|e| self.map_sqlite_err(e))?;
                        vals.push(sqlite_value_to_sql_value(raw, &cm.sql_type)?);
                    }
                    out_full.push(vals);
                }
                out_full
            } else {
                inserted_rows
            };
            if let Some(out) = &ins.output {
                self.emit_output_rows_for_insert(out, &tmeta.columns, &full_rows, outputs)?;
            }
            if !self.nocount {
                outputs.push(ExecOutput::RowCount {
                    count,
                    is_select: false,
                });
            }
            if let Some(meta) = meta_opt {
                let all_cols: Vec<String> = meta.columns.iter().map(|c| c.name.clone()).collect();
                self.fire_triggers_for_event_with_cols(&meta, TriggerEvent::Insert, &full_rows, &[], &all_cols, outputs)?;
            }
            return Ok(());
        }

        // Enforce per-table SET IDENTITY_INSERT ON/OFF when an INSERT explicitly lists an IDENTITY column.
        if !is_temp_or_var_obj(&ins.table)
            && !ins.columns.is_empty()
            && let Ok(tmeta) = self.resolve_user_table(&ins.table)
            && let Some(id_col) = tmeta.columns.iter().find(|c| c.is_identity)
            && ins.columns.iter().any(|c| c.eq_ignore_ascii_case(&id_col.name))
        {
            let canon_key = format!(
                "{}.{}.{}",
                self.current_db_lower,
                tmeta.schema_name.to_ascii_lowercase(),
                tmeta.table_name.to_ascii_lowercase()
            );
            if self.identity_insert_table.as_deref() != Some(canon_key.as_str()) {
                return Err(SqlError::new(
                    544,
                    16,
                    1,
                    format!(
                        "Cannot insert explicit value for identity column in table '{}' when IDENTITY_INSERT is set to OFF.",
                        tmeta.table_name
                    ),
                ));
            }
        }

        // Handle explicit IDENTITY generation when:
        // - the IDENTITY column is not a single-column INTEGER PRIMARY KEY (SQLite won't auto-generate it), OR
        // - custom IDENTITY(seed, increment) != (1, 1)
        let mut owned_ins: Option<InsertStmt> = None;
        let mut custom_last_id: Option<i64> = None;
        let mut select_ident: Option<(String, i64, i64)> = None;
        let mut explicit_id_col: Option<(String, String, usize, i64)> = None;
        if let Ok(tmeta) = self.resolve_user_table(&ins.table) {
            let pk_count = tmeta.columns.iter().filter(|c| c.is_primary_key).count();
            if let Some((id_pos, id_col)) = tmeta
                .columns
                .iter()
                .enumerate()
                .find(|(_, c)| c.is_identity)
            {
                if ins.columns.iter().any(|c| c.eq_ignore_ascii_case(&id_col.name)) {
                    explicit_id_col = Some((
                        tmeta.physical_name.clone(),
                        id_col.name.clone(),
                        id_pos,
                        id_col.identity_increment,
                    ));
                } else if !id_col.is_primary_key
                    || pk_count > 1
                    || id_col.identity_seed != 1
                    || id_col.identity_increment != 1
                {
                    if !self.tx_staged_ops.is_empty() {
                        self.materialize_tx_to_sqlite()?;
                    }
                    let agg_fn = if id_col.identity_increment < 0 { "MIN" } else { "MAX" };
                    let cur_hwm: Option<i64> = self
                        .conn
                        .query_row(
                            &format!(
                                "SELECT {agg_fn}({}) FROM {}",
                                sqlite_ident(&id_col.name),
                                sqlite_ident(&tmeta.physical_name)
                            ),
                            [],
                            |r| r.get(0),
                        )
                        .ok()
                        .flatten();
                    let seq_max: Option<i64> = if id_col.identity_increment > 0 {
                        self.conn
                            .query_row(
                                "SELECT seq FROM sqlite_sequence WHERE name = ?1",
                                params![tmeta.physical_name],
                                |r| r.get(0),
                            )
                            .ok()
                    } else {
                        None
                    };
                    let hwm = match (cur_hwm, seq_max) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    };
                    let mut next_val = match hwm {
                        Some(v) => v + id_col.identity_increment,
                        None => id_col.identity_seed,
                    };
                    match &ins.source {
                        pockettsql_parser::InsertSource::Values(_) => {
                            let mut new_ins = ins.clone();
                            if new_ins.columns.is_empty() {
                                new_ins.columns = tmeta
                                    .columns
                                    .iter()
                                    .filter(|c| !c.is_identity && !c.is_computed)
                                    .map(|c| c.name.clone())
                                    .collect();
                            }
                            new_ins.columns.push(id_col.name.clone());
                            if let pockettsql_parser::InsertSource::Values(ref mut new_rows) = new_ins.source {
                                for r in new_rows.iter_mut() {
                                    r.push(Expr::Int(next_val.to_string()));
                                    custom_last_id = Some(next_val);
                                    next_val += id_col.identity_increment;
                                }
                            }
                            owned_ins = Some(new_ins);
                        }
                        pockettsql_parser::InsertSource::DefaultValues => {
                            let mut new_ins = ins.clone();
                            new_ins.columns = vec![id_col.name.clone()];
                            new_ins.source = pockettsql_parser::InsertSource::Values(vec![vec![Expr::Int(
                                next_val.to_string(),
                            )]]);
                            custom_last_id = Some(next_val);
                            owned_ins = Some(new_ins);
                        }
                        pockettsql_parser::InsertSource::Select(_) => {
                            select_ident = Some((
                                id_col.name.clone(),
                                next_val,
                                id_col.identity_increment,
                            ));
                        }
                        pockettsql_parser::InsertSource::Exec(_) => {}
                    }
                }
            }
        }

        let eff_ins = owned_ins.as_ref().unwrap_or(ins);
        let sel_ident_ref = select_ident
            .as_ref()
            .map(|(n, s, i)| (n.as_str(), *s, *i));
        let bound = bind_insert_with_identity(eff_ins, &self.conn, self, sel_ident_ref)?;
        let update_explicit_identity = |sess: &mut Self, inserted: Option<&Vec<Vec<SqlValue>>>, meta: Option<&TableMeta>| {
            if let Some(lid) = custom_last_id {
                sess.set_last_identity(lid);
            } else if let Some((phys_name, id_name, id_pos, inc)) = &explicit_id_col {
                if sess.rowcount > 0 {
                    let explicit_val = inserted
                        .and_then(|rows| rows.last())
                        .and_then(|r| r.get(*id_pos))
                        .and_then(|v| v.as_i64().ok().flatten())
                        .or_else(|| {
                            let last_rid = sess.conn.last_insert_rowid();
                            sess.conn
                                .query_row(
                                    &format!(
                                        "SELECT {} FROM {} WHERE rowid = ?1",
                                        sqlite_ident(id_name),
                                        sqlite_ident(phys_name)
                                    ),
                                    params![last_rid],
                                    |r| r.get::<_, i64>(0),
                                )
                                .ok()
                        });
                    if let Some(v) = explicit_val {
                        sess.set_last_identity(v);
                        if *inc > 0 {
                            let _ = sess.conn.execute(
                                "UPDATE sqlite_sequence SET seq = ?1 WHERE name = ?2 AND seq < ?1",
                                params![v, phys_name],
                            );
                        }
                    }
                }
            } else if let Some((id_name, start_v, inc)) = &select_ident {
                if let Some(rows) = inserted
                    && let Some(m) = meta
                    && let Some(idx) = m.columns.iter().position(|c| c.name.eq_ignore_ascii_case(id_name))
                    && let Some(last_v) = rows.last().and_then(|r| r.get(idx)).and_then(|v| v.as_i64().ok().flatten())
                {
                    sess.set_last_identity(last_v);
                } else if sess.rowcount > 0 {
                    sess.set_last_identity(*start_v + (sess.rowcount as i64 - 1) * *inc);
                }
            }
        };
        let Some(meta) = meta_opt else {
            self.run_bound_write(&bound, outputs)?;
            update_explicit_identity(self, None, None);
            return Ok(());
        };
        if !bound.output_columns.is_empty() || bound.sql.contains(" RETURNING ") {
            if bound.output_into.is_none() {
                return Err(SqlError::new(
                    334,
                    16,
                    1,
                    format!(
                        "The target table '{}' of the DML statement cannot have any enabled triggers if the statement contains an OUTPUT clause without INTO clause.",
                        meta.table_name
                    ),
                ));
            }
            self.run_bound_write(&bound, outputs)?;
            update_explicit_identity(self, None, Some(&meta));
            self.fire_triggers_for_event(&meta, TriggerEvent::Insert, &[], &[], outputs)?;
            return Ok(());
        }

        let col_list: Vec<String> = meta.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
        let sql_with_ret = format!("{} RETURNING {}", bound.sql, col_list.join(", "));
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
            while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let mut vals = Vec::with_capacity(meta.columns.len());
                for (i, c) in meta.columns.iter().enumerate() {
                    let raw = row.get_ref(i).map_err(|e| self.map_sqlite_err(e))?;
                    vals.push(sqlite_value_to_sql_value(raw, &c.sql_type)?);
                }
                rows.push(vals);
            }
            rows
        };
        let count = inserted_rows.len() as u64;
        self.rowcount = count as i32;
        if bound.track_identity && count > 0 {
            self.set_last_identity(self.conn.last_insert_rowid());
        }
        update_explicit_identity(self, Some(&inserted_rows), Some(&meta));
        self.fire_triggers_for_event(&meta, TriggerEvent::Insert, &inserted_rows, &[], outputs)?;
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count,
                is_select: false,
            });
        }
        Ok(())
    }

    pub(super) fn exec_update_with_triggers(
        &mut self,
        upd: &UpdateStmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if !upd.xml_modifies.is_empty() {
            let tm = self.resolve_user_table(&upd.target)?;
            let probe_del = DeleteStmt {
                ctes: Vec::new(),
                top: upd.top.clone(),
                target: upd.target.clone(),
                alias: upd.alias.clone(),
                output: None,
                from: upd.from.clone(),
                where_clause: upd.where_clause.clone(),
            };
            let bound = bind_delete(&probe_del, &self.conn, self)?;
            let sel_sql = bound
                .sql
                .replacen("DELETE FROM ", "SELECT rowid FROM ", 1);
            let sqlite_params: Vec<rusqlite::types::Value> = bound
                .params
                .iter()
                .map(sql_value_to_sqlite_param)
                .collect();
            let rowids: Vec<i64> = {
                let mut stmt = self
                    .conn
                    .prepare(&sel_sql)
                    .map_err(|e| self.map_sqlite_err(e))?;
                let mut rows = stmt
                    .query(rusqlite::params_from_iter(sqlite_params.iter()))
                    .map_err(|e| self.map_sqlite_err(e))?;
                let mut ids = Vec::new();
                while let Some(r) = rows.next().map_err(|e| self.map_sqlite_err(e))? {
                    ids.push(r.get(0).map_err(|e| self.map_sqlite_err(e))?);
                }
                ids
            };
            let vars_map = self.collect_xml_vars();
            let mut modified = 0u64;
            for rid in &rowids {
                for (col_name, dml) in &upd.xml_modifies {
                    let cmeta = tm
                        .columns
                        .iter()
                        .find(|c| c.name.eq_ignore_ascii_case(col_name))
                        .ok_or_else(|| SqlError::invalid_column(col_name))?;
                    let cur: Option<String> = self
                        .conn
                        .query_row(
                            &format!(
                                "SELECT {} FROM {} WHERE rowid = ?1",
                                sqlite_ident(&cmeta.name),
                                sqlite_ident(&tm.physical_name)
                            ),
                            params![rid],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(|e| self.map_sqlite_err(e))?
                        .flatten();
                    if let Some(xml_doc) = cur {
                        let next_xml =
                            pockettsql_catalog::xml::xml_modify(&xml_doc, dml, &vars_map)
                                .map_err(|e| SqlError::internal(format!("XML modify error: {e}")))?;
                        self.conn
                            .execute(
                                &format!(
                                    "UPDATE {} SET {} = ?1 WHERE rowid = ?2",
                                    sqlite_ident(&tm.physical_name),
                                    sqlite_ident(&cmeta.name)
                                ),
                                params![next_xml, rid],
                            )
                            .map_err(|e| self.map_sqlite_err(e))?;
                    }
                }
                modified += 1;
            }
            if !upd.assignments.is_empty() {
                let mut upd_reg = upd.clone();
                upd_reg.xml_modifies.clear();
                let bound_reg = bind_update(&upd_reg, &self.conn, self)?;
                return self.run_bound_write(&bound_reg, outputs);
            }
            self.rowcount = modified as i32;
            if !self.nocount {
                outputs.push(ExecOutput::RowCount {
                    count: modified,
                    is_select: false,
                });
            }
            return Ok(());
        }
        if let Some((io_meta, io_trigs)) = self.resolve_instead_of_target(&upd.target, TriggerEvent::Update)? {
            let del_sel = build_target_select(&upd.target, upd.alias.as_deref(), &upd.from, &upd.where_clause, upd.top.as_ref(), &io_meta.columns, None);
            let ins_sel = build_target_select(&upd.target, upd.alias.as_deref(), &upd.from, &upd.where_clause, upd.top.as_ref(), &io_meta.columns, Some(&upd.assignments));
            let del_rs = self.run_bound_query(&bind_select(&del_sel, &self.conn, self)?)?;
            let ins_rs = self.run_bound_query(&bind_select(&ins_sel, &self.conn, self)?)?;
            let count = ins_rs.rows.len() as u64;
            self.rowcount = count as i32;
            if !self.nocount {
                outputs.push(ExecOutput::RowCount { count, is_select: false });
            }
            return self.run_trigger_list(&io_meta, io_trigs, &ins_rs.rows, &del_rs.rows, true, outputs);
        }
        let meta_opt = self.has_active_triggers(&upd.target, TriggerEvent::Update)?;
        if upd.output.is_none() && meta_opt.is_none() {
            let bound = bind_update(upd, &self.conn, self)?;
            return self.run_bound_write(&bound, outputs);
        }

        let has_triggers = meta_opt.is_some();
        let meta = match meta_opt {
            Some(m) => m,
            None => self.resolve_user_table(&upd.target)?,
        };
        let mut upd_no_out = upd.clone();
        upd_no_out.output = None;
        let bound_no_out = bind_update(&upd_no_out, &self.conn, self)?;
        let bound_with_out = if upd.output.is_some() {
            Some(bind_update(upd, &self.conn, self)?)
        } else {
            None
        };

        let col_list: Vec<String> = meta.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
        let mut pre_rows: HashMap<i64, Vec<SqlValue>> = HashMap::new();
        {
            let snap_sql = format!(
                "SELECT rowid, {} FROM {}",
                col_list.join(", "),
                sqlite_ident(&meta.physical_name)
            );
            let mut stmt = self.conn.prepare(&snap_sql).map_err(|e| self.map_sqlite_err(e))?;
            let mut rows_iter = stmt.query([]).map_err(|e| self.map_sqlite_err(e))?;
            while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let rowid: i64 = row.get(0).map_err(|e| self.map_sqlite_err(e))?;
                let mut vals = Vec::with_capacity(meta.columns.len());
                for (i, c) in meta.columns.iter().enumerate() {
                    let raw = row.get_ref(i + 1).map_err(|e| self.map_sqlite_err(e))?;
                    vals.push(sqlite_value_to_sql_value(raw, &c.sql_type)?);
                }
                pre_rows.insert(rowid, vals);
            }
        }

        let sql_with_ret = format!("{} RETURNING rowid, {}", bound_no_out.sql, col_list.join(", "));
        let sqlite_params: Vec<rusqlite::types::Value> = bound_no_out
            .params
            .iter()
            .map(sql_value_to_sqlite_param)
            .collect();
        let mut inserted_rows = Vec::new();
        let mut deleted_rows = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare(&sql_with_ret)
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut rows_iter = stmt
                .query(rusqlite::params_from_iter(sqlite_params.iter()))
                .map_err(|e| self.map_sqlite_err(e))?;
            while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let rowid: i64 = row.get(0).map_err(|e| self.map_sqlite_err(e))?;
                let mut vals = Vec::with_capacity(meta.columns.len());
                for (i, c) in meta.columns.iter().enumerate() {
                    let raw = row.get_ref(i + 1).map_err(|e| self.map_sqlite_err(e))?;
                    vals.push(sqlite_value_to_sql_value(raw, &c.sql_type)?);
                }
                inserted_rows.push(vals);
                if let Some(old) = pre_rows.remove(&rowid) {
                    deleted_rows.push(old);
                }
            }
        }

        if let (Some(out), Some(bo)) = (&upd.output, &bound_with_out) {
            let mut out_rows = Vec::with_capacity(inserted_rows.len());
            for (new_r, old_r) in inserted_rows.iter().zip(deleted_rows.iter()) {
                out_rows.push(build_update_output_row(out, &meta.columns, old_r, new_r));
            }
            if let Some(target) = &bo.output_into {
                self.insert_output_rows(target, &out_rows)?;
            } else {
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: bo.output_columns.clone(),
                    rows: out_rows,
                }));
            }
        }

        let count = inserted_rows.len() as u64;
        self.rowcount = count as i32;
        let mut updated_col_names: Vec<String> = upd
            .assignments
            .iter()
            .map(|(c, _)| c.clone())
            .collect();
        for (c, _) in &upd.xml_modifies {
            updated_col_names.push(c.clone());
        }
        if has_triggers {
            self.fire_triggers_for_event_with_cols(
                &meta,
                TriggerEvent::Update,
                &inserted_rows,
                &deleted_rows,
                &updated_col_names,
                outputs,
            )?;
        }
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count,
                is_select: false,
            });
        }
        Ok(())
    }

    pub(super) fn exec_delete_with_triggers(
        &mut self,
        del: &DeleteStmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        if let Some((io_meta, io_trigs)) = self.resolve_instead_of_target(&del.target, TriggerEvent::Delete)? {
            let del_sel = build_target_select(&del.target, del.alias.as_deref(), &del.from, &del.where_clause, del.top.as_ref(), &io_meta.columns, None);
            let del_rs = self.run_bound_query(&bind_select(&del_sel, &self.conn, self)?)?;
            let count = del_rs.rows.len() as u64;
            self.rowcount = count as i32;
            if !self.nocount {
                outputs.push(ExecOutput::RowCount { count, is_select: false });
            }
            return self.run_trigger_list(&io_meta, io_trigs, &[], &del_rs.rows, true, outputs);
        }
        let meta_opt = self.has_active_triggers(&del.target, TriggerEvent::Delete)?;
        let bound = bind_delete(del, &self.conn, self)?;
        let Some(meta) = meta_opt else {
            return self.run_bound_write(&bound, outputs);
        };
        if !bound.output_columns.is_empty() || bound.sql.contains(" RETURNING ") {
            if bound.output_into.is_none() {
                return Err(SqlError::new(
                    334,
                    16,
                    1,
                    format!(
                        "The target table '{}' of the DML statement cannot have any enabled triggers if the statement contains an OUTPUT clause without INTO clause.",
                        meta.table_name
                    ),
                ));
            }
            self.run_bound_write(&bound, outputs)?;
            self.fire_triggers_for_event(&meta, TriggerEvent::Delete, &[], &[], outputs)?;
            return Ok(());
        }

        let col_list: Vec<String> = meta.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
        let sql_with_ret = format!("{} RETURNING {}", bound.sql, col_list.join(", "));
        let sqlite_params: Vec<rusqlite::types::Value> = bound
            .params
            .iter()
            .map(sql_value_to_sqlite_param)
            .collect();
        let deleted_rows = {
            let mut stmt = self
                .conn
                .prepare(&sql_with_ret)
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut rows_iter = stmt
                .query(rusqlite::params_from_iter(sqlite_params.iter()))
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut rows = Vec::new();
            while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let mut vals = Vec::with_capacity(meta.columns.len());
                for (i, c) in meta.columns.iter().enumerate() {
                    let raw = row.get_ref(i).map_err(|e| self.map_sqlite_err(e))?;
                    vals.push(sqlite_value_to_sql_value(raw, &c.sql_type)?);
                }
                rows.push(vals);
            }
            rows
        };
        let count = deleted_rows.len() as u64;
        self.rowcount = count as i32;
        self.fire_triggers_for_event(&meta, TriggerEvent::Delete, &[], &deleted_rows, outputs)?;
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count,
                is_select: false,
            });
        }
        Ok(())
    }

    pub(super) fn fire_triggers_for_event(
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

    pub(super) fn fire_triggers_for_event_with_cols(
        &mut self,
        meta: &TableMeta,
        ev: TriggerEvent,
        inserted_rows: &[Vec<SqlValue>],
        deleted_rows: &[Vec<SqlValue>],
        updated_col_names: &[String],
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let trigs = self.triggers_for_table_cached(meta.object_id)?;
        let matching: Vec<_> = trigs
            .into_iter()
            .filter(|t| {
                !t.is_instead_of
                    && !t.is_disabled
                    && match ev {
                        TriggerEvent::Insert => t.on_insert,
                        TriggerEvent::Update => t.on_update,
                        TriggerEvent::Delete => t.on_delete,
                    }
            })
            .collect();
        if matching.is_empty() {
            return Ok(());
        }
        let upd_entry = build_columns_updated_entry(meta, updated_col_names);
        self.runtime.write().trigger_updated_cols.push(upd_entry);
        let res = self.run_trigger_list(meta, matching, inserted_rows, deleted_rows, false, outputs);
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
        if self.nestlevel >= 32 || self.trigger_depth >= 32 {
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
                name: c.name.clone(),
                sql_type: c.sql_type.clone(),
                nullable: Some(true),
                identity: None,
                default: None,
                is_primary_key: false,
                is_unique: false,
                references: None,
                fk_constraint_name: None,
                collation: None,
                computed_expr: None,
                persisted: false,
                check_expr: None,
                check_constraint_name: None,
                pk_constraint_name: None,
                uq_constraint_name: None,
                is_row_start: false,
                is_row_end: false,
                masking_function: None,
                encrypted_with: None,
            })
            .collect();
        let col_names: Vec<String> = meta.columns.iter().map(|c| c.name.clone()).collect();

        let prev_ins = self.temp_tables.remove("inserted");
        let prev_del = self.temp_tables.remove("deleted");

        let ins_meta = self.create_temp_table("inserted", &col_defs, &[], false)?;
        let del_meta = self.create_temp_table("deleted", &col_defs, &[], false)?;
        self.insert_rows_into_physical(&ins_meta.physical_name, &col_names, inserted_rows)?;
        self.insert_rows_into_physical(&del_meta.physical_name, &col_names, deleted_rows)?;

        let mut trig_vars = HashMap::new();
        std::mem::swap(&mut self.vars, &mut trig_vars);
        let prev_scope_id = self.scope_identity.take();
        self.trigger_depth += 1;
        self.nestlevel += 1;

        let mut trig_res = Ok(());
        for t in matching {
            if self
                .active_trigger_stack
                .iter()
                .any(|(oid, _)| *oid == t.object_id)
            {
                continue;
            }
            if is_instead_of {
                self.active_instead_of.push(t.object_id);
            }
            self.active_trigger_stack.push((t.object_id, is_instead_of));
            self.proc_stack.push(t.name.clone());
            self.proc_id_stack.push(t.object_id);
            {
                let mut rt = self.runtime.write();
                rt.trigger_stack = self.active_trigger_stack.clone();
                rt.proc_id = t.object_id;
            }
            if let Ok(batch) = parse_batch(&t.definition)
                && let Some(Stmt::CreateTrigger(ct)) = batch.statements.first()
            {
                self.hoist_declares(&ct.body);
                match self.exec_stmt_list(&ct.body, outputs) {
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
                    Err(e) => {
                        trig_res = Err(e);
                    }
                }
            }
            if trig_res.is_err() && self.error_origin_proc.is_none() {
                self.error_origin_proc = self.proc_stack.last().cloned();
            }
            self.proc_id_stack.pop();
            self.proc_stack.pop();
            self.active_trigger_stack.pop();
            {
                let mut rt = self.runtime.write();
                rt.trigger_stack = self.active_trigger_stack.clone();
                rt.proc_id = *self.proc_id_stack.last().unwrap_or(&0);
            }
            if is_instead_of {
                self.active_instead_of.pop();
            }
            if trig_res.is_err() {
                break;
            }
        }

        self.nestlevel -= 1;
        self.trigger_depth -= 1;
        self.scope_identity = prev_scope_id;
        std::mem::swap(&mut self.vars, &mut trig_vars);
        let _ = self.drop_temp_table("inserted", true);
        let _ = self.drop_temp_table("deleted", true);
        if let Some(p) = prev_ins {
            self.temp_tables.insert("inserted".into(), p);
        }
        if let Some(p) = prev_del {
            self.temp_tables.insert("deleted".into(), p);
        }

        trig_res
    }

}

impl Session {
    pub(super) fn exec_dbcc(&mut self, stmt: &DbccStmt, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        match stmt {
            DbccStmt::FreeProcCache { no_infomsgs } => {
                self.parse_cache.clear();
                self.plan_cache.clear();
                self.write_plan_cache.clear();
                self.pdef_cache.clear();
                self.fast_stmts.clear();
                self.local_plan_l1.clear();
                self.local_write_l1.clear();
                self.local_parse_cache.borrow_mut().1.clear();
                if !*no_infomsgs {
                    outputs.push(ExecOutput::Message(
                        "DBCC execution completed. If DBCC printed error messages, contact your system administrator.".into(),
                    ));
                }
                Ok(())
            }
            DbccStmt::DropCleanBuffers { no_infomsgs } => {
                self.fast_stmts.clear();
                self.conn.flush_prepared_statement_cache();
                if !*no_infomsgs {
                    outputs.push(ExecOutput::Message(
                        "DBCC execution completed. If DBCC printed error messages, contact your system administrator.".into(),
                    ));
                }
                Ok(())
            }
            DbccStmt::UserOptions => {
                let iso_str = match self.isolation_level {
                    IsolationLevel::ReadUncommitted => "read uncommitted",
                    IsolationLevel::ReadCommitted => "read committed",
                    IsolationLevel::ReadCommittedSnapshot => "read committed snapshot",
                    IsolationLevel::RepeatableRead => "repeatable read",
                    IsolationLevel::Serializable => "serializable",
                    IsolationLevel::Snapshot => "snapshot",
                };
                let on_off = |b: bool| if b { "SET" } else { "OFF" };
                let entries: Vec<(&str, String)> = vec![
                    ("textsize", self.textsize.to_string()),
                    ("language", self.language.clone()),
                    ("dateformat", self.dateformat.clone()),
                    ("datefirst", self.datefirst.to_string()),
                    ("lock_timeout", self.lock_timeout_ms.to_string()),
                    ("quoted_identifier", on_off(self.quoted_identifier).into()),
                    ("arithabort", on_off(self.arithabort).into()),
                    ("ansi_null_dflt_on", on_off(self.ansi_null_dflt_on).into()),
                    ("ansi_warnings", on_off(self.ansi_warnings).into()),
                    ("ansi_padding", on_off(self.ansi_padding).into()),
                    ("ansi_nulls", on_off(self.ansi_nulls).into()),
                    ("concat_null_yields_null", on_off(self.concat_null_yields_null).into()),
                    ("isolation level", iso_str.into()),
                    ("deadlock_priority", self.deadlock_priority.to_string()),
                ];
                let rows = entries
                    .into_iter()
                    .map(|(k, v)| vec![SqlValue::String(k.into()), SqlValue::String(v)])
                    .collect();
                outputs.push(ExecOutput::ResultSet(ResultSet {
                    columns: vec![
                        ColumnMeta::new("Set Option", SqlType::NVarChar(Some(64)), false, false),
                        ColumnMeta::new("Value", SqlType::NVarChar(Some(128)), false, false),
                    ],
                    rows,
                }));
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
                    let rows = if self.trancount > 0 {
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
                    if self.trancount > 0 {
                        outputs.push(ExecOutput::Message(format!(
                            "Transaction information for database '{db}'.\nOldest active transaction:\n    SPID (server process ID): {}",
                            self.session_id
                        )));
                    } else {
                        outputs.push(ExecOutput::Message(format!(
                            "No active open transactions for database '{db}'."
                        )));
                    }
                }
                Ok(())
            }
            DbccStmt::InputBuffer { spid } => {
                let info = if *spid == self.session_id as i64 || *spid <= 0 {
                    self.last_input_sql.clone()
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
                    .find(|(_, n, _, _)| n.eq_ignore_ascii_case(database))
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
