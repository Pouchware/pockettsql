use super::*;

impl Session {
    pub(super) fn parse_pdef_shared(&self, pdef_trimmed: &str) -> Result<Arc<[CachedVarDecl]>, SqlError> {
        if let Some(cached) = self.pdef_cache.get(pdef_trimmed) {
            return Ok(cached);
        }
        let decl_sql = format!("DECLARE {pdef_trimmed}");
        let decl_batch = parse_batch(&decl_sql)?;
        let vec_decls: Vec<CachedVarDecl> = if let Some(Stmt::Declare(d)) = decl_batch.statements.first() {
            d.iter()
                .map(|vd| CachedVarDecl {
                    orig_name: Box::from(vd.name.as_str()),
                    name_lower: Box::from(vd.name.to_ascii_lowercase().as_str()),
                    sql_type: vd.sql_type.clone(),
                    default_init: vd.init.clone(),
                })
                .collect()
        } else {
            Vec::new()
        };
        let arc: Arc<[CachedVarDecl]> = Arc::from(vec_decls);
        if pdef_trimmed.len() <= 2048 {
            self.pdef_cache.insert(pdef_trimmed, Arc::clone(&arc));
        }
        Ok(arc)
    }

    /// Zero-allocation fast-path execution for steady-state cached `SELECT` batches and
    /// parameterized `sp_executesql` RPCs. Returns `Ok(None)` when the statement requires the
    /// general execution pipeline (multi-statement, DML, non-default SET flags, CBO planner,
    /// triggers/RLS/DDM/AE, or sink abort on large streaming payloads).
    pub fn execute_compiled_select_streaming<S: CompiledRowSink>(
        &mut self,
        sql: &str,
        pdef: &str,
        rpc_args: &[(&str, FastRpcVal<'_>)],
        client_ce: bool,
        sink: &mut S,
    ) -> Result<Option<u64>, SqlError> {
        let pdef_trimmed = pdef.trim();
        if self.fmtonly
            || self.noexec
            || self.showplan_text
            || self.showplan_xml
            || self.showplan_all
            || self.stats_io
            || self.stats_time
            || self.parseonly
            || self.numeric_roundabort
            || self.textsize < 2_147_483_647
            || self.implicit_transactions
            || self.trancount != 0
            || self.tx_had_ddl
            || !self.tx_staged_ops.is_empty()
            || self.has_nondefault_planner_set_options()
            || self.isolation_level != IsolationLevel::ReadCommitted
            || !self.user_stack.is_empty()
            || (pdef_trimmed.is_empty() && !self.vars.is_empty())
            || (!pdef_trimmed.is_empty() && rpc_args.is_empty())
            || sql.len() > 8192
            || pdef.len() > 2048
        {
            return Ok(None);
        }

        if pdef_trimmed.is_empty() && rpc_args.is_empty() {
            let mut exec_args = [("", FastRpcVal::Null); 16];
            if let Some((stmt_sql, pdef_sql, n_args)) =
                try_scan_sql_batch_sp_executesql(sql, &mut exec_args)
            {
                let pdef_sub = pdef_sql.trim();
                if pdef_sub.len() <= 2048 {
                    return self.execute_compiled_select_inner(
                        stmt_sql,
                        pdef_sub,
                        &exec_args[..n_args],
                        client_ce,
                        sink,
                    );
                }
                return Ok(None);
            }

            let mut norm_sql = std::mem::take(&mut self.fast_norm_sql);
            let mut norm_pdef = std::mem::take(&mut self.fast_norm_pdef);
            let mut sp_args = [("", FastRpcVal::Null); 8];
            let n_sp = try_simple_parameterize(sql, &mut norm_sql, &mut norm_pdef, &mut sp_args);
            if n_sp > 0 {
                let res = self.execute_compiled_select_inner(
                    &norm_sql,
                    &norm_pdef,
                    &sp_args[..n_sp],
                    client_ce,
                    sink,
                );
                if norm_sql.capacity() > 4096 {
                    norm_sql = String::new();
                }
                if norm_pdef.capacity() > 1024 {
                    norm_pdef = String::new();
                }
                self.fast_norm_sql = norm_sql;
                self.fast_norm_pdef = norm_pdef;
                return res;
            }
            self.fast_norm_sql = norm_sql;
            self.fast_norm_pdef = norm_pdef;
        }

        self.execute_compiled_select_inner(sql, pdef_trimmed, rpc_args, client_ce, sink)
    }

    fn execute_compiled_select_inner<S: CompiledRowSink>(
        &mut self,
        sql: &str,
        pdef_trimmed: &str,
        rpc_args: &[(&str, FastRpcVal<'_>)],
        client_ce: bool,
        sink: &mut S,
    ) -> Result<Option<u64>, SqlError> {
        let first_b = sql.as_bytes().iter().copied().find(|b| !b.is_ascii_whitespace());
        if !matches!(first_b, Some(b'S' | b's' | b'(')) {
            return Ok(None);
        }
        let seq = self.fast_exec_seq;
        self.fast_exec_seq = seq.wrapping_add(1);
        let sample_timing = (seq & 15) == 0 || self.slow_threshold_enabled;
        let started = if sample_timing {
            Some(std::time::Instant::now())
        } else {
            None
        };
        if self.cancel_flag.load(Ordering::Relaxed) {
            self.cancel_flag.store(false, Ordering::Release);
        }
        self.maybe_sync_db_cache();

        let cur_ver = self.db_schema_ver.load(Ordering::Relaxed);

        // Fast L1 hit without hashing or Arc refcount traffic when matching the MRU entry.
        let l1_idx = if let Some(e0) = self.local_plan_l1.first()
            && e0.schema_ver == cur_ver
            && &*e0.sql == sql
            && &*e0.pdef == pdef_trimmed
            && *e0.db_lower == *self.current_db_lower
        {
            0
        } else {
            let key_hash = hash_plan_key(&self.current_db_lower, cur_ver, sql, pdef_trimmed);
            if let Some(pos) = self.local_plan_l1.iter().position(|e| {
                e.hash == key_hash
                    && e.schema_ver == cur_ver
                    && *e.db_lower == *self.current_db_lower
                    && &*e.sql == sql
                    && &*e.pdef == pdef_trimmed
            }) {
                self.local_plan_l1.swap(0, pos);
                0
            } else if let Some((db_k, sql_k, pdef_k, hit)) =
                self.plan_cache
                    .get(key_hash, &self.current_db_lower, cur_ver, sql, pdef_trimmed)
            {
                if self.local_plan_l1.len() >= 16 {
                    self.local_plan_l1.pop();
                }
                self.local_plan_l1.push(LocalPlanL1Entry {
                    hash: key_hash,
                    schema_ver: cur_ver,
                    db_lower: db_k,
                    sql: sql_k,
                    pdef: pdef_k,
                    plan: hit,
                    stmt_gen: 0,
                    raw_stmt: std::ptr::null_mut(),
                });
                let last = self.local_plan_l1.len() - 1;
                self.local_plan_l1.swap(0, last);
                0
            } else {
                if contains_ascii_ignore_case(pdef_trimmed, "out")
                    || contains_ascii_ignore_case(sql, "query_store")
                    || contains_ascii_ignore_case(sql, "__sys_")
                    || contains_ascii_ignore_case(sql, "sys.")
                    || contains_ascii_ignore_case(sql, "formatmessage")
                {
                    return Ok(None);
                }
                let entry = self.parse_cached(sql)?;
                if entry.has_write || entry.has_ddl {
                    return Ok(None);
                }
                let batches = entry.batches;
                if batches.len() != 1 || batches[0].statements.len() != 1 {
                    return Ok(None);
                }
                let Stmt::Select(sel) = &batches[0].statements[0] else {
                    return Ok(None);
                };
                if !select_is_compiled_cacheable(sel) {
                    return Ok(None);
                }
                if self.select_has_rls_ddm_crypto_or_temporal(sel)? {
                    return Ok(None);
                }

                let pdef_decls = if pdef_trimmed.is_empty() {
                    None
                } else {
                    Some(self.parse_pdef_shared(pdef_trimmed)?)
                };

                let mut dummy_vars = HashMap::new();
                if let Some(decls) = &pdef_decls {
                    dummy_vars.reserve(decls.len());
                    for (i, d) in decls.iter().enumerate() {
                        let fv = find_fast_rpc_arg(rpc_args, &d.name_lower, Some(i));
                        let sv = fast_rpc_val_to_sql_value(fv, &d.sql_type)?;
                        dummy_vars.insert(d.name_lower.to_string(), (d.sql_type.clone(), sv));
                    }
                }
                let saved_vars = std::mem::replace(&mut self.vars, dummy_vars);

                let bind_attempt = (|| -> Result<Option<Arc<CompiledSelectPlan>>, SqlError> {
                    let (sel_rw, mstvf_temps) = self.materialize_mstvfs_in_select(sel)?;
                    if sel_rw.is_some() {
                        self.drop_mstvf_temps(&mstvf_temps);
                        return Ok(None);
                    }
                    let planner_cfg = pockettsql_planner::PlannerConfig {
                        parallel_db_path: self.instance.parallel_read_db_path(&self.current_db_cached),
                        maxdop: sel.query_hints.maxdop.unwrap_or(0) as usize,
                        trancount: 0,
                        force_for_showplan: false,
                        work_mem_bytes: self.metrics.work_mem_bytes.load(Ordering::Relaxed),
                    };
                    if pockettsql_planner::will_intercept_select(sel, &self.conn, self, planner_cfg) {
                        return Ok(None);
                    }
                    let rw_sel = pockettsql_planner::rewrite_select(sel);
                    let exec_sel = rw_sel.as_ref().unwrap_or(sel);
                    let bound = bind_select(exec_sel, &self.conn, self)?;
                    if bound.has_volatile_sysvar
                        || bound.params.len() > 64
                        || bound.columns.iter().any(|c| c.crypto_meta.is_some())
                    {
                        return Ok(None);
                    }
                    let mut slots = Vec::with_capacity(bound.params.len());
                    for (val, origin) in bound.params.iter().zip(bound.param_origins.iter()) {
                        match origin {
                            BoundParamOrigin::Literal => {
                                slots.push(CompiledParamSlot::Literal(sql_value_to_sqlite_param(val)));
                            }
                            BoundParamOrigin::Var(var_lower) => {
                                let Some((param_pos, sql_type)) = pdef_decls.as_ref().and_then(|decls| {
                                    decls
                                        .iter()
                                        .enumerate()
                                        .find(|(_, d)| &*d.name_lower == var_lower.as_str())
                                        .map(|(i, d)| (i, d.sql_type.clone()))
                                }) else {
                                    return Ok(None);
                                };
                                slots.push(CompiledParamSlot::RpcVar {
                                    var_lower: Box::from(var_lower.as_str()),
                                    var_with_at: Box::from(format!("@{var_lower}")),
                                    param_pos,
                                    sql_type,
                                });
                            }
                        }
                    }
                    let col_kinds: Box<[FastColKind]> = bound
                        .columns
                        .iter()
                        .map(|c| FastColKind::from_sql_type(&c.sql_type))
                        .collect();
                    Ok(Some(Arc::new(CompiledSelectPlan {
                        sqlite_sql: Box::from(bound.sql.as_str()),
                        columns: bound.columns.into_boxed_slice(),
                        col_kinds,
                        slots: slots.into_boxed_slice(),
                        qs_entry: self.query_store.get_or_create_entry(sql),
                        colmeta_wire: std::sync::OnceLock::new(),
                        colmeta_ce_wire: std::sync::OnceLock::new(),
                    })))
                })();

                self.vars = saved_vars;
                let Some(built) = bind_attempt? else {
                    return Ok(None);
                };
                let (db_k, sql_k, pdef_k, cached) = self.plan_cache.insert(
                    key_hash,
                    &self.current_db_lower,
                    cur_ver,
                    sql,
                    pdef_trimmed,
                    built,
                );
                if self.local_plan_l1.len() >= 16 {
                    self.local_plan_l1.pop();
                }
                self.local_plan_l1.push(LocalPlanL1Entry {
                    hash: key_hash,
                    schema_ver: cur_ver,
                    db_lower: db_k,
                    sql: sql_k,
                    pdef: pdef_k,
                    plan: cached,
                    stmt_gen: 0,
                    raw_stmt: std::ptr::null_mut(),
                });
                let last = self.local_plan_l1.len() - 1;
                self.local_plan_l1.swap(0, last);
                0
            }
        };

        let cur_stmt_gen = self.fast_stmts.generation;
        let raw_stmt = {
            let entry = &mut self.local_plan_l1[l1_idx];
            if entry.stmt_gen == cur_stmt_gen && !entry.raw_stmt.is_null() {
                entry.raw_stmt
            } else {
                let s = match self.fast_stmts.get_or_prepare(&self.conn, &entry.plan, cur_ver) {
                    Ok(s) => s,
                    Err(e) => return Err(self.map_sqlite_err(e)),
                };
                entry.stmt_gen = self.fast_stmts.generation;
                entry.raw_stmt = s;
                s
            }
        };
        // Epoch-validated WAL read snapshot: skips per-SELECT fcntl/shm read-mark locks
        // while no writes have committed to this DB (linearizable via db_write_epoch).
        if self.read_snap_allowed {
            let cur_ep = self.db_write_epoch.load(Ordering::Acquire);
            if self.read_snap_active && (self.read_snap_epoch != cur_ep || self.read_snap_ops >= 4096) {
                self.release_read_snapshot();
            }
            if !self.read_snap_active {
                let rc = unsafe {
                    rusqlite::ffi::sqlite3_exec(
                        self.conn.handle(),
                        c"BEGIN DEFERRED;".as_ptr(),
                        None,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                if rc == rusqlite::ffi::SQLITE_OK {
                    self.read_snap_active = true;
                    self.read_snap_epoch = cur_ep;
                    self.read_snap_ops = 0;
                }
            }
            self.read_snap_ops += 1;
        }

        let plan = &self.local_plan_l1[l1_idx].plan;
        let mut guard = FastStmtGuard(raw_stmt, false);

        for (slot_idx, slot) in plan.slots.iter().enumerate() {
            let bind_idx = (slot_idx + 1) as std::ffi::c_int;
            let rc = match slot {
                CompiledParamSlot::Literal(v) => {
                    if matches!(v, rusqlite::types::Value::Text(_) | rusqlite::types::Value::Blob(_)) {
                        guard.1 = true;
                    }
                    bind_raw_sqlite_value(raw_stmt, bind_idx, v)
                }
                CompiledParamSlot::RpcVar {
                    var_lower,
                    var_with_at,
                    param_pos,
                    sql_type,
                } => {
                    let fv = find_fast_rpc_arg_exact(rpc_args, var_with_at, var_lower, *param_pos);
                    if matches!(fv, FastRpcVal::Str(_) | FastRpcVal::Bin(_)) {
                        guard.1 = true;
                    }
                    bind_fast_rpc_param_raw(raw_stmt, bind_idx, fv, sql_type)
                }
            };
            if rc != rusqlite::ffi::SQLITE_OK {
                guard.1 = true;
                drop(guard);
                return Err(self.map_sqlite_err(raw_sqlite_error(&self.conn, rc)));
            }
        }

        let colmeta_slot = if client_ce {
            &plan.colmeta_ce_wire
        } else {
            &plan.colmeta_wire
        };
        sink.on_columns_cached(&plan.columns, colmeta_slot);
        let cols = &plan.columns;
        let kinds = &plan.col_kinds;
        let mut row_count = 0u64;
        loop {
            let rc = unsafe { rusqlite::ffi::sqlite3_step(raw_stmt) };
            if rc == rusqlite::ffi::SQLITE_ROW {
                if sink.should_abort() {
                    return Ok(None);
                }
                sink.on_row_start();
                for cidx in 0..cols.len() {
                    let col = &cols[cidx];
                    let cell =
                        unsafe { read_fast_cell_direct(raw_stmt, cidx as std::ffi::c_int, kinds[cidx], &col.sql_type)? };
                    sink.on_cell(col, cell);
                }
                row_count += 1;
            } else if rc == rusqlite::ffi::SQLITE_DONE {
                break;
            } else {
                drop(guard);
                return Err(self.map_sqlite_err(raw_sqlite_error(&self.conn, rc)));
            }
        }
        drop(guard);

        self.rowcount = row_count as i32;
        if let Some(started_at) = started {
            let batch_count = self.pending_fast_queries + 1;
            self.pending_fast_queries = 0;
            let elapsed_us = started_at.elapsed().as_micros() as u64;
            self.metrics
                .inc_queries_by_for_session(self.session_id, batch_count);
            if let Some(ref qs) = self.local_plan_l1[l1_idx].plan.qs_entry {
                let now_ms = self.query_store.epoch_ms_from(started_at);
                self.query_store.record_entry_batch_for_session(
                    qs,
                    self.session_id,
                    batch_count,
                    elapsed_us.saturating_mul(batch_count),
                    elapsed_us,
                    now_ms,
                );
            }
            self.metrics
                .record_query_duration_for_session(self.session_id, elapsed_us);
        } else {
            self.pending_fast_queries += 1;
        }
        Ok(Some(row_count))
    }

    /// Zero-allocation compiled DML fast path for steady-state single-statement `INSERT`/`UPDATE`/`DELETE`
    /// (both parameterized RPC `sp_executesql`, `EXEC sp_executesql`, and simple-parameterized ad-hoc SQL).
    /// Returns `Ok(None)` when the statement requires the general execution pipeline (triggers, RLS,
    /// temporal, CDC/CT, OUTPUT, multi-statement, active transaction, non-sysadmin RBAC, etc.).
    pub fn execute_compiled_dml_fast(
        &mut self,
        sql: &str,
        pdef: &str,
        rpc_args: &[(&str, FastRpcVal<'_>)],
    ) -> Result<Option<CompiledDmlOutcome>, SqlError> {
        let pdef_trimmed = pdef.trim();
        if self.fmtonly
            || self.noexec
            || self.showplan_text
            || self.showplan_xml
            || self.showplan_all
            || self.stats_io
            || self.stats_time
            || self.parseonly
            || self.numeric_roundabort
            || self.implicit_transactions
            || self.trancount != 0
            || self.tx_had_ddl
            || !self.tx_staged_ops.is_empty()
            || self.identity_insert_table.is_some()
            || self.trigger_depth > 0
            || !self.user_stack.is_empty()
            || (!self.is_sysadmin_login && !self.is_current_principal_sysadmin())
            || self.instance.has_wal_archiver()
            || self.instance.has_replication_hook()
            || (pdef_trimmed.is_empty() && !self.vars.is_empty())
            || (!pdef_trimmed.is_empty() && rpc_args.is_empty())
            || sql.len() > 8192
            || pdef.len() > 2048
        {
            return Ok(None);
        }

        if pdef_trimmed.is_empty() && rpc_args.is_empty() {
            let mut exec_args = [("", FastRpcVal::Null); 16];
            if let Some((stmt_sql, pdef_sql, n_args)) =
                try_scan_sql_batch_sp_executesql(sql, &mut exec_args)
            {
                let pdef_sub = pdef_sql.trim();
                if pdef_sub.len() <= 2048 {
                    return self.execute_compiled_dml_inner(
                        stmt_sql,
                        pdef_sub,
                        &exec_args[..n_args],
                    );
                }
                return Ok(None);
            }

            let mut norm_sql = std::mem::take(&mut self.fast_norm_sql);
            let mut norm_pdef = std::mem::take(&mut self.fast_norm_pdef);
            let mut sp_args = [("", FastRpcVal::Null); 8];
            let n_sp = try_simple_parameterize_dml(sql, &mut norm_sql, &mut norm_pdef, &mut sp_args);
            if n_sp > 0 {
                let res = self.execute_compiled_dml_inner(&norm_sql, &norm_pdef, &sp_args[..n_sp]);
                if norm_sql.capacity() > 4096 {
                    norm_sql = String::new();
                }
                if norm_pdef.capacity() > 1024 {
                    norm_pdef = String::new();
                }
                self.fast_norm_sql = norm_sql;
                self.fast_norm_pdef = norm_pdef;
                return res;
            }
            self.fast_norm_sql = norm_sql;
            self.fast_norm_pdef = norm_pdef;
        }

        self.execute_compiled_dml_inner(sql, pdef_trimmed, rpc_args)
    }

    fn execute_compiled_dml_inner(
        &mut self,
        sql: &str,
        pdef_trimmed: &str,
        rpc_args: &[(&str, FastRpcVal<'_>)],
    ) -> Result<Option<CompiledDmlOutcome>, SqlError> {
        let first_b = sql.as_bytes().iter().copied().find(|b| !b.is_ascii_whitespace());
        if !matches!(first_b, Some(b'I' | b'i' | b'U' | b'u' | b'D' | b'd')) {
            return Ok(None);
        }
        let seq = self.fast_exec_seq;
        self.fast_exec_seq = seq.wrapping_add(1);
        let sample_timing = (seq & 15) == 0 || self.slow_threshold_enabled;
        let started = if sample_timing {
            Some(std::time::Instant::now())
        } else {
            None
        };
        if self.cancel_flag.load(Ordering::Relaxed) {
            self.cancel_flag.store(false, Ordering::Release);
        }
        self.maybe_sync_db_cache();

        let cur_ver = self.db_schema_ver.load(Ordering::Relaxed);

        let l1_idx = if let Some(e0) = self.local_write_l1.first()
            && e0.schema_ver == cur_ver
            && &*e0.sql == sql
            && &*e0.pdef == pdef_trimmed
            && *e0.db_lower == *self.current_db_lower
        {
            0
        } else {
            let key_hash = hash_plan_key(&self.current_db_lower, cur_ver, sql, pdef_trimmed);
            if let Some(pos) = self.local_write_l1.iter().position(|e| {
                e.hash == key_hash
                    && e.schema_ver == cur_ver
                    && *e.db_lower == *self.current_db_lower
                    && &*e.sql == sql
                    && &*e.pdef == pdef_trimmed
            }) {
                self.local_write_l1.swap(0, pos);
                0
            } else if let Some((db_k, sql_k, pdef_k, hit)) =
                self.write_plan_cache
                    .get(key_hash, &self.current_db_lower, cur_ver, sql, pdef_trimmed)
            {
                if self.local_write_l1.len() >= 16 {
                    self.local_write_l1.pop();
                }
                self.local_write_l1.push(LocalWriteL1Entry {
                    hash: key_hash,
                    schema_ver: cur_ver,
                    db_lower: db_k,
                    sql: sql_k,
                    pdef: pdef_k,
                    plan: hit,
                    stmt_gen: 0,
                    raw_stmt: std::ptr::null_mut(),
                });
                let last = self.local_write_l1.len() - 1;
                self.local_write_l1.swap(0, last);
                0
            } else {
                if contains_ascii_ignore_case(pdef_trimmed, "out")
                    || contains_ascii_ignore_case(sql, "__sys_")
                    || contains_ascii_ignore_case(sql, "sys.")
                {
                    return Ok(None);
                }
                let entry = self.parse_cached(sql)?;
                if !entry.has_write || entry.has_ddl {
                    return Ok(None);
                }
                let batches = entry.batches;
                if batches.len() != 1 || batches[0].statements.len() != 1 {
                    return Ok(None);
                }
                let (target_obj, tds_cur_cmd): (&ObjectName, u16) = match &batches[0].statements[0]
                {
                    Stmt::Insert(ins) => {
                        if ins.top.is_some()
                            || ins.output.is_some()
                            || !matches!(ins.source, pockettsql_parser::InsertSource::Values(_))
                            || is_temp_or_var_obj(&ins.table)
                            || ins.table.parts.len() > 2
                        {
                            return Ok(None);
                        }
                        (&ins.table, 0x00C3)
                    }
                    Stmt::Update(upd) => {
                        if !upd.ctes.is_empty()
                            || upd.top.is_some()
                            || upd.output.is_some()
                            || !upd.from.is_empty()
                            || !upd.var_assignments.is_empty()
                            || !upd.xml_modifies.is_empty()
                            || is_temp_or_var_obj(&upd.target)
                            || upd.target.parts.len() > 2
                        {
                            return Ok(None);
                        }
                        (&upd.target, 0x00C4)
                    }
                    Stmt::Delete(del) => {
                        if !del.ctes.is_empty()
                            || del.top.is_some()
                            || del.output.is_some()
                            || !del.from.is_empty()
                            || is_temp_or_var_obj(&del.target)
                            || del.target.parts.len() > 2
                        {
                            return Ok(None);
                        }
                        (&del.target, 0x00C5)
                    }
                    _ => return Ok(None),
                };

                let schema = target_obj.schema_name().unwrap_or("dbo");
                let tname = target_obj.table_name();
                let Some(tm) = self.find_table_cached(schema, tname)? else {
                    return Ok(None);
                };
                if self
                    .check_table_clustered_index_enabled(tm.object_id, &target_obj.display())
                    .is_err()
                {
                    return Ok(None);
                }
                if !find_triggers_for_table(&self.conn, tm.object_id)?.is_empty()
                    || find_temporal_meta(&self.conn, tm.object_id)?.is_some()
                    || !find_active_rls_policies(&self.conn, tm.object_id)?.is_empty()
                {
                    return Ok(None);
                }
                let has_cdc_ct_ae: i64 = self
                    .conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM __sys_ct_tables WHERE object_id = ?1) \
                         OR EXISTS(SELECT 1 FROM __sys_cdc_tables WHERE source_object_id = ?1) \
                         OR EXISTS(SELECT 1 FROM __sys_column_encryption WHERE object_id = ?1)",
                        params![tm.object_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                if has_cdc_ct_ae != 0 {
                    return Ok(None);
                }
                let has_disabled_constraint: i64 = self
                    .conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM __sys_check_constraints WHERE parent_object_id = ?1 AND is_disabled = 1) \
                         OR EXISTS(SELECT 1 FROM __sys_fks WHERE (parent_object_id = ?1 OR referenced_object_id = ?1) AND is_disabled = 1)",
                        params![tm.object_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(1);
                if has_disabled_constraint != 0 {
                    return Ok(None);
                }
                let (phys, filegroup): (String, String) = self
                    .conn
                    .query_row(
                        "SELECT physical_name, COALESCE(filegroup, 'PRIMARY') FROM __sys_tables WHERE object_id = ?1 LIMIT 1",
                        params![tm.object_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .map_err(|e| self.map_sqlite_err(e))?;
                let bare_phys = phys.split_once('.').map(|(_, b)| b).unwrap_or(&phys);
                let has_sqlite_triggers: i64 = self
                    .conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND LOWER(tbl_name) = LOWER(?1))",
                        params![bare_phys],
                        |r| r.get(0),
                    )
                    .unwrap_or(1);
                if has_sqlite_triggers != 0 {
                    return Ok(None);
                }
                let has_fks: i64 = self
                    .conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM __sys_fks WHERE parent_object_id = ?1 OR referenced_object_id = ?1)",
                        params![tm.object_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(1);

                let pdef_decls = if pdef_trimmed.is_empty() {
                    None
                } else {
                    Some(self.parse_pdef_shared(pdef_trimmed)?)
                };

                let mut dummy_vars = HashMap::new();
                if let Some(decls) = &pdef_decls {
                    dummy_vars.reserve(decls.len());
                    for (i, d) in decls.iter().enumerate() {
                        let fv = find_fast_rpc_arg(rpc_args, &d.name_lower, Some(i));
                        let sv = fast_rpc_val_to_sql_value(fv, &d.sql_type)?;
                        dummy_vars.insert(d.name_lower.to_string(), (d.sql_type.clone(), sv));
                    }
                }
                let saved_vars = std::mem::replace(&mut self.vars, dummy_vars);

                let cur_db = self.current_db_cached.clone();
                let bind_attempt = (|| -> Result<Option<Arc<CompiledWritePlan>>, SqlError> {
                    let bound = match &batches[0].statements[0] {
                        Stmt::Insert(ins) => bind_insert(ins, &self.conn, self)?,
                        Stmt::Update(upd) => bind_update(upd, &self.conn, self)?,
                        Stmt::Delete(del) => bind_delete(del, &self.conn, self)?,
                        _ => return Ok(None),
                    };
                    if bound.has_volatile_sysvar
                        || bound.params.len() > 64
                        || !bound.output_columns.is_empty()
                        || bound.sql.contains(" RETURNING ")
                        || bound.sql.contains("\"__temp_")
                        || bound.sql.contains("\"__tmp_")
                        || bound.sql.contains("\"#")
                        || bound.sql.contains("\"__db_")
                        || bound.sql.contains("tsql_next_seq")
                        || bound.sql.contains("tsql_get_var")
                    {
                        return Ok(None);
                    }
                    let mut slots = Vec::with_capacity(bound.params.len());
                    for (val, origin) in bound.params.iter().zip(bound.param_origins.iter()) {
                        match origin {
                            BoundParamOrigin::Literal => {
                                slots.push(CompiledParamSlot::Literal(sql_value_to_sqlite_param(val)));
                            }
                            BoundParamOrigin::Var(var_lower) => {
                                let Some((param_pos, sql_type)) =
                                    pdef_decls.as_ref().and_then(|decls| {
                                        decls.iter().enumerate().find_map(|(idx, d)| {
                                            (&*d.name_lower == var_lower.as_str())
                                                .then(|| (idx, d.sql_type.clone()))
                                        })
                                    })
                                else {
                                    return Ok(None);
                                };
                                let mut with_at = String::with_capacity(var_lower.len() + 1);
                                with_at.push('@');
                                with_at.push_str(var_lower);
                                slots.push(CompiledParamSlot::RpcVar {
                                    var_lower: Box::from(var_lower.as_str()),
                                    var_with_at: Box::from(with_at.as_str()),
                                    param_pos,
                                    sql_type,
                                });
                            }
                        }
                    }

                    let (allow_snap, _) = self.instance.snapshot_manager.db_flags(&cur_db);
                    let shard_spec = self.instance.shard_db_spec(&cur_db, &filegroup);
                    let (shard_sql, shard_path, allow_write_coordinator) =
                        if let Some((alias, path)) = shard_spec {
                            let exec_sql = if alias != "main" {
                                let prefix = format!("{}.", sqlite_ident(&alias));
                                bound.sql.replace(&prefix, "")
                            } else {
                                bound.sql.clone()
                            };
                            let allow_wc = has_fks == 0 && !(allow_snap && tds_cur_cmd != 0x00C3);
                            (Arc::from(exec_sql), Some(path), allow_wc)
                        } else {
                            (Arc::from(bound.sql.as_str()), None, false)
                        };

                    let qs_entry = self.query_store.get_or_create_entry(sql);
                    Ok(Some(Arc::new(CompiledWritePlan {
                        sqlite_sql: Box::from(bound.sql.as_str()),
                        shard_sql,
                        slots: slots.into_boxed_slice(),
                        track_identity: bound.track_identity,
                        filegroup: Arc::from(filegroup.as_str()),
                        shard_path,
                        shard_handle: std::sync::OnceLock::new(),
                        allow_write_coordinator,
                        tds_cur_cmd,
                        qs_entry,
                    })))
                })();

                self.vars = saved_vars;
                let Some(compiled) = bind_attempt? else {
                    return Ok(None);
                };

                let (db_k, sql_k, pdef_k, cached) = self.write_plan_cache.insert(
                    key_hash,
                    &self.current_db_lower,
                    cur_ver,
                    sql,
                    pdef_trimmed,
                    compiled,
                );
                if self.local_write_l1.len() >= 16 {
                    self.local_write_l1.pop();
                }
                self.local_write_l1.push(LocalWriteL1Entry {
                    hash: key_hash,
                    schema_ver: cur_ver,
                    db_lower: db_k,
                    sql: sql_k,
                    pdef: pdef_k,
                    plan: cached,
                    stmt_gen: 0,
                    raw_stmt: std::ptr::null_mut(),
                });
                let last = self.local_write_l1.len() - 1;
                self.local_write_l1.swap(0, last);
                0
            }
        };

        // Release any active WAL read snapshot before writing.
        self.release_read_snapshot();

        let plan_ref = &self.local_write_l1[l1_idx].plan;
        let use_write_coordinator = plan_ref.allow_write_coordinator
            && plan_ref.shard_path.is_some()
            && self.instance.storage_config().group_commit_window_us > 0
            && (self.metrics.active_connections.load(Ordering::Relaxed) > 1
                || &*plan_ref.filegroup != "PRIMARY");

        if use_write_coordinator {
            let plan = Arc::clone(plan_ref);
            let write_params = if plan.slots.len() <= 8 {
                let mut arr: [rusqlite::types::Value; 8] =
                    std::array::from_fn(|_| rusqlite::types::Value::Null);
                for (dst, slot) in arr.iter_mut().zip(plan.slots.iter()) {
                    *dst = match slot {
                        CompiledParamSlot::Literal(v) => v.clone(),
                        CompiledParamSlot::RpcVar {
                            var_lower,
                            var_with_at,
                            param_pos,
                            sql_type,
                        } => {
                            let fv = find_fast_rpc_arg_exact(
                                rpc_args,
                                var_with_at,
                                var_lower,
                                *param_pos,
                            );
                            let sv = fast_rpc_val_to_sql_value(fv, sql_type)?;
                            sql_value_to_sqlite_param(&sv)
                        }
                    };
                }
                pockettsql_catalog::WriteParams::Inline {
                    len: plan.slots.len() as u8,
                    arr,
                }
            } else {
                let mut sqlite_params = Vec::with_capacity(plan.slots.len());
                for slot in plan.slots.iter() {
                    match slot {
                        CompiledParamSlot::Literal(v) => sqlite_params.push(v.clone()),
                        CompiledParamSlot::RpcVar {
                            var_lower,
                            var_with_at,
                            param_pos,
                            sql_type,
                        } => {
                            let fv = find_fast_rpc_arg_exact(
                                rpc_args,
                                var_with_at,
                                var_lower,
                                *param_pos,
                            );
                            let sv = fast_rpc_val_to_sql_value(fv, sql_type)?;
                            sqlite_params.push(sql_value_to_sqlite_param(&sv));
                        }
                    }
                }
                pockettsql_catalog::WriteParams::Heap(sqlite_params)
            };
            let op = if let Some(handle) = plan.shard_handle.get() {
                match handle.submit_async(Arc::clone(&plan.shard_sql), write_params) {
                    Ok(op) => op,
                    Err(_) => {
                        // Worker was shut down (e.g. DB checkpoint/close); re-acquire via coordinator.
                        let mut v = Vec::with_capacity(plan.slots.len());
                        for slot in plan.slots.iter() {
                            match slot {
                                CompiledParamSlot::Literal(val) => v.push(val.clone()),
                                CompiledParamSlot::RpcVar {
                                    var_lower,
                                    var_with_at,
                                    param_pos,
                                    sql_type,
                                } => {
                                    let fv = find_fast_rpc_arg_exact(
                                        rpc_args,
                                        var_with_at,
                                        var_lower,
                                        *param_pos,
                                    );
                                    let sv = fast_rpc_val_to_sql_value(fv, sql_type)?;
                                    v.push(sql_value_to_sqlite_param(&sv));
                                }
                            }
                        }
                        self.instance.write_coordinator.submit_on_shard_async(
                            &self.current_db_cached,
                            &plan.filegroup,
                            plan.shard_path.clone().unwrap(),
                            self.instance.storage_config(),
                            Arc::clone(&plan.shard_sql),
                            pockettsql_catalog::WriteParams::from_vec(v),
                        )?
                    }
                }
            } else {
                let handle = self.instance.write_coordinator.get_or_spawn_handle(
                    &self.current_db_cached,
                    &plan.filegroup,
                    plan.shard_path.clone().unwrap(),
                    self.instance.storage_config(),
                )?;
                let _ = plan.shard_handle.set(handle.clone());
                handle.submit_async(Arc::clone(&plan.shard_sql), write_params)?
            };
            return Ok(Some(CompiledDmlOutcome::Pending {
                op,
                cur_cmd: plan.tds_cur_cmd,
                track_identity: plan.track_identity,
                qs_entry: plan.qs_entry.clone(),
                started,
            }));
        }

        // Direct single-connection / in-memory compiled write path: zero-alloc cached sqlite3_stmt.
        let cur_stmt_gen = self.fast_stmts.generation;
        let raw_stmt = {
            let entry = &mut self.local_write_l1[l1_idx];
            if entry.stmt_gen == cur_stmt_gen && !entry.raw_stmt.is_null() {
                entry.raw_stmt
            } else {
                let s = match self
                    .fast_stmts
                    .get_or_prepare_write(&self.conn, &entry.plan, cur_ver)
                {
                    Ok(s) => s,
                    Err(e) => return Err(self.map_sqlite_err(e)),
                };
                entry.stmt_gen = self.fast_stmts.generation;
                entry.raw_stmt = s;
                s
            }
        };

        let plan = &self.local_write_l1[l1_idx].plan;
        let mut guard = FastStmtGuard(raw_stmt, false);
        for (slot_idx, slot) in plan.slots.iter().enumerate() {
            let bind_idx = (slot_idx + 1) as std::ffi::c_int;
            let rc = match slot {
                CompiledParamSlot::Literal(v) => {
                    if matches!(
                        v,
                        rusqlite::types::Value::Text(_) | rusqlite::types::Value::Blob(_)
                    ) {
                        guard.1 = true;
                    }
                    bind_raw_sqlite_value(raw_stmt, bind_idx, v)
                }
                CompiledParamSlot::RpcVar {
                    var_lower,
                    var_with_at,
                    param_pos,
                    sql_type,
                } => {
                    let fv = find_fast_rpc_arg_exact(rpc_args, var_with_at, var_lower, *param_pos);
                    if matches!(fv, FastRpcVal::Str(_) | FastRpcVal::Bin(_)) {
                        guard.1 = true;
                    }
                    bind_fast_rpc_param_raw(raw_stmt, bind_idx, fv, sql_type)
                }
            };
            if rc != rusqlite::ffi::SQLITE_OK {
                guard.1 = true;
                drop(guard);
                return Err(self.map_sqlite_err(raw_sqlite_error(&self.conn, rc)));
            }
        }

        let rc = unsafe { rusqlite::ffi::sqlite3_step(raw_stmt) };
        if rc != rusqlite::ffi::SQLITE_DONE && rc != rusqlite::ffi::SQLITE_ROW {
            drop(guard);
            return Err(self.map_sqlite_err(raw_sqlite_error(&self.conn, rc)));
        }
        let affected = unsafe { rusqlite::ffi::sqlite3_changes64(self.conn.handle()) }.max(0) as u64;
        let track_identity = plan.track_identity;
        let cur_cmd = plan.tds_cur_cmd;
        drop(guard);

        self.db_write_epoch.fetch_add(1, Ordering::Release);
        self.rowcount = affected as i32;
        if track_identity && affected > 0 {
            self.last_identity = Some(self.conn.last_insert_rowid());
        }
        if let Some(started_at) = started {
            let batch_count = self.pending_fast_queries + 1;
            self.pending_fast_queries = 0;
            let elapsed_us = started_at.elapsed().as_micros() as u64;
            self.metrics
                .inc_queries_by_for_session(self.session_id, batch_count);
            if let Some(ref qs) = self.local_write_l1[l1_idx].plan.qs_entry {
                let now_ms = self.query_store.epoch_ms_from(started_at);
                self.query_store.record_entry_batch_for_session(
                    qs,
                    self.session_id,
                    batch_count,
                    elapsed_us.saturating_mul(batch_count),
                    elapsed_us,
                    now_ms,
                );
            }
            self.metrics
                .record_query_duration_for_session(self.session_id, elapsed_us);
        } else {
            self.pending_fast_queries += 1;
        }
        Ok(Some(CompiledDmlOutcome::Done {
            row_count: affected,
            cur_cmd,
        }))
    }

    /// Completes an async group-commit `CompiledDmlOutcome::Pending` after the caller awaits `op`.
    pub fn finish_pending_compiled_dml(
        &mut self,
        res: Result<Result<(usize, i64), rusqlite::Error>, SqlError>,
        cur_cmd: u16,
        track_identity: bool,
        qs_entry: Option<Arc<pockettsql_catalog::QueryStoreEntry>>,
        started: Option<std::time::Instant>,
    ) -> Result<(u64, u16), SqlError> {
        self.metrics.group_commit_batches.fetch_max(
            self.instance
                .write_coordinator
                .batches_committed
                .load(Ordering::Acquire),
            Ordering::AcqRel,
        );
        self.metrics.group_commit_ops.fetch_max(
            self.instance
                .write_coordinator
                .ops_committed
                .load(Ordering::Acquire),
            Ordering::AcqRel,
        );
        match res {
            Ok(Ok((affected, lid))) => {
                self.db_write_epoch.fetch_add(1, Ordering::Release);
                self.rowcount = affected as i32;
                if track_identity && affected > 0 {
                    self.last_identity = Some(lid);
                }
                if let Some(started_at) = started {
                    let batch_count = self.pending_fast_queries + 1;
                    self.pending_fast_queries = 0;
                    let elapsed_us = started_at.elapsed().as_micros() as u64;
                    self.metrics
                        .inc_queries_by_for_session(self.session_id, batch_count);
                    if let Some(ref qs) = qs_entry {
                        let now_ms = self.query_store.epoch_ms_from(started_at);
                        self.query_store.record_entry_batch_for_session(
                            qs,
                            self.session_id,
                            batch_count,
                            elapsed_us.saturating_mul(batch_count),
                            elapsed_us,
                            now_ms,
                        );
                    }
                    self.metrics
                        .record_query_duration_for_session(self.session_id, elapsed_us);
                } else {
                    self.pending_fast_queries += 1;
                }
                Ok((affected as u64, cur_cmd))
            }
            Ok(Err(sqlite_err)) => Err(self.map_sqlite_err(sqlite_err)),
            Err(sql_err) => Err(sql_err),
        }
    }


}

pub(super) fn select_is_compiled_cacheable(sel: &SelectStmt) -> bool {
    if sel.for_json.is_some() || sel.for_xml.is_some() || !sel.xml_namespaces.is_empty() {
        return false;
    }
    set_expr_is_compiled_cacheable(&sel.body)
        && sel
            .ctes
            .iter()
            .all(|c| set_expr_is_compiled_cacheable(&c.query.body))
}

pub(super) fn set_expr_is_compiled_cacheable(se: &SetExpr) -> bool {
    match se {
        SetExpr::Query(q) => {
            if q.into.is_some() {
                return false;
            }
            q.from.iter().all(table_ref_is_compiled_cacheable)
        }
        SetExpr::SetOp { left, right, .. } => {
            set_expr_is_compiled_cacheable(left) && set_expr_is_compiled_cacheable(right)
        }
        SetExpr::Parenthesized(s) => select_is_compiled_cacheable(s),
    }
}

pub(super) fn table_ref_is_compiled_cacheable(tr: &pockettsql_parser::TableRef) -> bool {
    if !factor_is_compiled_cacheable(&tr.factor) {
        return false;
    }
    tr.joins
        .iter()
        .all(|j| factor_is_compiled_cacheable(&j.right))
}

pub(super) fn factor_is_compiled_cacheable(f: &TableFactor) -> bool {
    match f {
        TableFactor::Table {
            name,
            system_time,
            tablesample,
            ..
        } => {
            if system_time.is_some()
                || tablesample.is_some()
                || name.parts.len() > 2
                || name.db_name().is_some()
            {
                return false;
            }
            let tbl = name.table_name();
            if tbl.starts_with('#') || tbl.starts_with('@') {
                return false;
            }
            if let Some(s) = name.schema_name()
                && (s.eq_ignore_ascii_case("sys") || s.eq_ignore_ascii_case("INFORMATION_SCHEMA"))
            {
                return false;
            }
            true
        }
        TableFactor::Derived { query, .. } => select_is_compiled_cacheable(query),
        TableFactor::Values { .. } => true,
        TableFactor::TableFunction { name, .. } => {
            !name.table_name().eq_ignore_ascii_case("OPENQUERY")
                && !name.table_name().eq_ignore_ascii_case("OPENROWSET")
                && !name.table_name().eq_ignore_ascii_case("OPENXML")
        }
        TableFactor::XmlNodes { .. }
        | TableFactor::Pivot { .. }
        | TableFactor::Unpivot { .. } => false,
    }
}

pub(super) fn collect_table_names_from_set_expr<'a>(se: &'a SetExpr, out: &mut Vec<&'a ObjectName>) {
    match se {
        SetExpr::Query(q) => {
            for tr in &q.from {
                collect_table_names_from_factor(&tr.factor, out);
                for j in &tr.joins {
                    collect_table_names_from_factor(&j.right, out);
                }
            }
        }
        SetExpr::SetOp { left, right, .. } => {
            collect_table_names_from_set_expr(left, out);
            collect_table_names_from_set_expr(right, out);
        }
        SetExpr::Parenthesized(s) => collect_table_names_from_set_expr(&s.body, out),
    }
}

pub(super) fn collect_table_names_from_factor<'a>(f: &'a TableFactor, out: &mut Vec<&'a ObjectName>) {
    match f {
        TableFactor::Table { name, .. } => out.push(name),
        TableFactor::Derived { query, .. } => collect_table_names_from_set_expr(&query.body, out),
        _ => {}
    }
}

#[inline(always)]
fn find_fast_rpc_arg_exact<'a>(
    args: &[(&str, FastRpcVal<'a>)],
    var_with_at: &str,
    var_lower: &str,
    pos: usize,
) -> FastRpcVal<'a> {
    if let Some((n, v)) = args.get(pos)
        && (*n == var_with_at || n.is_empty() || *n == var_lower)
    {
        return *v;
    }
    find_fast_rpc_arg(args, var_lower, Some(pos))
}

#[inline]
pub(super) fn find_fast_rpc_arg<'a>(
    args: &[(&str, FastRpcVal<'a>)],
    var_lower: &str,
    pos_opt: Option<usize>,
) -> FastRpcVal<'a> {
    if let Some(pos) = pos_opt
        && let Some((n, v)) = args.get(pos)
        && (n.is_empty()
            || *n == var_lower
            || n.trim_start_matches('@').eq_ignore_ascii_case(var_lower))
    {
        return *v;
    }
    if let Some((_, v)) = args.iter().find(|(n, _)| {
        !n.is_empty() && n.trim_start_matches('@').eq_ignore_ascii_case(var_lower)
    }) {
        return *v;
    }
    FastRpcVal::Null
}

pub(super) fn fast_rpc_val_to_sql_value(fv: FastRpcVal<'_>, target: &SqlType) -> Result<SqlValue, SqlError> {
    let raw = match fv {
        FastRpcVal::Null => return Ok(SqlValue::Null),
        FastRpcVal::Bit(b) => SqlValue::Bit(b),
        FastRpcVal::Int(i) => {
            if let Ok(v) = i32::try_from(i) {
                SqlValue::Int(v)
            } else {
                SqlValue::BigInt(i)
            }
        }
        FastRpcVal::Float(f) => SqlValue::Float(f),
        FastRpcVal::Decimal(d) => SqlValue::Decimal(d),
        FastRpcVal::Guid(g) => SqlValue::Guid(g),
        FastRpcVal::Date(d) => SqlValue::Date(d),
        FastRpcVal::DateTime2(dt) => SqlValue::DateTime2(dt),
        FastRpcVal::Str(s) => SqlValue::String(s.to_string()),
        FastRpcVal::Bin(b) => SqlValue::Binary(b.to_vec()),
    };
    coerce_value(raw, target)
}

#[inline]
pub(super) fn bind_raw_text(
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
    bind_idx: std::ffi::c_int,
    s: &str,
    transient: bool,
) -> std::ffi::c_int {
    let bytes = s.as_bytes();
    let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
    unsafe {
        if len == 0 {
            rusqlite::ffi::sqlite3_bind_text(
                stmt,
                bind_idx,
                "".as_ptr().cast::<std::ffi::c_char>(),
                0,
                rusqlite::ffi::SQLITE_STATIC(),
            )
        } else {
            rusqlite::ffi::sqlite3_bind_text(
                stmt,
                bind_idx,
                bytes.as_ptr().cast::<std::ffi::c_char>(),
                len,
                if transient {
                    rusqlite::ffi::SQLITE_TRANSIENT()
                } else {
                    rusqlite::ffi::SQLITE_STATIC()
                },
            )
        }
    }
}

#[inline]
pub(super) fn bind_raw_blob(
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
    bind_idx: std::ffi::c_int,
    b: &[u8],
    transient: bool,
) -> std::ffi::c_int {
    let len = i32::try_from(b.len()).unwrap_or(i32::MAX);
    unsafe {
        if len == 0 {
            rusqlite::ffi::sqlite3_bind_zeroblob(stmt, bind_idx, 0)
        } else {
            rusqlite::ffi::sqlite3_bind_blob(
                stmt,
                bind_idx,
                b.as_ptr().cast::<std::ffi::c_void>(),
                len,
                if transient {
                    rusqlite::ffi::SQLITE_TRANSIENT()
                } else {
                    rusqlite::ffi::SQLITE_STATIC()
                },
            )
        }
    }
}

#[inline]
pub(super) fn bind_raw_sqlite_value(
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
    bind_idx: std::ffi::c_int,
    val: &rusqlite::types::Value,
) -> std::ffi::c_int {
    match val {
        rusqlite::types::Value::Null => unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) },
        rusqlite::types::Value::Integer(i) => unsafe {
            rusqlite::ffi::sqlite3_bind_int64(stmt, bind_idx, *i)
        },
        rusqlite::types::Value::Real(f) => unsafe {
            rusqlite::ffi::sqlite3_bind_double(stmt, bind_idx, *f)
        },
        // SAFETY: `val` belongs to `Arc<CompiledSelectPlan>`, which outlives `FastStmtGuard`.
        rusqlite::types::Value::Text(s) => bind_raw_text(stmt, bind_idx, s, false),
        rusqlite::types::Value::Blob(b) => bind_raw_blob(stmt, bind_idx, b, false),
    }
}

#[inline]
pub(super) fn bind_fast_rpc_param_raw(
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
    bind_idx: std::ffi::c_int,
    fv: FastRpcVal<'_>,
    sql_type: &SqlType,
) -> std::ffi::c_int {
    use std::io::Write;

    if matches!(fv, FastRpcVal::Null) {
        return unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) };
    }

    let mut stack_buf = [0u8; 64];
    match sql_type {
        SqlType::Bit => {
            let b = match fv {
                FastRpcVal::Bit(b) => b,
                FastRpcVal::Int(i) => i != 0,
                FastRpcVal::Float(f) => f != 0.0,
                FastRpcVal::Str(s) => {
                    let t = s.trim();
                    t == "1" || t.eq_ignore_ascii_case("true")
                }
                _ => false,
            };
            unsafe { rusqlite::ffi::sqlite3_bind_int64(stmt, bind_idx, i64::from(b)) }
        }
        SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::Null => {
            let n = match fv {
                FastRpcVal::Int(i) => i,
                FastRpcVal::Bit(b) => i64::from(b),
                FastRpcVal::Float(f) => f as i64,
                FastRpcVal::Decimal(d) => (d.unscaled / 10i128.pow(d.scale as u32)) as i64,
                FastRpcVal::Str(s) => s.trim().parse::<i64>().unwrap_or(0),
                _ => 0,
            };
            unsafe { rusqlite::ffi::sqlite3_bind_int64(stmt, bind_idx, n) }
        }
        SqlType::Real | SqlType::Float => {
            let f = match fv {
                FastRpcVal::Float(f) => f,
                FastRpcVal::Int(i) => i as f64,
                FastRpcVal::Bit(b) => {
                    if b {
                        1.0
                    } else {
                        0.0
                    }
                }
                FastRpcVal::Decimal(d) => d.to_f64(),
                FastRpcVal::Str(s) => s.trim().parse::<f64>().unwrap_or(0.0),
                _ => 0.0,
            };
            unsafe { rusqlite::ffi::sqlite3_bind_double(stmt, bind_idx, f) }
        }
        SqlType::Decimal { scale, .. } => {
            let sc = *scale;
            let d = match fv {
                FastRpcVal::Decimal(d) => d.rescale(sc).unwrap_or(d),
                FastRpcVal::Int(i) => SqlDecimal::from_i64(i)
                    .rescale(sc)
                    .unwrap_or(SqlDecimal::zero(sc)),
                FastRpcVal::Str(s) => SqlDecimal::parse(s)
                    .and_then(|x| x.rescale(sc))
                    .unwrap_or(SqlDecimal::zero(sc)),
                _ => SqlDecimal::zero(sc),
            };
            let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
            let _ = write!(cur, "{d}");
            let len = cur.position() as usize;
            let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("0");
            bind_raw_text(stmt, bind_idx, s, true)
        }
        SqlType::Money | SqlType::SmallMoney => {
            let d = match fv {
                FastRpcVal::Decimal(d) => d.rescale(4).unwrap_or(d),
                FastRpcVal::Int(i) => SqlDecimal::from_i64(i)
                    .rescale(4)
                    .unwrap_or(SqlDecimal::zero(4)),
                FastRpcVal::Str(s) => SqlDecimal::parse(s)
                    .and_then(|x| x.rescale(4))
                    .unwrap_or(SqlDecimal::zero(4)),
                _ => SqlDecimal::zero(4),
            };
            let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
            let _ = write!(cur, "{d}");
            let len = cur.position() as usize;
            let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("0");
            bind_raw_text(stmt, bind_idx, s, true)
        }
        SqlType::UniqueIdentifier => match fv {
            FastRpcVal::Guid(g) => bind_raw_blob(stmt, bind_idx, g.as_slice(), true),
            FastRpcVal::Bin(b) => bind_raw_blob(stmt, bind_idx, b, false),
            FastRpcVal::Str(s) => {
                if let Ok(g) = pockettsql_types::parse_guid_str(s) {
                    bind_raw_blob(stmt, bind_idx, g.as_slice(), true)
                } else {
                    bind_raw_text(stmt, bind_idx, s, false)
                }
            }
            _ => unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) },
        },
        SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::RowVersion => match fv {
            FastRpcVal::Bin(b) => bind_raw_blob(stmt, bind_idx, b, false),
            FastRpcVal::Str(s) => bind_raw_blob(stmt, bind_idx, s.as_bytes(), false),
            _ => unsafe { rusqlite::ffi::sqlite3_bind_zeroblob(stmt, bind_idx, 0) },
        },
        SqlType::Date => match fv {
            FastRpcVal::Date(d) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{}", d.format("%Y-%m-%d"));
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::DateTime2(dt) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{}", dt.date().format("%Y-%m-%d"));
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Str(s) => bind_raw_text(stmt, bind_idx, s, false),
            _ => unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) },
        },
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => match fv {
            FastRpcVal::DateTime2(dt) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{}", dt.format("%Y-%m-%d %H:%M:%S%.3f"));
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Date(d) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{} 00:00:00.000", d.format("%Y-%m-%d"));
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Str(s) => bind_raw_text(stmt, bind_idx, s, false),
            _ => unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) },
        },
        _ => match fv {
            FastRpcVal::Str(s) => bind_raw_text(stmt, bind_idx, s, false),
            FastRpcVal::Int(i) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{i}");
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Float(f) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{f}");
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Bit(b) => bind_raw_text(stmt, bind_idx, if b { "1" } else { "0" }, false),
            FastRpcVal::Decimal(d) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{d}");
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Guid(g) => {
                let mut cur = std::io::Cursor::new(&mut stack_buf[..]);
                let _ = write!(cur, "{}", pockettsql_types::format_guid_upper(&g));
                let len = cur.position() as usize;
                let s = std::str::from_utf8(&stack_buf[..len]).unwrap_or("");
                bind_raw_text(stmt, bind_idx, s, true)
            }
            FastRpcVal::Bin(b) => bind_raw_blob(stmt, bind_idx, b, false),
            _ => unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) },
        },
    }
}

#[inline(always)]
unsafe fn read_fast_cell_direct<'a>(
    raw_stmt: *mut rusqlite::ffi::sqlite3_stmt,
    col_idx: std::ffi::c_int,
    kind: FastColKind,
    expected: &SqlType,
) -> Result<FastCellRef<'a>, SqlError> {
    use rusqlite::ffi;
    let col_ty = unsafe { ffi::sqlite3_column_type(raw_stmt, col_idx) };
    if col_ty == ffi::SQLITE_NULL {
        return Ok(FastCellRef::Null);
    }
    match kind {
        FastColKind::Int if col_ty == ffi::SQLITE_INTEGER => {
            Ok(FastCellRef::Int(unsafe { ffi::sqlite3_column_int64(raw_stmt, col_idx) }))
        }
        FastColKind::Text if col_ty == ffi::SQLITE_TEXT => {
            let ptr = unsafe { ffi::sqlite3_column_text(raw_stmt, col_idx) };
            let len = unsafe { ffi::sqlite3_column_bytes(raw_stmt, col_idx) }.max(0) as usize;
            if ptr.is_null() || len == 0 {
                Ok(FastCellRef::Str(""))
            } else {
                let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
                Ok(FastCellRef::Str(std::str::from_utf8(slice).unwrap_or("")))
            }
        }
        FastColKind::Bit if col_ty == ffi::SQLITE_INTEGER => {
            Ok(FastCellRef::Bit(unsafe { ffi::sqlite3_column_int64(raw_stmt, col_idx) } != 0))
        }
        FastColKind::Float if col_ty == ffi::SQLITE_FLOAT => {
            Ok(FastCellRef::Float(unsafe { ffi::sqlite3_column_double(raw_stmt, col_idx) }))
        }
        FastColKind::Blob if col_ty == ffi::SQLITE_BLOB => {
            let ptr = unsafe { ffi::sqlite3_column_blob(raw_stmt, col_idx) } as *const u8;
            let len = unsafe { ffi::sqlite3_column_bytes(raw_stmt, col_idx) }.max(0) as usize;
            if ptr.is_null() || len == 0 {
                Ok(FastCellRef::Bin(&[]))
            } else {
                Ok(FastCellRef::Bin(unsafe { std::slice::from_raw_parts(ptr, len) }))
            }
        }
        _ => {
            let raw = unsafe { raw_col_value_ref(raw_stmt, col_idx) };
            sqlite_value_ref_to_fast_cell(raw, expected)
        }
    }
}

#[inline]
pub(super) fn sqlite_value_ref_to_fast_cell<'a>(
    val: rusqlite::types::ValueRef<'a>,
    expected: &SqlType,
) -> Result<FastCellRef<'a>, SqlError> {
    use rusqlite::types::ValueRef;

    if matches!(val, ValueRef::Null) {
        return Ok(FastCellRef::Null);
    }
    match expected {
        SqlType::Bit => match val {
            ValueRef::Integer(i) => Ok(FastCellRef::Bit(i != 0)),
            ValueRef::Real(f) => Ok(FastCellRef::Bit(f != 0.0)),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("");
                Ok(FastCellRef::Bit(s == "1" || s.eq_ignore_ascii_case("true")))
            }
            _ => Ok(FastCellRef::Bit(false)),
        },
        SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::Null => {
            match val {
                ValueRef::Integer(i) => Ok(FastCellRef::Int(i)),
                ValueRef::Real(f) => Ok(FastCellRef::Int(f as i64)),
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("0").trim();
                    Ok(FastCellRef::Int(s.parse().unwrap_or(0)))
                }
                _ => Ok(FastCellRef::Int(0)),
            }
        }
        SqlType::Real | SqlType::Float => match val {
            ValueRef::Real(f) => Ok(FastCellRef::Float(f)),
            ValueRef::Integer(i) => Ok(FastCellRef::Float(i as f64)),
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("0").trim();
                Ok(FastCellRef::Float(s.parse().unwrap_or(0.0)))
            }
            _ => Ok(FastCellRef::Float(0.0)),
        },
        SqlType::Decimal { scale, .. } => {
            let dec = match val {
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("0");
                    SqlDecimal::parse(s)?
                }
                ValueRef::Integer(i) => SqlDecimal::from_i64(i),
                _ => return Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?)),
            };
            Ok(FastCellRef::Decimal(dec.rescale(*scale)?))
        }
        SqlType::Money | SqlType::SmallMoney => {
            let dec = match val {
                ValueRef::Text(t) => {
                    let s = std::str::from_utf8(t).unwrap_or("0");
                    SqlDecimal::parse_money(s, false)?
                }
                ValueRef::Integer(i) => SqlDecimal::from_i64(i),
                _ => return Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?)),
            };
            Ok(FastCellRef::Decimal(dec.rescale(4)?))
        }
        SqlType::UniqueIdentifier => match val {
            ValueRef::Blob(b) if b.len() == 16 => {
                let arr: [u8; 16] = b.try_into().unwrap();
                Ok(FastCellRef::Guid(arr))
            }
            ValueRef::Text(t) => {
                let s = std::str::from_utf8(t).unwrap_or("");
                Ok(FastCellRef::Guid(pockettsql_types::parse_guid_str(s)?))
            }
            _ => Err(SqlError::conversion_failed("value", "uniqueidentifier")),
        },
        SqlType::Char(_)
        | SqlType::VarChar(_)
        | SqlType::NChar(_)
        | SqlType::NVarChar(_) => match val {
            ValueRef::Text(t) => Ok(FastCellRef::Str(std::str::from_utf8(t).unwrap_or(""))),
            ValueRef::Integer(i) => Ok(FastCellRef::Int(i)),
            ValueRef::Real(f) => Ok(FastCellRef::Float(f)),
            other => Ok(FastCellRef::Owned(sqlite_value_to_sql_value(other, expected)?)),
        },
        SqlType::Binary(_) | SqlType::VarBinary(_) | SqlType::RowVersion => match val {
            ValueRef::Blob(b) => Ok(FastCellRef::Bin(b)),
            ValueRef::Text(t) => Ok(FastCellRef::Bin(t)),
            other => Ok(FastCellRef::Owned(sqlite_value_to_sql_value(other, expected)?)),
        },
        SqlType::Date => {
            if let ValueRef::Text(t) = val
                && let Ok(s) = std::str::from_utf8(t)
                && let Some(dt) = pockettsql_catalog::parse_datetime_any(s)
            {
                return Ok(FastCellRef::Date(dt.date()));
            }
            Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?))
        }
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => {
            if let ValueRef::Text(t) = val
                && let Ok(s) = std::str::from_utf8(t)
                && let Some(dt) = pockettsql_catalog::parse_datetime_any(s)
            {
                return Ok(FastCellRef::DateTime2(dt));
            }
            Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?))
        }
        SqlType::DateTimeOffset(_) => {
            if let ValueRef::Text(t) = val
                && let Ok(s) = std::str::from_utf8(t)
                && let Some((dt, offset_minutes)) = pockettsql_catalog::tz::parse_datetimeoffset_any(s)
            {
                return Ok(FastCellRef::DateTimeOffset { dt, offset_minutes });
            }
            Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?))
        }
        _ => Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?)),
    }
}

pub(super) fn builtin_static_sys_var(upper: &str) -> Option<(SqlType, SqlValue)> {
    match upper {
        "CONNECTIONS" => Some((SqlType::Int, SqlValue::Int(1))),
        "MAX_CONNECTIONS" => Some((SqlType::Int, SqlValue::Int(32767))),
        "LANGID" => Some((SqlType::SmallInt, SqlValue::SmallInt(0))),
        "CPU_BUSY" => Some((SqlType::Int, SqlValue::Int(0))),
        "IO_BUSY" => Some((SqlType::Int, SqlValue::Int(0))),
        "IDLE" => Some((SqlType::Int, SqlValue::Int(0))),
        "PACK_RECEIVED" => Some((SqlType::Int, SqlValue::Int(1))),
        "PACK_SENT" => Some((SqlType::Int, SqlValue::Int(1))),
        "PACKET_ERRORS" => Some((SqlType::Int, SqlValue::Int(0))),
        "REMSERVER" => Some((SqlType::NVarChar(Some(128)), SqlValue::Null)),
        "TIMETICKS" => Some((SqlType::Int, SqlValue::Int(31250))),
        "TOTAL_ERRORS" => Some((SqlType::Int, SqlValue::Int(0))),
        "TOTAL_READ" => Some((SqlType::Int, SqlValue::Int(0))),
        "TOTAL_WRITE" => Some((SqlType::Int, SqlValue::Int(0))),
        _ => None,
    }
}

#[inline]
fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

#[inline]
fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c == b'#'
}

#[inline]
fn match_kw_ci(b: &[u8], i: usize, kw: &[u8]) -> Option<usize> {
    let end = i + kw.len();
    if end > b.len() {
        return None;
    }
    if !b[i..end].eq_ignore_ascii_case(kw) {
        return None;
    }
    if end < b.len() && is_ident_byte(b[end]) {
        return None;
    }
    Some(end)
}

/// Parses a single-quoted SQL string (`N'...'` or `'...'`) with NO escaped `''` inside.
/// Returns `(inner_str, next_pos)` with zero allocations.
#[inline]
fn parse_simple_quoted(sql: &str, mut i: usize) -> Option<(&str, usize)> {
    let b = sql.as_bytes();
    if i < b.len() && (b[i] == b'N' || b[i] == b'n') && i + 1 < b.len() && b[i + 1] == b'\'' {
        i += 1;
    }
    if i >= b.len() || b[i] != b'\'' {
        return None;
    }
    let start = i + 1;
    i = start;
    while i < b.len() {
        if b[i] == b'\'' {
            if i + 1 < b.len() && b[i + 1] == b'\'' {
                // Escaped quote — bail to full parser.
                return None;
            }
            return Some((&sql[start..i], i + 1));
        }
        i += 1;
    }
    None
}

/// Zero-copy scanner for single-statement `SqlBatch` calls of the form:
/// `EXEC[UTE] [sys.|dbo.]sp_executesql N'<stmt>', N'<pdef>', [@name =] <literal> [, ...][;]`
fn try_scan_sql_batch_sp_executesql<'a>(
    sql: &'a str,
    out_args: &mut [(&'a str, FastRpcVal<'a>); 16],
) -> Option<(&'a str, &'a str, usize)> {
    let b = sql.as_bytes();
    let mut i = skip_ws(b, 0);
    if i >= b.len() {
        return None;
    }
    // Quick first-byte reject ('E' / 'e')
    if b[i] != b'E' && b[i] != b'e' {
        return None;
    }
    i = match_kw_ci(b, i, b"EXECUTE").or_else(|| match_kw_ci(b, i, b"EXEC"))?;
    i = skip_ws(b, i);

    // Optional schema prefix `sys.` or `dbo.`
    if let Some(after_schema) = match_kw_ci(b, i, b"sys").or_else(|| match_kw_ci(b, i, b"dbo")) {
        let j = skip_ws(b, after_schema);
        if j < b.len() && b[j] == b'.' {
            i = skip_ws(b, j + 1);
        }
    }
    i = match_kw_ci(b, i, b"sp_executesql")?;
    i = skip_ws(b, i);

    // Optional `@stmt =`
    if i < b.len() && b[i] == b'@' {
        let mut k = i + 1;
        while k < b.len() && is_ident_byte(b[k]) {
            k += 1;
        }
        if !sql[i..k].eq_ignore_ascii_case("@stmt")
            && !sql[i..k].eq_ignore_ascii_case("@statement")
        {
            return None;
        }
        let eq = skip_ws(b, k);
        if eq >= b.len() || b[eq] != b'=' {
            return None;
        }
        i = skip_ws(b, eq + 1);
    }

    let (stmt_sql, next) = parse_simple_quoted(sql, i)?;
    i = skip_ws(b, next);

    // No params case: `EXEC sp_executesql N'SELECT ...'[;]`
    if i >= b.len() {
        return Some((stmt_sql, "", 0));
    }
    if b[i] == b';' {
        i = skip_ws(b, i + 1);
        return (i >= b.len()).then_some((stmt_sql, "", 0));
    }
    if b[i] != b',' {
        return None;
    }
    i = skip_ws(b, i + 1);

    // Optional `@params =`
    if i < b.len() && b[i] == b'@' {
        let mut k = i + 1;
        while k < b.len() && is_ident_byte(b[k]) {
            k += 1;
        }
        if !sql[i..k].eq_ignore_ascii_case("@params") {
            return None;
        }
        let eq = skip_ws(b, k);
        if eq >= b.len() || b[eq] != b'=' {
            return None;
        }
        i = skip_ws(b, eq + 1);
    }

    let (pdef_sql, next) = parse_simple_quoted(sql, i)?;
    i = skip_ws(b, next);

    let mut n_args = 0usize;
    while i < b.len() {
        if b[i] == b';' {
            i = skip_ws(b, i + 1);
            return (i >= b.len()).then_some((stmt_sql, pdef_sql, n_args));
        }
        if b[i] != b',' || n_args >= out_args.len() {
            return None;
        }
        i = skip_ws(b, i + 1);

        // Optional `@name =`
        let mut name = "";
        if i < b.len() && b[i] == b'@' {
            let start_name = i;
            let mut k = i + 1;
            while k < b.len() && is_ident_byte(b[k]) {
                k += 1;
            }
            let eq = skip_ws(b, k);
            if eq < b.len() && b[eq] == b'=' {
                name = &sql[start_name..k];
                i = skip_ws(b, eq + 1);
            } else {
                // Variable value — bail to full parser.
                return None;
            }
        }

        // Parse literal value: NULL | integer | N'...' | '...'
        let val = if let Some(after_null) = match_kw_ci(b, i, b"NULL") {
            i = after_null;
            FastRpcVal::Null
        } else if let Some((s, next_i)) = parse_simple_quoted(sql, i) {
            i = next_i;
            FastRpcVal::Str(s)
        } else {
            let num_start = i;
            if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
                i += 1;
            }
            let dig_start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            if i == dig_start {
                return None;
            }
            // Reject floats / expressions like `1.5` or `1 + 2`
            if i < b.len() && (b[i] == b'.' || b[i] == b'e' || b[i] == b'E' || is_ident_byte(b[i])) {
                return None;
            }
            let v: i64 = sql[num_start..i].parse().ok()?;
            FastRpcVal::Int(v)
        };

        out_args[n_args] = (name, val);
        n_args += 1;
        i = skip_ws(b, i);
        // Reject trailing OUT/OUTPUT or arithmetic operators
        if i < b.len() && b[i] != b',' && b[i] != b';' {
            return None;
        }
    }

    Some((stmt_sql, pdef_sql, n_args))
}

const SP_PARAM_NAMES: [&str; 8] = [
    "@__sp0", "@__sp1", "@__sp2", "@__sp3", "@__sp4", "@__sp5", "@__sp6", "@__sp7",
];

#[inline]
fn is_safe_literal_terminator(b: &[u8], i: usize) -> bool {
    let j = skip_ws(b, i);
    if j >= b.len() {
        return true;
    }
    match b[j] {
        b';' | b')' => true,
        _ => {
            match_kw_ci(b, j, b"AND").is_some()
                || match_kw_ci(b, j, b"OR").is_some()
                || match_kw_ci(b, j, b"ORDER").is_some()
                || match_kw_ci(b, j, b"GROUP").is_some()
                || match_kw_ci(b, j, b"HAVING").is_some()
                || match_kw_ci(b, j, b"OPTION").is_some()
                || match_kw_ci(b, j, b"FOR").is_some()
        }
    }
}

/// Zero-allocation SQL Server Simple Parameterization for ad-hoc single-statement `SELECT`s.
/// Normalizes safe integer and `N'...'` comparison literals inside top-level `WHERE` clauses
/// into `@__sp0..@__sp7` so all distinct literal values share one compiled plan & prepared stmt.
fn try_simple_parameterize<'a>(
    sql: &'a str,
    norm_sql: &mut String,
    norm_pdef: &mut String,
    out_args: &mut [(&'static str, FastRpcVal<'a>); 8],
) -> usize {
    let b = sql.as_bytes();
    if b.len() > 4096 {
        return 0;
    }
    let mut i = skip_ws(b, 0);
    if i >= b.len() || (b[i] != b'S' && b[i] != b's') {
        return 0;
    }
    let Some(after_sel) = match_kw_ci(b, i, b"SELECT") else {
        return 0;
    };
    i = after_sel;

    let mut paren_depth = 0u32;
    let mut in_where = false;
    let mut after_cmp = false;
    let mut count = 0usize;
    let mut last_copied = 0usize;

    while i < b.len() {
        let c = b[i];
        // Bail on SQL comments (`--` or `/*`)
        if (c == b'-' && i + 1 < b.len() && b[i + 1] == b'-')
            || (c == b'/' && i + 1 < b.len() && b[i + 1] == b'*')
        {
            return 0;
        }

        // Skip bracketed identifiers `[...]`
        if c == b'[' {
            i += 1;
            while i < b.len() && b[i] != b']' {
                i += 1;
            }
            if i < b.len() {
                i += 1;
            }
            after_cmp = false;
            continue;
        }

        // Skip quoted strings `'...'` (outside parameterizable `N'...'`)
        if c == b'\'' {
            i += 1;
            while i < b.len() {
                if b[i] == b'\'' {
                    if i + 1 < b.len() && b[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            after_cmp = false;
            continue;
        }

        // Skip double-quoted identifiers `"..."`
        if c == b'"' {
            i += 1;
            while i < b.len() && b[i] != b'"' {
                i += 1;
            }
            if i < b.len() {
                i += 1;
            }
            after_cmp = false;
            continue;
        }

        if c == b';' {
            let tail = skip_ws(b, i + 1);
            if tail < b.len() {
                // Multi-statement batch — bail.
                return 0;
            }
            break;
        }

        if c == b'(' {
            paren_depth += 1;
            after_cmp = false;
            i += 1;
            continue;
        }
        if c == b')' {
            paren_depth = paren_depth.saturating_sub(1);
            after_cmp = false;
            i += 1;
            continue;
        }

        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        if in_where && paren_depth == 0 {
            if after_cmp && count < out_args.len() {
                // 1) Integer literal: `-?\d+`
                if c.is_ascii_digit()
                    || (c == b'-' && i + 1 < b.len() && b[i + 1].is_ascii_digit())
                {
                    let lit_start = i;
                    let mut j = if c == b'-' { i + 1 } else { i };
                    while j < b.len() && b[j].is_ascii_digit() {
                        j += 1;
                    }
                    let bad_suffix = j < b.len()
                        && (b[j] == b'.'
                            || b[j] == b'e'
                            || b[j] == b'E'
                            || is_ident_byte(b[j]));
                    if !bad_suffix
                        && is_safe_literal_terminator(b, j)
                        && let Ok(v) = sql[lit_start..j].parse::<i64>()
                    {
                        if count == 0 {
                            norm_sql.clear();
                            norm_pdef.clear();
                        } else {
                            norm_pdef.push_str(", ");
                        }
                        norm_sql.push_str(&sql[last_copied..lit_start]);
                        let pname = SP_PARAM_NAMES[count];
                        norm_sql.push_str(pname);
                        norm_pdef.push_str(pname);
                        if i32::try_from(v).is_ok() {
                            norm_pdef.push_str(" INT");
                        } else {
                            norm_pdef.push_str(" BIGINT");
                        }
                        out_args[count] = (pname, FastRpcVal::Int(v));
                        count += 1;
                        last_copied = j;
                        i = j;
                        after_cmp = false;
                        continue;
                    }
                    i = j;
                    after_cmp = false;
                    continue;
                }

                // 2) Unicode string literal: `N'...'` (no escaped `''`)
                if (c == b'N' || c == b'n')
                    && i + 1 < b.len()
                    && b[i + 1] == b'\''
                    && let Some((inner, j)) = parse_simple_quoted(sql, i)
                    && is_safe_literal_terminator(b, j)
                {
                    if count == 0 {
                        norm_sql.clear();
                        norm_pdef.clear();
                    } else {
                        norm_pdef.push_str(", ");
                    }
                    norm_sql.push_str(&sql[last_copied..i]);
                    let pname = SP_PARAM_NAMES[count];
                    norm_sql.push_str(pname);
                    norm_pdef.push_str(pname);
                    norm_pdef.push_str(" NVARCHAR(4000)");
                    out_args[count] = (pname, FastRpcVal::Str(inner));
                    count += 1;
                    last_copied = j;
                    i = j;
                    after_cmp = false;
                    continue;
                }
            }

            // Comparison operators: `=`, `<>`, `!=`, `<`, `<=`, `>`, `>=`
            if c == b'=' {
                after_cmp = true;
                i += 1;
                continue;
            }
            if c == b'!' && i + 1 < b.len() && b[i + 1] == b'=' {
                after_cmp = true;
                i += 2;
                continue;
            }
            if c == b'<' || c == b'>' {
                after_cmp = true;
                if i + 1 < b.len() && (b[i + 1] == b'=' || (c == b'<' && b[i + 1] == b'>')) {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
        }

        // Identifiers / keywords
        if c.is_ascii_alphabetic() || c == b'_' || c == b'@' {
            let start = i;
            i += 1;
            while i < b.len() && is_ident_byte(b[i]) {
                i += 1;
            }
            after_cmp = false;
            if paren_depth == 0 {
                let word = &b[start..i];
                if !in_where {
                    if word.eq_ignore_ascii_case(b"WHERE") {
                        in_where = true;
                    }
                } else if word.eq_ignore_ascii_case(b"GROUP")
                    || word.eq_ignore_ascii_case(b"ORDER")
                    || word.eq_ignore_ascii_case(b"HAVING")
                    || word.eq_ignore_ascii_case(b"UNION")
                    || word.eq_ignore_ascii_case(b"EXCEPT")
                    || word.eq_ignore_ascii_case(b"INTERSECT")
                    || word.eq_ignore_ascii_case(b"OPTION")
                    || word.eq_ignore_ascii_case(b"FOR")
                {
                    in_where = false;
                }
            }
            continue;
        }

        after_cmp = false;
        i += 1;
    }

    if count > 0 {
        norm_sql.push_str(&sql[last_copied..]);
    }
    count
}

#[inline]
fn is_safe_dml_value_terminator(b: &[u8], i: usize) -> bool {
    let j = skip_ws(b, i);
    if j >= b.len() {
        return true;
    }
    match b[j] {
        b',' | b')' | b';' => true,
        _ => {
            match_kw_ci(b, j, b"WHERE").is_some()
                || match_kw_ci(b, j, b"AND").is_some()
                || match_kw_ci(b, j, b"OR").is_some()
                || match_kw_ci(b, j, b"OPTION").is_some()
        }
    }
}

/// Zero-allocation Simple Parameterization for ad-hoc single-statement DML:
/// - `INSERT [INTO] ... VALUES (<lit>, ...)`
/// - `UPDATE ... SET col = <lit>, ... [WHERE col <op> <lit> ...]`
/// - `DELETE [FROM] ... WHERE col <op> <lit> ...`
///
/// Normalizes safe integer and single-quoted (`N'...'` / `'...'`) literals into `@__sp0..@__sp7`
/// so distinct literal values reuse one compiled write plan & prepared SQLite statement.
fn try_simple_parameterize_dml<'a>(
    sql: &'a str,
    norm_sql: &mut String,
    norm_pdef: &mut String,
    out_args: &mut [(&'static str, FastRpcVal<'a>); 8],
) -> usize {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum DmlKind {
        Insert,
        Update,
        Delete,
    }

    let b = sql.as_bytes();
    if b.len() > 4096 {
        return 0;
    }
    let mut i = skip_ws(b, 0);
    if i >= b.len() {
        return 0;
    }
    let (kind, next_i) = if let Some(n) = match_kw_ci(b, i, b"INSERT") {
        (DmlKind::Insert, n)
    } else if let Some(n) = match_kw_ci(b, i, b"UPDATE") {
        (DmlKind::Update, n)
    } else if let Some(n) = match_kw_ci(b, i, b"DELETE") {
        (DmlKind::Delete, n)
    } else {
        return 0;
    };
    i = next_i;

    let mut paren_depth = 0u32;
    let mut in_values = false;
    let mut in_set = false;
    let mut in_where = false;
    let mut expect_lit = false;
    let mut count = 0usize;
    let mut last_copied = 0usize;

    while i < b.len() {
        let c = b[i];
        // Bail on SQL comments (`--` or `/*`)
        if (c == b'-' && i + 1 < b.len() && b[i + 1] == b'-')
            || (c == b'/' && i + 1 < b.len() && b[i + 1] == b'*')
        {
            return 0;
        }

        // Skip bracketed identifiers `[...]`
        if c == b'[' {
            i += 1;
            while i < b.len() && b[i] != b']' {
                i += 1;
            }
            if i < b.len() {
                i += 1;
            }
            expect_lit = false;
            continue;
        }

        // Skip double-quoted identifiers `"..."`
        if c == b'"' {
            i += 1;
            while i < b.len() && b[i] != b'"' {
                i += 1;
            }
            if i < b.len() {
                i += 1;
            }
            expect_lit = false;
            continue;
        }

        if c == b';' {
            let tail = skip_ws(b, i + 1);
            if tail < b.len() {
                return 0;
            }
            break;
        }

        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        let in_target_zone = match kind {
            DmlKind::Insert => in_values && paren_depth == 1,
            DmlKind::Update => (in_set || in_where) && paren_depth == 0,
            DmlKind::Delete => in_where && paren_depth == 0,
        };

        if in_target_zone && expect_lit && count < out_args.len() {
            // 1) Integer literal: `-?\d+`
            if c.is_ascii_digit()
                || (c == b'-' && i + 1 < b.len() && b[i + 1].is_ascii_digit())
            {
                let lit_start = i;
                let mut j = if c == b'-' { i + 1 } else { i };
                while j < b.len() && b[j].is_ascii_digit() {
                    j += 1;
                }
                let bad_suffix = j < b.len()
                    && (b[j] == b'.'
                        || b[j] == b'e'
                        || b[j] == b'E'
                        || is_ident_byte(b[j]));
                if !bad_suffix
                    && is_safe_dml_value_terminator(b, j)
                    && let Ok(v) = sql[lit_start..j].parse::<i64>()
                {
                    if count == 0 {
                        norm_sql.clear();
                        norm_pdef.clear();
                    } else {
                        norm_pdef.push_str(", ");
                    }
                    norm_sql.push_str(&sql[last_copied..lit_start]);
                    let pname = SP_PARAM_NAMES[count];
                    norm_sql.push_str(pname);
                    norm_pdef.push_str(pname);
                    if i32::try_from(v).is_ok() {
                        norm_pdef.push_str(" INT");
                    } else {
                        norm_pdef.push_str(" BIGINT");
                    }
                    out_args[count] = (pname, FastRpcVal::Int(v));
                    count += 1;
                    last_copied = j;
                    i = j;
                    expect_lit = false;
                    continue;
                }
                i = j;
                expect_lit = false;
                continue;
            }

            // 2) Single-quoted string literal: `N'...'` or `'...'` (no escaped `''`)
            if (c == b'\'' || ((c == b'N' || c == b'n') && i + 1 < b.len() && b[i + 1] == b'\''))
                && let Some((inner, j)) = parse_simple_quoted(sql, i)
                && is_safe_dml_value_terminator(b, j)
            {
                if count == 0 {
                    norm_sql.clear();
                    norm_pdef.clear();
                } else {
                    norm_pdef.push_str(", ");
                }
                norm_sql.push_str(&sql[last_copied..i]);
                let pname = SP_PARAM_NAMES[count];
                norm_sql.push_str(pname);
                norm_pdef.push_str(pname);
                norm_pdef.push_str(" NVARCHAR(4000)");
                out_args[count] = (pname, FastRpcVal::Str(inner));
                count += 1;
                last_copied = j;
                i = j;
                expect_lit = false;
                continue;
            }
        }

        // Skip non-parameterized quoted strings `'...'`
        if c == b'\'' {
            i += 1;
            while i < b.len() {
                if b[i] == b'\'' {
                    if i + 1 < b.len() && b[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            expect_lit = false;
            continue;
        }

        if c == b'(' {
            paren_depth += 1;
            expect_lit = kind == DmlKind::Insert && in_values && paren_depth == 1;
            i += 1;
            continue;
        }
        if c == b')' {
            paren_depth = paren_depth.saturating_sub(1);
            expect_lit = false;
            i += 1;
            continue;
        }
        if c == b',' {
            expect_lit = kind == DmlKind::Insert && in_values && paren_depth == 1;
            i += 1;
            continue;
        }

        // Comparison / assignment operators in UPDATE SET / WHERE or DELETE WHERE
        if paren_depth == 0
            && ((kind == DmlKind::Update && (in_set || in_where))
                || (kind == DmlKind::Delete && in_where))
        {
            if c == b'=' {
                expect_lit = true;
                i += 1;
                continue;
            }
            if in_where {
                if c == b'!' && i + 1 < b.len() && b[i + 1] == b'=' {
                    expect_lit = true;
                    i += 2;
                    continue;
                }
                if c == b'<' || c == b'>' {
                    expect_lit = true;
                    if i + 1 < b.len()
                        && (b[i + 1] == b'=' || (c == b'<' && b[i + 1] == b'>'))
                    {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
            }
        }

        // Identifiers / keywords
        if c.is_ascii_alphabetic() || c == b'_' || c == b'@' {
            let start = i;
            i += 1;
            while i < b.len() && is_ident_byte(b[i]) {
                i += 1;
            }
            expect_lit = false;
            if paren_depth == 0 {
                let word = &b[start..i];
                if word.eq_ignore_ascii_case(b"OUTPUT")
                    || word.eq_ignore_ascii_case(b"SELECT")
                    || word.eq_ignore_ascii_case(b"EXEC")
                    || word.eq_ignore_ascii_case(b"EXECUTE")
                {
                    return 0;
                }
                match kind {
                    DmlKind::Insert => {
                        if word.eq_ignore_ascii_case(b"VALUES") {
                            in_values = true;
                        }
                    }
                    DmlKind::Update => {
                        if word.eq_ignore_ascii_case(b"SET") && !in_where {
                            in_set = true;
                        } else if word.eq_ignore_ascii_case(b"WHERE") {
                            in_set = false;
                            in_where = true;
                        } else if word.eq_ignore_ascii_case(b"FROM") {
                            return 0;
                        }
                    }
                    DmlKind::Delete => {
                        if word.eq_ignore_ascii_case(b"WHERE") {
                            in_where = true;
                        }
                    }
                }
            }
            continue;
        }

        expect_lit = false;
        i += 1;
    }

    if count > 0 {
        norm_sql.push_str(&sql[last_copied..]);
    }
    count
}
