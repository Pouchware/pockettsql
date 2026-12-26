use pockettsql_types::collation::Name;
use super::inline_budget::InlineBudget;
use super::*;
use pockettsql_binder::lower::storage_text;

/// Fast trim for parameter definitions: avoids Unicode `trim_matches` when the
/// string is empty or already bounded by non-whitespace ASCII bytes.
#[inline(always)]
fn trim_pdef_fast(s: &str) -> &str {
    let b = s.as_bytes();
    if b.is_empty() {
        return s;
    }
    let first = b[0];
    let last = b[b.len() - 1];
    if first > b' ' && first < 0x80 && last > b' ' && last < 0x80 {
        return s;
    }
    s.trim()
}

/// Whether the lowered SQLite SQL invokes any function that reads `SessionClock`.
#[inline]
fn sql_uses_clock(sqlite_sql: &str) -> bool {
    sqlite_sql.contains("tsql_getdate")
        || sqlite_sql.contains("tsql_getutcdate")
        || sqlite_sql.contains("tsql_sysdatetime")
        || sqlite_sql.contains("tsql_period_start")
        || sqlite_sql.contains("tsql_parse")
        || sqlite_sql.contains("tsql_next_seq")
        || sqlite_sql.contains("tsql_eval_scalar_udf")
        || sqlite_sql.contains("tsql_eval_mstvf_json")
}

/// Fast zero-stack-copy check for the common steady-state case where arguments
/// arrive in declaration order with no unused parameters.
#[inline(always)]
fn fast_identity_args_match(
    declarations: Option<&[CachedVarDecl]>,
    unused: &[usize],
    args: &[(&str, FastRpcVal<'_>)],
) -> bool {
    let decls = declarations.unwrap_or_default();
    if decls.is_empty() && args.is_empty() {
        return true;
    }
    if args.len() != decls.len() || !unused.is_empty() {
        return false;
    }
    let mut saw_named = false;
    for (decl, &(arg_name, _)) in decls.iter().zip(args.iter()) {
        if arg_name.is_empty() {
            if saw_named {
                return false;
            }
        } else {
            saw_named = true;
            let a = arg_name.strip_prefix('@').unwrap_or(arg_name);
            let d = decl.name_lower.strip_prefix('@').unwrap_or(&decl.name_lower);
            if !a.eq_ignore_ascii_case(d) {
                return false;
            }
        }
    }
    true
}

#[inline(always)]
fn bound_arg_value<'a>(
    bindings: Option<&super::rpc_arguments::Bindings>,
    args: &[(&str, FastRpcVal<'a>)],
    index: usize,
) -> Result<FastRpcVal<'a>, SqlError> {
    match bindings {
        None => args
            .get(index)
            .map(|arg| arg.1)
            .ok_or_else(|| SqlError::internal("Missing compiled RPC binding.")),
        Some(b) => b.value(args, index),
    }
}

/// Whether another session was in the way. The rollback of one stops the reads
/// of all others that share its memory.
pub(super) fn is_storage_lock(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseLocked | rusqlite::ErrorCode::DatabaseBusy)
    ) || error.sqlite_error().is_some_and(|e| e.extended_code.get() == rusqlite::ffi::SQLITE_ABORT_ROLLBACK)
}

struct PlanL1Guard {
    entry: Option<LocalPlanL1Entry>,
    epoch: u64,
}

impl Drop for PlanL1Guard {
    #[inline(always)]
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            let expected_epoch = self.epoch;
            let _ = THREAD_PLAN_L1.try_with(|cell| {
                let mut l1 = cell.borrow_mut();
                if l1.epoch == expected_epoch {
                    if l1.entries.len() >= 16 {
                        l1.entries.remove(0);
                    }
                    l1.entries.push(entry);
                }
            });
        }
    }
}

struct WriteL1Guard {
    entry: Option<LocalWriteL1Entry>,
    epoch: u64,
}

impl Drop for WriteL1Guard {
    #[inline(always)]
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            let expected_epoch = self.epoch;
            let _ = THREAD_WRITE_L1.try_with(|cell| {
                let mut l1 = cell.borrow_mut();
                if l1.epoch == expected_epoch {
                    if l1.entries.len() >= 16 {
                        l1.entries.remove(0);
                    }
                    l1.entries.push(entry);
                }
            });
        }
    }
}

struct FastNormScratchGuard {
    norm_sql: String,
    norm_pdef: String,
}

impl FastNormScratchGuard {
    #[inline(always)]
    fn take() -> Self {
        let (norm_sql, norm_pdef) = THREAD_FAST_SCRATCH.with(|cell| {
            let mut pair = cell.borrow_mut();
            (std::mem::take(&mut pair.0), std::mem::take(&mut pair.1))
        });
        Self { norm_sql, norm_pdef }
    }
}

impl Drop for FastNormScratchGuard {
    #[inline(always)]
    fn drop(&mut self) {
        let mut norm_sql = std::mem::take(&mut self.norm_sql);
        let mut norm_pdef = std::mem::take(&mut self.norm_pdef);
        if norm_sql.capacity() > 4096 {
            norm_sql = String::new();
        }
        if norm_pdef.capacity() > 1024 {
            norm_pdef = String::new();
        }
        let _ = THREAD_FAST_SCRATCH.try_with(|cell| {
            let mut pair = cell.borrow_mut();
            if pair.0.capacity() < norm_sql.capacity() {
                pair.0 = norm_sql;
            }
            if pair.1.capacity() < norm_pdef.capacity() {
                pair.1 = norm_pdef;
            }
        });
    }
}

impl Session {
    /// A text without compile errors. The general path reports all errors.
    fn compilable(&self, sql: &str, pdef: &str) -> Option<crate::engine::ParsedBatchEntry> {
        let entry = self.parse_cached(sql).ok()?;
        let declared = if pdef.is_empty() { Arc::default() } else { self.parse_pdef_shared(pdef).ok()? };
        let resolved = entry.batches.iter()
            .all(|batch| batch.variables.check(declared.iter().map(|d| d.orig_name.as_ref())).is_ok());
        resolved.then_some(entry)
    }

    pub(super) fn parse_pdef_shared(&self, pdef_trimmed: &str) -> Result<Arc<[CachedVarDecl]>, SqlError> {
        if let Some(cached) = self.shared.pdef_cache.get(pdef_trimmed) {
            return Ok(cached);
        }
        let declarations = pockettsql_parser::parser::parse_parameter_list(pdef_trimmed)?;
        let mut vec_decls = Vec::with_capacity(declarations.len());
        let mut names = std::collections::HashSet::new();
        for vd in declarations {
            let name_lower = vd.name.name_key();
            if !names.insert(name_lower.clone()) {
                return Err(SqlError::new(134, 15, 1, format!(
                    "The variable name '@{}' has already been declared. Variable names must be unique within a query batch or stored procedure.", vd.name
                )));
            }
            // Cache syntax only. Parameters store alias candidates separately
            // from the scalar placeholder. Never cache a database's base type.
            let sql_type = match &vd.table_type {
                Some(obj) => SqlType::UserDefined(Box::new(obj.display())),
                None => vd.sql_type.clone(),
            };
            vec_decls.push(CachedVarDecl {
                orig_name: Box::from(vd.name.as_str()),
                name_lower: name_lower.into_boxed_str(),
                sql_type,
                default_init: vd.default,
                is_output: vd.is_output,
                is_table: vd.is_readonly,
                is_cursor: vd.is_cursor,
            });
        }
        let arc: Arc<[CachedVarDecl]> = Arc::from(vec_decls);
        if pdef_trimmed.len() <= 2048 {
            self.shared.pdef_cache.insert(pdef_trimmed, Arc::clone(&arc));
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
        let mut result = self.compiled_select_inner(sql, pdef, rpc_args, client_ce, sink);
        // A failed read cannot lend a stale snapshot to a retry. The inner
        // statement guard has reset the statement before the snapshot ends.
        match &mut result {
            Ok(Some(_)) => self.last_error = 0,
            Ok(None) => {}
            Err(error) => self.finish_compiled_select_error(error),
        }
        result
    }

    #[cold]
    #[inline(never)]
    fn finish_compiled_select_error(&mut self, error: &mut SqlError) {
        self.release_read_snapshot();
        self.mark_wrong_kind(error);
        self.adapt_to_version(error);
        self.record_statement_error(error);
    }

    #[cold]
    #[inline(never)]
    fn select_fast_path_blocked(&self, pdef_trimmed: &str) -> bool {
        self.has_own_text_rules()
            || self.fmtonly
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
            || self.transaction.depth() != 0
            || self.transaction.schema_changed()
            || self.has_staged_ops()
            || self.has_nondefault_planner_set_options()
            || self.isolation_level != IsolationLevel::ReadCommitted
            || !self.cold().user_stack.is_empty()
            || (pdef_trimmed.is_empty() && !self.cold().vars.is_empty())
    }

    fn compiled_select_inner<S: CompiledRowSink>(
        &mut self,
        sql: &str,
        pdef: &str,
        rpc_args: &[(&str, FastRpcVal<'_>)],
        client_ce: bool,
        sink: &mut S,
    ) -> Result<Option<u64>, SqlError> {
        self.transaction.require_usable()?;
        let pdef_trimmed = trim_pdef_fast(pdef);
        if !(self.reset_clean
            && self.default_collation
            && self.transaction.depth() == 0
            && self.isolation_level == IsolationLevel::ReadCommitted)
            && self.select_fast_path_blocked(pdef_trimmed)
        {
            return Ok(None);
        }
        if (!pdef_trimmed.is_empty() && rpc_args.is_empty())
            || sql.len() > 8192
            || pdef.len() > 2048
        {
            return Ok(None);
        }

        if pdef_trimmed.is_empty() && rpc_args.is_empty() {
            return self.execute_compiled_select_adhoc(sql, client_ce, sink);
        }

        self.execute_compiled_select_inner(sql, pdef_trimmed, rpc_args, client_ce, sink)
    }

    /// Outlined so parameterized RPC calls do not pay for the ad-hoc scratch arrays
    /// (`exec_args` / `sp_args`) on their stack frame.
    #[inline(never)]
    fn execute_compiled_select_adhoc<S: CompiledRowSink>(
        &mut self,
        sql: &str,
        client_ce: bool,
        sink: &mut S,
    ) -> Result<Option<u64>, SqlError> {
        let mut exec_args = [("", FastRpcVal::Null); 16];
        if let Some((stmt_sql, pdef_sql, n_args)) =
            try_scan_sql_batch_sp_executesql(sql, &mut exec_args)
        {
            let pdef_sub = trim_pdef_fast(pdef_sql);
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

        let mut scratch = FastNormScratchGuard::take();
        let mut sp_args = [("", FastRpcVal::Null); 8];
        let n_sp = try_simple_parameterize(
            sql,
            &mut scratch.norm_sql,
            &mut scratch.norm_pdef,
            &mut sp_args,
        );
        if n_sp > 0 {
            return self.execute_compiled_select_inner(
                &scratch.norm_sql,
                &scratch.norm_pdef,
                &sp_args[..n_sp],
                client_ce,
                sink,
            );
        }
        drop(scratch);
        self.execute_compiled_select_inner(sql, "", &[], client_ce, sink)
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
            self.finish_attention();
            return Err(SqlError::cancelled());
        }
        self.maybe_sync_db_cache();

        let inst_ptr = Arc::as_ptr(&self.instance);
        let db_lower = &*self.current_db_lower;

        // Fast shard/thread-local L1 MRU hit (back of `Vec`) without hashing, Arc
        // refcount traffic, or holding a `RefCell` borrow across `sqlite3_step`.
        let mru_hit = THREAD_PLAN_L1.with(|cell| {
            let mut l1 = cell.borrow_mut();
            let hit = l1.entries.last().is_some_and(|e| {
                e.inst_ptr == inst_ptr
                    && &*e.db_lower == db_lower
                    && &*e.sql == sql
                    && &*e.pdef == pdef_trimmed
            });
            if hit {
                let epoch = l1.epoch;
                l1.entries.pop().map(|entry| (epoch, entry))
            } else {
                None
            }
        });
        if let Some((epoch, entry)) = mru_hit {
            let mut guard = PlanL1Guard {
                entry: Some(entry),
                epoch,
            };
            let entry_ref = guard.entry.as_mut().unwrap();
            let gate = entry_ref.read_gate.take();
            let mut schema_stale = false;
            let res = 'gated: {
                let _read = match &gate {
                    Some(gate_ref) => match gate_ref.try_read() {
                        Some(g) => Some(g),
                        None => break 'gated Ok(None),
                    },
                    None => None,
                };
                if self.instance.lock_manager.has_holders_seqcst() {
                    break 'gated Ok(None);
                }
                let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
                if entry_ref.schema_ver != cur_ver {
                    schema_stale = true;
                    break 'gated Ok(None);
                }
                self.execute_compiled_select_verified(
                    entry_ref, cur_ver, sql, pdef_trimmed, rpc_args, client_ce, sink, started,
                )
            };
            entry_ref.read_gate = gate;
            if schema_stale {
                guard.entry = None;
            } else {
                return res;
            }
        }

        let cur_ver = self.db_schema_ver.load(Ordering::Relaxed);
        let Some((epoch, entry)) =
            self.resolve_select_l1_miss(cur_ver, sql, pdef_trimmed, rpc_args)?
        else {
            return Ok(None);
        };

        let mut guard = PlanL1Guard {
            entry: Some(entry),
            epoch,
        };
        let entry_ref = guard.entry.as_mut().unwrap();
        let gate = entry_ref.read_gate.take();
        // One shard-local gate covers every source through parallel scans,
        // row delivery and early exits, without allocating or cloning Arc on cache hits.
        let res = 'gated: {
            let _read = match &gate {
                Some(gate_ref) => match gate_ref.try_read() {
                    Some(g) => Some(g),
                    None => break 'gated Ok(None),
                },
                None => None,
            };
            if self.instance.lock_manager.has_holders_seqcst()
                || self.db_schema_ver.load(Ordering::Acquire) != cur_ver
            {
                break 'gated Ok(None);
            }
            self.execute_compiled_select_verified(
                entry_ref, cur_ver, sql, pdef_trimmed, rpc_args, client_ce, sink, started,
            )
        };
        entry_ref.read_gate = gate;
        res
    }

    #[cold]
    #[inline(never)]
    fn resolve_select_l1_miss(
        &mut self,
        cur_ver: u64,
        sql: &str,
        pdef_trimmed: &str,
        rpc_args: &[(&str, FastRpcVal<'_>)],
    ) -> Result<Option<(u64, LocalPlanL1Entry)>, SqlError> {
        let inst_ptr = Arc::as_ptr(&self.instance);
        let key_hash = hash_plan_key(&self.current_db_lower, cur_ver, sql, pdef_trimmed);
        let secondary_hit = THREAD_PLAN_L1.with(|cell| {
            let mut l1 = cell.borrow_mut();
            // Prune entries belonging to dropped instances.
            l1.entries.retain(|e| e.owner.strong_count() > 0);
            let pos = l1.entries.iter().position(|e| {
                e.inst_ptr == inst_ptr
                    && e.hash == key_hash
                    && e.schema_ver == cur_ver
                    && *e.db_lower == *self.current_db_lower
                    && &*e.sql == sql
                    && &*e.pdef == pdef_trimmed
            })?;
            let epoch = l1.epoch;
            Some((epoch, l1.entries.swap_remove(pos)))
        });
        if let Some(hit) = secondary_hit {
            return Ok(Some(hit));
        }

        fn acquire_shard_gate(
            instance: &Instance,
            inst_ptr: *const Instance,
            read_keys: &[LockKey],
        ) -> Option<Arc<pockettsql_catalog::ReaderGate>> {
            if read_keys.is_empty() {
                return None;
            }
            let reused = THREAD_PLAN_L1.with(|cell| {
                let l1 = cell.borrow();
                l1.entries.iter().find_map(|e| {
                    if e.inst_ptr == inst_ptr
                        && e.owner.strong_count() > 0
                        && e.plan.read_keys.as_ref() == read_keys
                    {
                        e.read_gate.clone()
                    } else {
                        None
                    }
                })
            });
            reused.or_else(|| instance.lock_manager.register_reader(read_keys))
        }

        if let Some((db_k, sql_k, pdef_k, hit)) =
            self.shared
                .plan_cache
                .get(key_hash, &self.current_db_lower, cur_ver, sql, pdef_trimmed)
        {
            let read_gate = acquire_shard_gate(&self.instance, inst_ptr, &hit.read_keys);
            let epoch = THREAD_PLAN_L1.with(|c| c.borrow().epoch);
            return Ok(Some((
                epoch,
                LocalPlanL1Entry {
                    owner: Arc::downgrade(&self.instance),
                    inst_ptr,
                    hash: key_hash,
                    schema_ver: cur_ver,
                    db_lower: db_k,
                    sql: sql_k,
                    pdef: pdef_k,
                    read_gate,
                    plan: hit,
                    stmt_gen: 0,
                    raw_stmt: std::ptr::null_mut(),
                },
            )));
        }
        if self.instance.lock_manager.has_holders() {
            return Ok(None);
        }
        self.retire_stale_snapshot();
        if self.null_eliminated.load(Ordering::Relaxed) {
            self.null_eliminated.store(false, Ordering::Relaxed);
        }
        if contains_ascii_ignore_case(pdef_trimmed, "out")
            || contains_ascii_ignore_case(sql, "query_store")
            || contains_ascii_ignore_case(sql, "__sys_")
            || contains_ascii_ignore_case(sql, "sys.")
            || contains_ascii_ignore_case(sql, "formatmessage")
        {
            return Ok(None);
        }
        let Some(entry) = self.compilable(sql, pdef_trimmed) else { return Ok(None) };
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
        let tables = sel.table_references();
        if self.requires_catalog_execution(&tables)? {
            return Ok(None);
        }

        let pdef_decls = if pdef_trimmed.is_empty() {
            None
        } else {
            Some(self.parse_pdef_shared(pdef_trimmed)?)
        };

        if pdef_decls.as_deref().is_some_and(|ds| ds.iter().any(|d| matches!(d.sql_type, SqlType::UserDefined(_)))) {
            return Ok(None);
        }
        let Some(bindings) = compiled_arguments(pdef_decls.as_deref(), &[], rpc_args, pdef_trimmed, sql)? else {
            return Ok(None);
        };
        let mut dummy_vars = HashMap::new();
        if let Some(decls) = &pdef_decls {
            dummy_vars.reserve(decls.len());
            for (i, d) in decls.iter().enumerate() {
                let fv = bindings.value(rpc_args, i)?;
                let sv = convert_fast_parameter(fv, &d.sql_type, 5)?;
                dummy_vars.insert(d.name_lower.to_string(), (d.sql_type.clone(), sv));
            }
        }
        let had_cold = self.cold.is_some();
        let saved_vars = if !dummy_vars.is_empty() || had_cold {
            Some(std::mem::replace(&mut self.cold_mut().vars, dummy_vars))
        } else {
            None
        };

        let before_bind = self.attachment_epoch.get();
        let _compile_clock = self.hold_clock(true);
        let bind_attempt = (|| -> Result<Option<Arc<CompiledSelectPlan>>, SqlError> {
            let (sel_rw, mstvf_temps) = match self.materialize_mstvfs_in_select(sel) {
                // The ordinary path sends the columns before this error.
                Err(error) if error.in_function => return Ok(None),
                found => found?,
            };
            if sel_rw.is_some() {
                self.drop_mstvf_temps(&mstvf_temps);
                return Ok(None);
            }
            let rw_sel = pockettsql_planner::rewrite_select(sel);
            let exec_sel = rw_sel.as_ref().unwrap_or(sel);
            let eligible_parallel_gb = select_is_parallel_group_by_candidate(exec_sel);
            if !eligible_parallel_gb {
                let planner_cfg = pockettsql_planner::PlannerConfig {
                    parallel_db_path: self
                        .instance
                        .parallel_read_db_path(&self.current_db_cached),
                    maxdop: sel.query_hints.maxdop.unwrap_or(0) as usize,
                    trancount: 0,
                    force_for_showplan: false,
                    work_mem_bytes: self.shared.metrics.work_mem_bytes.load(Ordering::Relaxed),
                };
                if pockettsql_planner::will_intercept_select(sel, &self.conn, self, planner_cfg)
                {
                    return Ok(None);
                }
            }
            let bound = match bind_select(exec_sel, &self.conn, self) {
                // The ordinary path names every unknown type.
                Err(error) if error.number == 243 || error.trailing_info.is_some() => return Ok(None),
                bound => bound?,
            };
            if self.attachment_epoch.get() != before_bind
                || bound.has_volatile_sysvar
                || !self.constants_hold(bound.startup.as_deref(), &bound.params, &bound.param_origins)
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
            let parallel_agg = build_parallel_group_by_plan(
                &self.conn, exec_sel,
                &bound.sql,
                &bound.columns,
                bound.params.is_empty(),
            );
            let mut read_keys = Vec::new();
            for name in tables {
                let key = self.schema_key(name);
                if !read_keys.contains(&key) {
                    read_keys.push(key);
                }
            }
            let uses_clock = sql_uses_clock(&bound.sql);
            let uses_null_notice = parallel_agg.is_some()
                || bound.sql.contains("tsql_null_seen()")
                || bound.sql.contains("tsql_eval_scalar_udf")
                || bound.sql.contains("tsql_eval_mstvf_json");
            let has_clr_columns = bound.columns.iter().any(|c| {
                matches!(
                    c.sql_type,
                    SqlType::HierarchyId
                        | SqlType::Geometry
                        | SqlType::Geography
                        | SqlType::SqlVariant
                )
            });
            Ok(Some(Arc::new(CompiledSelectPlan {
                read_keys: read_keys.into_boxed_slice(),
                unused_params: unused_parameters(pdef_decls.as_deref(), &slots),
                declarations: pdef_decls.clone(),
                sqlite_sql: Box::from(bound.sql.as_str()),
                columns: bound.columns.into_boxed_slice(),
                col_kinds,
                slots: slots.into_boxed_slice(),
                qs_entry: self.query_store.get_or_create_entry(sql),
                colmeta_wire: std::sync::OnceLock::new(),
                colmeta_ce_wire: std::sync::OnceLock::new(),
                parallel_agg,
                uses_clock,
                uses_null_notice,
                has_clr_columns,
                slow: false.into(),
            })))
        })();

        if let Some(prev) = saved_vars {
            if !had_cold && prev.is_empty() {
                // Keep cold `None` when dummy_vars was the only reason it existed.
                self.cold = None;
            } else {
                self.cold_mut().vars = prev;
            }
        }
        let Some(built) = bind_attempt? else {
            return Ok(None);
        };
        let (db_k, sql_k, pdef_k, cached) = self.shared.plan_cache.insert(
            key_hash,
            &self.current_db_lower,
            cur_ver,
            sql,
            pdef_trimmed,
            built,
        );
        let read_gate = acquire_shard_gate(&self.instance, inst_ptr, &cached.read_keys);
        let epoch = THREAD_PLAN_L1.with(|c| c.borrow().epoch);
        Ok(Some((
            epoch,
            LocalPlanL1Entry {
                owner: Arc::downgrade(&self.instance),
                inst_ptr,
                hash: key_hash,
                schema_ver: cur_ver,
                db_lower: db_k,
                sql: sql_k,
                pdef: pdef_k,
                read_gate,
                plan: cached,
                stmt_gen: 0,
                raw_stmt: std::ptr::null_mut(),
            },
        )))
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn execute_compiled_select_verified<S: CompiledRowSink>(
        &mut self,
        entry: &mut LocalPlanL1Entry,
        cur_ver: u64,
        sql: &str,
        pdef_trimmed: &str,
        rpc_args: &[(&str, FastRpcVal<'_>)],
        client_ce: bool,
        sink: &mut S,
        started: Option<std::time::Instant>,
    ) -> Result<Option<u64>, SqlError> {
        let cached = &entry.plan;
        if cached.slow.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if fast_identity_args_match(cached.declarations.as_deref(), &cached.unused_params, rpc_args) {
            self.execute_compiled_select_bound(entry, cur_ver, rpc_args, None, client_ce, sink, started)
        } else {
            self.execute_compiled_select_mapped(entry, cur_ver, sql, pdef_trimmed, rpc_args, client_ce, sink, started)
        }
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn execute_compiled_select_mapped<S: CompiledRowSink>(
        &mut self,
        entry: &mut LocalPlanL1Entry,
        cur_ver: u64,
        sql: &str,
        pdef_trimmed: &str,
        rpc_args: &[(&str, FastRpcVal<'_>)],
        client_ce: bool,
        sink: &mut S,
        started: Option<std::time::Instant>,
    ) -> Result<Option<u64>, SqlError> {
        let cached = &entry.plan;
        let Some(bindings) = compiled_arguments(
            cached.declarations.as_deref(),
            &cached.unused_params,
            rpc_args,
            pdef_trimmed,
            sql,
        )? else {
            return Ok(None);
        };
        self.execute_compiled_select_bound(
            entry,
            cur_ver,
            rpc_args,
            Some(&bindings),
            client_ce,
            sink,
            started,
        )
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn execute_compiled_select_bound<S: CompiledRowSink>(
        &mut self,
        entry: &mut LocalPlanL1Entry,
        cur_ver: u64,
        rpc_args: &[(&str, FastRpcVal<'_>)],
        bindings: Option<&super::rpc_arguments::Bindings>,
        client_ce: bool,
        sink: &mut S,
        started: Option<std::time::Instant>,
    ) -> Result<Option<u64>, SqlError> {
        let cached = &entry.plan;
        let uses_null_notice = cached.uses_null_notice;
        if uses_null_notice && self.null_eliminated.load(Ordering::Relaxed) {
            self.null_eliminated.store(false, Ordering::Relaxed);
        }
        let _clock = cached.uses_clock.then(|| self.hold_clock(true));

        if cached.parallel_agg.is_some()
            && self.read_snap_allowed
            && self.transaction.depth() == 0
            && !self.transaction.storage_active()
        {
            let plan = Arc::clone(&entry.plan);
            if let Some(ref par) = plan.parallel_agg
                && let Some(row_count) =
                    self.try_exec_parallel_group_by(&plan, par, client_ce, sink)?
            {
                if sink.should_abort() {
                    return sink.take_error().map_or(Ok(None), Err);
                }
                if uses_null_notice
                    && self.ansi_warnings
                    && self.null_eliminated.swap(false, Ordering::Relaxed)
                    && let ExecOutput::Message(message) = ExecOutput::null_eliminated()
                {
                    sink.on_message(&message);
                }
                self.rowcount = row_count.min(i32::MAX as u64) as i32;
                return Ok(Some(row_count));
            }
        }

        // Prepare inside the snapshot that will run the statement.
        self.prepare_read_snapshot()?;
        let cur_stmt_gen = self.conn.fast_stmt_gen();
        let raw_stmt = if entry.stmt_gen == cur_stmt_gen && !entry.raw_stmt.is_null() {
            entry.raw_stmt
        } else {
            let (new_gen, s) = match self.conn.get_or_prepare_select(&entry.plan, cur_ver) {
                Ok(v) => v,
                // Only the general path can wait and repeat a statement.
                Err(e) if is_storage_lock(&e) => return Ok(None),
                Err(e) => return Err(self.map_sqlite_err(e)),
            };
            if let Err(e) = unsafe { pockettsql_catalog::writer::validate_bind_count(s, entry.plan.slots.len()) } {
                return Err(self.map_sqlite_err(e));
            }
            entry.stmt_gen = new_gen;
            entry.raw_stmt = s;
            s
        };

        let plan = &entry.plan;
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
                    param_pos,
                    sql_type,
                } => {
                    let fv = bound_arg_value(bindings, rpc_args, *param_pos)?;
                    if matches!(fv, FastRpcVal::Str(_) | FastRpcVal::VarChar(_) | FastRpcVal::Bin(_)) {
                        guard.1 = true;
                    }
                    bind_fast_rpc_param_raw(raw_stmt, bind_idx, fv, sql_type)?
                }
            };
            if rc != rusqlite::ffi::SQLITE_OK {
                guard.1 = true;
                let error = raw_sqlite_error(&self.conn, rc);
                drop(guard);
                return Err(self.map_sqlite_err(error));
            }
        }

        let colmeta_slot = if client_ce {
            &plan.colmeta_ce_wire
        } else {
            &plan.colmeta_wire
        };
        if plan.has_clr_columns {
            pockettsql_types::hierarchy::enter_database(&self.current_db_cached);
        }
        sink.on_columns_cached(&plan.columns, colmeta_slot);
        let cols = &plan.columns;
        let kinds = &plan.col_kinds;
        if sink.should_abort() {
            return sink.take_error().map_or(Ok(None), Err);
        }
        let uses_udf = plan.uses_clock;
        let mut row_count = 0u64;
        let budget = InlineBudget::start(&mut self.conn, uses_udf);
        loop {
            let rc = unsafe { rusqlite::ffi::sqlite3_step(raw_stmt) };
            if rc == rusqlite::ffi::SQLITE_ROW {
                sink.on_row_start();
                for (cidx, (col, &kind)) in cols.iter().zip(kinds.iter()).enumerate() {
                    let cell =
                        unsafe { read_fast_cell_direct(raw_stmt, cidx as std::ffi::c_int, kind, &col.sql_type)? };
                    sink.on_cell(col, cell);
                }
                sink.on_row_end();
                // SQLITE_DONE can immediately follow the failed cell. Never
                // require another SQLITE_ROW to discover a rejected output.
                if sink.should_abort() {
                    return sink.take_error().map_or(Ok(None), Err);
                }
                row_count += 1;
            } else if rc == rusqlite::ffi::SQLITE_DONE {
                break;
            } else {
                let error = raw_sqlite_error(&self.conn, rc);
                drop(guard);
                if budget.spent() {
                    plan.slow.store(true, Ordering::Relaxed);
                    return Ok(None);
                }
                if row_count == 0 && is_storage_lock(&error) {
                    return Ok(None);
                }
                let mut mapped = self.map_sqlite_err(error);
                if uses_null_notice
                    && self.ansi_warnings
                    && self.null_eliminated.swap(false, Ordering::Relaxed)
                    && mapped.trailing_info.is_none()
                    && let ExecOutput::Message(message) = ExecOutput::null_eliminated()
                {
                    mapped.trailing_info = Some(message);
                }
                return Err(mapped);
            }
        }
        drop(guard);
        drop(budget);

        if uses_null_notice
            && self.ansi_warnings
            && self.null_eliminated.swap(false, Ordering::Relaxed)
            && let ExecOutput::Message(message) = ExecOutput::null_eliminated()
        {
            sink.on_message(&message);
        }

        self.rowcount = row_count as i32;
        if let Some(started_at) = started {
            self.record_fast_select_metrics(plan.qs_entry.as_deref(), started_at);
        } else {
            self.pending_fast_queries += 1;
        }
        Ok(Some(row_count))
    }

    #[cold]
    #[inline(never)]
    fn record_fast_select_metrics(
        &mut self,
        qs_entry: Option<&pockettsql_catalog::QueryStoreEntry>,
        started_at: std::time::Instant,
    ) {
        let batch_count = self.pending_fast_queries + 1;
        self.pending_fast_queries = 0;
        let elapsed_us = started_at.elapsed().as_micros() as u64;
        self.shared
            .metrics
            .inc_queries_by_for_session(self.session_id, batch_count);
        if let Some(qs) = qs_entry {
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
        self.shared
            .metrics
            .record_query_duration_for_session(self.session_id, elapsed_us);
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
        let result = self.try_compiled_dml(sql, pdef, rpc_args);
        match &result {
            Err(error) => self.record_statement_error(error),
            Ok(Some(CompiledDmlOutcome::Done { .. })) => self.last_error = 0,
            // A fallback or a pending group commit is not a completed statement.
            _ => {}
        }
        result
    }

    #[cold]
    #[inline(never)]
    fn dml_fast_path_blocked(&self, pdef_trimmed: &str) -> bool {
        self.has_own_text_rules()
            || self.fmtonly
            || self.noexec
            || self.showplan_text
            || self.showplan_xml
            || self.showplan_all
            || self.stats_io
            || self.stats_time
            || self.parseonly
            || self.numeric_roundabort
            || self.implicit_transactions
            || self.lock_timeout_ms >= 0
            || self.transaction.depth() != 0
            || self.transaction.schema_changed()
            || self.has_staged_ops()
            || self.xact_abort
            || self.has_nondefault_planner_set_options()
            || self.cold().identity_insert_table.is_some()
            || self.cold().trigger_depth > 0
            || !self.cold().user_stack.is_empty()
            || (pdef_trimmed.is_empty() && !self.cold().vars.is_empty())
    }

    fn try_compiled_dml(
        &mut self,
        sql: &str,
        pdef: &str,
        rpc_args: &[(&str, FastRpcVal<'_>)],
    ) -> Result<Option<CompiledDmlOutcome>, SqlError> {
        self.transaction.require_usable()?;
        let pdef_trimmed = trim_pdef_fast(pdef);
        if !(self.reset_clean
            && self.default_collation
            && self.transaction.depth() == 0
            && self.isolation_level == IsolationLevel::ReadCommitted)
            && self.dml_fast_path_blocked(pdef_trimmed)
        {
            return Ok(None);
        }
        if self.instance.database_options.is_on(&self.current_db_cached, "is_read_only")
            || self.instance.lock_manager.has_holders()
            || self.instance.snapshot_manager.has_snapshot_activity()
            || (!self.is_sysadmin_login && !self.is_current_principal_sysadmin())
            || self.instance.has_wal_archiver()
            || self.instance.has_replication_hook()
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

            let mut scratch = FastNormScratchGuard::take();
            let mut sp_args = [("", FastRpcVal::Null); 8];
            let n_sp = try_simple_parameterize_dml(
                sql,
                &mut scratch.norm_sql,
                &mut scratch.norm_pdef,
                &mut sp_args,
            );
            if n_sp > 0 {
                return self.execute_compiled_dml_inner(
                    &scratch.norm_sql,
                    &scratch.norm_pdef,
                    &sp_args[..n_sp],
                );
            }
            drop(scratch);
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
            self.finish_attention();
            return Err(SqlError::cancelled());
        }
        self.maybe_sync_db_cache();

        // Pairs with bump_db_schema_version. A new version implies that the
        // epoch retiring older snapshots is visible as well.
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        let inst_ptr = Arc::as_ptr(&self.instance);
        let db_lower = &*self.current_db_lower;

        let l1_hit = THREAD_WRITE_L1.with(|cell| {
            let mut l1 = cell.borrow_mut();
            let hit = l1.entries.last().is_some_and(|e| {
                e.inst_ptr == inst_ptr
                    && e.schema_ver == cur_ver
                    && &*e.db_lower == db_lower
                    && &*e.sql == sql
                    && &*e.pdef == pdef_trimmed
            });
            if hit {
                let epoch = l1.epoch;
                l1.entries.pop().map(|entry| (epoch, entry))
            } else {
                None
            }
        });

        let (l1_epoch, l1_entry) = if let Some(hit) = l1_hit {
            hit
        } else {
            let key_hash = hash_plan_key(&self.current_db_lower, cur_ver, sql, pdef_trimmed);
            let sec_hit = THREAD_WRITE_L1.with(|cell| {
                let mut l1 = cell.borrow_mut();
                l1.entries.retain(|e| e.owner.strong_count() > 0);
                let pos = l1.entries.iter().position(|e| {
                    e.inst_ptr == inst_ptr
                        && e.hash == key_hash
                        && e.schema_ver == cur_ver
                        && *e.db_lower == *self.current_db_lower
                        && &*e.sql == sql
                        && &*e.pdef == pdef_trimmed
                })?;
                let epoch = l1.epoch;
                Some((epoch, l1.entries.swap_remove(pos)))
            });
            if let Some(hit) = sec_hit {
                hit
            } else if let Some((db_k, sql_k, pdef_k, hit)) =
                self.shared
                    .write_plan_cache
                    .get(key_hash, &self.current_db_lower, cur_ver, sql, pdef_trimmed)
            {
                let epoch = THREAD_WRITE_L1.with(|c| c.borrow().epoch);
                (
                    epoch,
                    LocalWriteL1Entry {
                        owner: Arc::downgrade(&self.instance),
                        inst_ptr,
                        hash: key_hash,
                        schema_ver: cur_ver,
                        db_lower: db_k,
                        sql: sql_k,
                        pdef: pdef_k,
                        plan: hit,
                        stmt_gen: 0,
                        raw_stmt: std::ptr::null_mut(),
                    },
                )
            } else {
                self.retire_stale_snapshot();
                if contains_ascii_ignore_case(pdef_trimmed, "out")
                    || contains_ascii_ignore_case(sql, "__sys_")
                    || contains_ascii_ignore_case(sql, "sys.")
                {
                    return Ok(None);
                }
                let Some(entry) = self.compilable(sql, pdef_trimmed) else { return Ok(None) };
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
                            || matches!(upd.where_clause, Some(Expr::CurrentOf { .. }))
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
                            || matches!(del.where_clause, Some(Expr::CurrentOf { .. }))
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
                    || self.has_unique_view_index(tm.object_id)?
                    || find_temporal_meta(&self.conn, tm.object_id)?.is_some()
                    || !find_active_rls_policies(&self.conn, tm.object_id)?.is_empty()
                {
                    return Ok(None);
                }
                let Some(target) = self.simple_write_target(tm.object_id)? else {
                    return Ok(None);
                };
                // The dispatcher reports a wrong number of values and an explicit identity.
                if let Stmt::Insert(ins) = &batches[0].statements[0] {
                    let width = if ins.columns.is_empty() {
                        tm.columns.iter().filter(|c| !c.is_computed && !c.is_identity && !c.hidden).count()
                    } else {
                        ins.columns.len()
                    };
                    if tm.columns.iter().any(|c| c.is_identity && ins.columns.iter().any(|name| name.same_name(&c.name)))
                        || matches!(&ins.source, pockettsql_parser::InsertSource::Values(rows) if rows.iter().any(|row| row.len() != width))
                    {
                        return Ok(None);
                    }
                }
                let filegroup = target.filegroup;
                let allow_coordinator = !target.has_foreign_keys;

                let pdef_decls = if pdef_trimmed.is_empty() {
                    None
                } else {
                    Some(self.parse_pdef_shared(pdef_trimmed)?)
                };

                if pdef_decls.as_deref().is_some_and(|ds| ds.iter().any(|d| matches!(d.sql_type, SqlType::UserDefined(_)))) {
                    return Ok(None);
                }
                let Some(bindings) = compiled_arguments(pdef_decls.as_deref(), &[], rpc_args, pdef_trimmed, sql)? else {
                    return Ok(None);
                };
                let mut dummy_vars = HashMap::new();
                if let Some(decls) = &pdef_decls {
                    dummy_vars.reserve(decls.len());
                    for (i, d) in decls.iter().enumerate() {
                        let fv = bindings.value(rpc_args, i)?;
                        let sv = convert_fast_parameter(fv, &d.sql_type, 5)?;
                        dummy_vars.insert(d.name_lower.to_string(), (d.sql_type.clone(), sv));
                    }
                }
                let had_cold = self.cold.is_some();
                let saved_vars = if !dummy_vars.is_empty() || had_cold {
                    Some(std::mem::replace(&mut self.cold_mut().vars, dummy_vars))
                } else {
                    None
                };

                let cur_db = self.current_db_cached.to_string();
                let before_bind = self.attachment_epoch.get();
                let _compile_clock = self.hold_clock(true);
                let bind_attempt = (|| -> Result<Option<Arc<CompiledWritePlan>>, SqlError> {
                    let bound = match &batches[0].statements[0] {
                        Stmt::Insert(ins) => bind_insert(ins, &self.conn, self)?,
                        Stmt::Update(upd) => bind_update(upd, &self.conn, self)?,
                        Stmt::Delete(del) => bind_delete(del, &self.conn, self)?,
                        _ => return Ok(None),
                    };
                    // This path has no place for a message.
                    if bound.sql.contains("tsql_null_seen()") {
                        return Ok(None);
                    }
                    // A duplicate secondary key must consume the generated identity.
                    // The dispatcher knows the target and whether the value was implicit.
                    if bound.track_identity && self.conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM __sys_indexes WHERE object_id = ?1 AND is_unique = 1 AND is_primary_key = 0)",
                        params![tm.object_id], |r| r.get::<_, bool>(0),
                    ).map_err(|e| self.map_sqlite_err(e))? {
                        return Ok(None);
                    }
                    // Raw and coordinator writes cannot observe the failing NEW
                    // row. Admit them only when the dispatcher needs no observer.
                    let observe = match &batches[0].statements[0] {
                        Stmt::Insert(ins) if !bound.track_identity => {
                            if bound.single_input.is_some() {
                                self.insert_needs_observer(&tm, ins)?
                            } else {
                                self.candidate_columns(&tm, None)?.is_some()
                            }
                        }
                        Stmt::Update(upd) => self.candidate_columns(&tm, Some(upd))?.is_some(),
                        _ => false,
                    };
                    if observe {
                        return Ok(None);
                    }
                    if self.attachment_epoch.get() != before_bind
                        || bound.has_volatile_sysvar
                        || !self.constants_hold(bound.startup.as_deref(), &bound.params, &bound.param_origins)
                        || bound.params.len() > 64
                        || !bound.output_columns.is_empty()
                        || bound.sql.contains(" RETURNING ")
                        || bound.sql.contains("\"__temp_")
                        || bound.sql.contains("\"__tmp_")
                        || bound.sql.contains("\"#")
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
                                slots.push(CompiledParamSlot::RpcVar {
                                    param_pos,
                                    sql_type,
                                });
                            }
                        }
                    }

                    let shard_spec = self.instance.shard_db_spec(&cur_db, &filegroup);
                    let (shard_sql, shard_path, allow_write_coordinator) =
                        if let Some((alias, path)) = shard_spec {
                            let exec_sql = if alias != "main" {
                                let prefix = format!("{}.", sqlite_ident(&alias));
                                bound.sql.replace(&prefix, "")
                            } else {
                                bound.sql.clone()
                            };
                            let independent = super::shared_writer::is_independent(&exec_sql);
                            (Arc::from(exec_sql), Some(path), allow_coordinator && independent)
                        } else {
                            (Arc::from(bound.sql.as_str()), None, false)
                        };

                    let qs_entry = self.query_store.get_or_create_entry(sql);
                    let uses_clock = sql_uses_clock(&bound.sql);
                    Ok(Some(Arc::new(CompiledWritePlan {
                        single_input: bound.single_input,
                        unused_params: unused_parameters(pdef_decls.as_deref(), &slots),
                        declarations: pdef_decls.clone(),
                        sqlite_sql: Box::from(bound.sql.as_str()),
                        shard_sql,
                        slots: slots.into_boxed_slice(),
                        identity_table: bound.track_identity.then(|| Arc::new(tm.clone())),
                        filegroup: Arc::from(filegroup.as_str()),
                        shard_path,
                        shard_handle: std::sync::OnceLock::new(),
                        allow_write_coordinator,
                        tds_cur_cmd,
                        qs_entry,
                        uses_clock,
                        slow: false.into(),
                    })))
                })();

                if let Some(prev) = saved_vars {
                    if !had_cold && prev.is_empty() {
                        self.cold = None;
                    } else {
                        self.cold_mut().vars = prev;
                    }
                }
                let Some(compiled) = bind_attempt? else {
                    return Ok(None);
                };

                let (db_k, sql_k, pdef_k, cached) = self.shared.write_plan_cache.insert(
                    key_hash,
                    &self.current_db_lower,
                    cur_ver,
                    sql,
                    pdef_trimmed,
                    compiled,
                );
                let epoch = THREAD_WRITE_L1.with(|c| c.borrow().epoch);
                (
                    epoch,
                    LocalWriteL1Entry {
                        owner: Arc::downgrade(&self.instance),
                        inst_ptr,
                        hash: key_hash,
                        schema_ver: cur_ver,
                        db_lower: db_k,
                        sql: sql_k,
                        pdef: pdef_k,
                        plan: cached,
                        stmt_gen: 0,
                        raw_stmt: std::ptr::null_mut(),
                    },
                )
            }
        };

        let mut l1_guard = WriteL1Guard {
            entry: Some(l1_entry),
            epoch: l1_epoch,
        };
        let entry = l1_guard.entry.as_mut().unwrap();
        let cached = &entry.plan;
        if cached.slow.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let mapped_bindings = if fast_identity_args_match(
            cached.declarations.as_deref(),
            &cached.unused_params,
            rpc_args,
        ) {
            None
        } else {
            let Some(b) = compiled_arguments(
                cached.declarations.as_deref(),
                &cached.unused_params,
                rpc_args,
                pdef_trimmed,
                sql,
            )? else {
                return Ok(None);
            };
            Some(b)
        };
        let bindings = mapped_bindings.as_ref();
        let _clock = cached.uses_clock.then(|| self.hold_clock(true));

        // Release any active WAL read snapshot before writing.
        self.release_read_snapshot();

        let plan_ref = &entry.plan;
        let use_write_coordinator = plan_ref.allow_write_coordinator
            && plan_ref.shard_path.is_some()
            && self.instance.storage_config().group_commit_window_us > 0
            && (self.shared.metrics.active_connections.load(Ordering::Relaxed) > 1
                || &*plan_ref.filegroup != "PRIMARY")
            && !(plan_ref.tds_cur_cmd != 0x00C3
                && self.instance.snapshot_manager.has_snapshot_activity())
            && self.has_writer_settings();

        if use_write_coordinator {
            let plan = Arc::clone(plan_ref);
            let write_params = if plan.slots.len() <= 4 {
                let mut arr: [rusqlite::types::Value; 4] =
                    std::array::from_fn(|_| rusqlite::types::Value::Null);
                for (dst, slot) in arr.iter_mut().zip(plan.slots.iter()) {
                    *dst = match slot {
                        CompiledParamSlot::Literal(v) => v.clone(),
                        CompiledParamSlot::RpcVar {
                            param_pos,
                            sql_type,
                        } => {
                            let fv = bound_arg_value(bindings, rpc_args, *param_pos)?;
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
                            param_pos,
                            sql_type,
                        } => {
                            let fv = bound_arg_value(bindings, rpc_args, *param_pos)?;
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
                                    param_pos,
                                    sql_type,
                                } => {
                                    let fv = bound_arg_value(bindings, rpc_args, *param_pos)?;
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
                            Some(Arc::clone(&self.db_write_epoch)),
                        )?
                    }
                }
            } else {
                let handle = self.instance.write_coordinator.get_or_spawn_handle(
                    &self.current_db_cached,
                    &plan.filegroup,
                    plan.shard_path.clone().unwrap(),
                    self.instance.storage_config(),
                    Some(Arc::clone(&self.db_write_epoch)),
                )?;
                let _ = plan.shard_handle.set(handle.clone());
                handle.submit_async(Arc::clone(&plan.shard_sql), write_params)?
            };
            return Ok(Some(CompiledDmlOutcome::Pending {
                op,
                single_input: plan.single_input.clone(),
                cur_cmd: plan.tds_cur_cmd,
                identity_table: plan.identity_table.clone(),
                qs_entry: plan.qs_entry.clone(),
                started,
            }));
        }

        // Direct single-connection / in-memory compiled write path: zero-alloc cached sqlite3_stmt.
        let cur_stmt_gen = self.conn.fast_stmt_gen();
        let raw_stmt = if entry.stmt_gen == cur_stmt_gen && !entry.raw_stmt.is_null() {
            entry.raw_stmt
        } else {
            let (new_gen, s) = match self.conn.get_or_prepare_write(&entry.plan, cur_ver) {
                Ok(v) => v,
                // Only the general path can wait and repeat a statement.
                Err(e) if is_storage_lock(&e) => return Ok(None),
                Err(e) => return Err(self.map_sqlite_err(e)),
            };
            if let Err(e) = unsafe { pockettsql_catalog::writer::validate_bind_count(s, entry.plan.slots.len()) } {
                return Err(self.map_sqlite_err(e));
            }
            entry.stmt_gen = new_gen;
            entry.raw_stmt = s;
            s
        };

        let plan = &entry.plan;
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
                    param_pos,
                    sql_type,
                } => {
                    let fv = bound_arg_value(bindings, rpc_args, *param_pos)?;
                    if matches!(fv, FastRpcVal::Str(_) | FastRpcVal::VarChar(_) | FastRpcVal::Bin(_)) {
                        guard.1 = true;
                    }
                    bind_fast_rpc_param_raw(raw_stmt, bind_idx, fv, sql_type)?
                }
            };
            if rc != rusqlite::ffi::SQLITE_OK {
                guard.1 = true;
                let error = raw_sqlite_error(&self.conn, rc);
                drop(guard);
                return Err(self.map_sqlite_err(error));
            }
        }

        let budget = InlineBudget::start(&mut self.conn, plan.uses_clock);
        let rc = unsafe { pockettsql_catalog::writer::finish_write(raw_stmt) };
        if rc != rusqlite::ffi::SQLITE_DONE {
            let error = raw_sqlite_error(&self.conn, rc);
            drop(guard);
            // SQLite has undone the whole statement.
            if budget.spent() {
                plan.slow.store(true, Ordering::Relaxed);
                return Ok(None);
            }
            drop(budget);
            // The general path knows the target and names the foreign key.
            // It also keeps the identity value of the row that failed.
            if is_storage_lock(&error) || foreign_key_errors::is_foreign_key_failure(&error)
                || super::security_ddl::is_check_failure(&error) || plan.identity_table.is_some()
                || ((plan.tds_cur_cmd == 0x00C4 || plan.single_input.is_none()) && super::security_ddl::is_unique_failure(&error)) {
                return Ok(None);
            }
            let mut values = Vec::new();
            let input = if let Some(input) = &plan.single_input
                && error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
            {
                for slot in &plan.slots {
                    values.push(match slot {
                        CompiledParamSlot::Literal(v) => v.clone(),
                        CompiledParamSlot::RpcVar { param_pos, sql_type } => {
                            let value = bound_arg_value(bindings, rpc_args, *param_pos)?;
                            sql_value_to_sqlite_param(&fast_rpc_val_to_sql_value(value, sql_type)?)
                        }
                    });
                }
                Some((input.as_ref(), values.as_slice()))
            } else { None };
            let verb = std::mem::replace(&mut self.cold_mut().current_dml_verb, dml_verb(plan.tds_cur_cmd));
            let error = self.map_sqlite_err_inner(error, input);
            self.cold_mut().current_dml_verb = verb;
            return Err(self.statement_failure(&error, true).diagnostic(error));
        }
        let affected = unsafe { rusqlite::ffi::sqlite3_changes64(self.conn.handle()) }.max(0) as u64;
        let track_identity = plan.identity_table.is_some();
        let cur_cmd = plan.tds_cur_cmd;
        drop(guard);

        self.db_write_epoch.fetch_add(1, Ordering::Release);
        self.rowcount = affected as i32;
        if track_identity && affected > 0 {
            self.set_last_identity(self.conn.last_insert_rowid());
        } else if cur_cmd == 0x00C3 && !track_identity {
            self.clear_insert_identity();
        }
        if let Some(started_at) = started {
            let batch_count = self.pending_fast_queries + 1;
            self.pending_fast_queries = 0;
            let elapsed_us = started_at.elapsed().as_micros() as u64;
            self.shared
                .metrics
                .inc_queries_by_for_session(self.session_id, batch_count);
            if let Some(ref qs) = plan.qs_entry {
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
            self.shared
                .metrics
                .record_query_duration_for_session(self.session_id, elapsed_us);
        } else {
            self.pending_fast_queries += 1;
        }
        Ok(Some(CompiledDmlOutcome::Done {
            row_count: affected,
            cur_cmd,
        }))
    }

    /// Await a queued write before recovering diagnostics from its actual bindings.
    /// `None` when another session writes: only the general path can wait.
    pub async fn complete_compiled_dml(
        &mut self,
        outcome: CompiledDmlOutcome,
    ) -> Result<Option<(u64, u16)>, SqlError> {
        let result = self.finish_compiled_dml(outcome).await;
        match &result {
            Err(error) => self.record_statement_error(error),
            Ok(_) => self.last_error = 0,
        }
        result
    }

    async fn finish_compiled_dml(
        &mut self,
        outcome: CompiledDmlOutcome,
    ) -> Result<Option<(u64, u16)>, SqlError> {
        let (mut op, single_input, cur_cmd, identity_table, qs_entry, started) = match outcome {
            CompiledDmlOutcome::Done { row_count, cur_cmd } => return Ok(Some((row_count, cur_cmd))),
            CompiledDmlOutcome::Pending { op, single_input, cur_cmd, identity_table, qs_entry, started } =>
                (op, single_input, cur_cmd, identity_table, qs_entry, started),
        };
        let track_identity = identity_table.is_some();
        let res = (&mut op).await;
        // `WriteCoordinator` already updates `batches_committed`, `ops_committed`, and
        // `db_write_epoch` once per committed WAL batch (avoiding 64x cache-line RMWs here).
        release_shard_read_snapshots();
        match res {
            Ok(Ok((affected, lid))) => {
                self.rowcount = affected as i32;
                if track_identity && affected > 0 {
                    self.set_last_identity(lid);
                } else if cur_cmd == 0x00C3 && !track_identity {
                    self.clear_insert_identity();
                }
                if let Some(started_at) = started {
                    let batch_count = self.pending_fast_queries + 1;
                    self.pending_fast_queries = 0;
                    let elapsed_us = started_at.elapsed().as_micros() as u64;
                    self.shared
                        .metrics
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
                    self.shared
                        .metrics
                        .record_query_duration_for_session(self.session_id, elapsed_us);
                } else {
                    self.pending_fast_queries += 1;
                }
                Ok(Some((affected as u64, cur_cmd)))
            }
            Ok(Err(sqlite_err)) => {
                // I/O shards release their SQLite connection while awaiting
                // group commit. Diagnostics can require the catalog again.
                self.attach_shard_conn()?;
                self.release_read_snapshot();
                if is_storage_lock(&sqlite_err) || super::security_ddl::is_check_failure(&sqlite_err)
                    || ((cur_cmd == 0x00C4 || single_input.is_none()) && super::security_ddl::is_unique_failure(&sqlite_err))
                    // The general path counts the rows before the one that failed.
                    || (identity_table.is_some() && single_input.is_none()) {
                    return Ok(None);
                }
                let params = op.take_failed_params();
                let row = single_input.as_deref().zip(params.as_ref().map(|p| p.as_slice()));
                let verb = std::mem::replace(&mut self.cold_mut().current_dml_verb, dml_verb(cur_cmd));
                let error = self.map_sqlite_err_inner(sqlite_err, row);
                self.cold_mut().current_dml_verb = verb;
                if let Some(table) = identity_table && super::write_candidate::fails_on_a_row(&error) {
                    self.retain_failed_identity(&table, 1)?;
                }
                Err(self.statement_failure(&error, true).diagnostic(error))
            }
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
    tr.relations().into_iter().all(factor_is_compiled_cacheable)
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
        | TableFactor::Unpivot { .. }
        | TableFactor::Nested(_) => false,
    }
}

impl CachedVarDecl {
    pub(super) fn missing_argument(&self, definition: &str, sql: &str) -> SqlError {
        let name = self.orig_name.trim_start_matches('@');
        SqlError::new(8178, 16, 1, format!(
            "The parameterized query '({definition}){sql}' expects the parameter '@{name}', which was not supplied."
        ))
    }
}

// Bound slots perform conversion when executed. Declarations without a
// physical slot must still be converted on every hit, before any write.
fn unused_parameters(declarations: Option<&[CachedVarDecl]>, slots: &[CompiledParamSlot]) -> Box<[usize]> {
    let mut used = vec![false; declarations.unwrap_or_default().len()];
    for slot in slots {
        if let CompiledParamSlot::RpcVar { param_pos, .. } = slot {
            used[*param_pos] = true;
        }
    }
    used.iter().enumerate().filter_map(|(i, present)| (!present).then_some(i)).collect()
}

impl super::rpc_arguments::Bindings {
    #[inline]
    fn value<'a>(&self, args: &[(&str, FastRpcVal<'a>)], index: usize) -> Result<FastRpcVal<'a>, SqlError> {
        self.position(index).and_then(|pos| args.get(pos)).map(|arg| arg.1)
            .ok_or_else(|| SqlError::internal("Missing compiled RPC binding."))
    }
}

fn compiled_arguments(
    declarations: Option<&[CachedVarDecl]>, unused: &[usize], args: &[(&str, FastRpcVal<'_>)],
    definition: &str, sql: &str,
) -> Result<Option<super::rpc_arguments::Bindings>, SqlError> {
    let declarations = declarations.unwrap_or_default();
    let bindings = super::rpc_arguments::bind(
        "", declarations, |d| &d.name_lower, args, |arg| arg.0,
        |d| d.default_init.is_none().then(|| d.missing_argument(definition, sql)),
    )?;
    if args.len() != declarations.len() {
        for (i, decl) in declarations.iter().enumerate() {
            if bindings.position(i).is_none() {
                if decl.default_init.is_some() {
                    return Ok(None);
                }
                return Err(decl.missing_argument(definition, sql));
            }
        }
    }
    for &index in unused {
        fast_rpc_val_to_sql_value(bindings.value(args, index)?, &declarations[index].sql_type)?;
    }
    Ok(Some(bindings))
}

pub(super) fn fast_rpc_val_to_sql_value(fv: FastRpcVal<'_>, target: &SqlType) -> Result<SqlValue, SqlError> {
    convert_fast_parameter(fv, target, 1)
}

fn convert_fast_parameter(fv: FastRpcVal<'_>, target: &SqlType, state: u8) -> Result<SqlValue, SqlError> {
    let raw = match fv {
        FastRpcVal::Null => return Ok(SqlValue::Null),
        FastRpcVal::Bit(b) => SqlValue::Bit(b),
        FastRpcVal::TinyInt(v) => SqlValue::TinyInt(v),
        FastRpcVal::SmallInt(v) => SqlValue::SmallInt(v),
        FastRpcVal::BigInt(v) => SqlValue::BigInt(v),
        FastRpcVal::Real(v) => SqlValue::Real(v),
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
        FastRpcVal::Str(s) | FastRpcVal::VarChar(s) => SqlValue::String(s.to_string()),
        FastRpcVal::Bin(b) => SqlValue::Binary(b.to_vec()),
    };
    let source = match fv {
        FastRpcVal::VarChar(_) => SqlType::VarChar(None),
        _ => raw.default_type(),
    };
    super::rpc_arguments::convert_parameter(raw, &source, target, state)
}

#[inline]
pub(super) fn bind_raw_text(
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
    bind_idx: std::ffi::c_int,
    s: &str,
    transient: bool,
) -> std::ffi::c_int {
    let bytes = s.as_bytes();
    let len = bytes.len() as u64;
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
            rusqlite::ffi::sqlite3_bind_text64(
                stmt,
                bind_idx,
                bytes.as_ptr().cast::<std::ffi::c_char>(),
                len,
                if transient {
                    rusqlite::ffi::SQLITE_TRANSIENT()
                } else {
                    rusqlite::ffi::SQLITE_STATIC()
                },
                rusqlite::ffi::SQLITE_UTF8 as u8,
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
    let len = b.len() as u64;
    unsafe {
        if len == 0 {
            rusqlite::ffi::sqlite3_bind_zeroblob(stmt, bind_idx, 0)
        } else {
            rusqlite::ffi::sqlite3_bind_blob64(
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

#[inline(always)]
pub(super) fn bind_fast_rpc_param_raw(
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
    bind_idx: std::ffi::c_int,
    fv: FastRpcVal<'_>,
    sql_type: &SqlType,
) -> Result<std::ffi::c_int, SqlError> {
    // Both callers arm FastStmtGuard before binding borrowed storage.
    // Only borrow prefixes also selected by typed assignment.
    match fv {
        FastRpcVal::Null => return Ok(unsafe { rusqlite::ffi::sqlite3_bind_null(stmt, bind_idx) }),
        FastRpcVal::Int(i) | FastRpcVal::BigInt(i) if sql_type.accepts_integer_storage(i) => {
            return Ok(unsafe { rusqlite::ffi::sqlite3_bind_int64(stmt, bind_idx, i) });
        }
        FastRpcVal::Str(s) | FastRpcVal::VarChar(s) => {
            if let std::borrow::Cow::Borrowed(s) = sql_type.held_text(s)
                && let Some(prefix) = sql_type.variable_text_prefix(s)
            {
                return Ok(bind_raw_text(stmt, bind_idx, prefix, false));
            }
        }
        FastRpcVal::Bin(b) => {
            if let Some(prefix) = sql_type.variable_binary_prefix(b) {
                return Ok(bind_raw_blob(stmt, bind_idx, prefix, false));
            }
        }
        _ => {}
    }
    bind_fast_rpc_param_slow(stmt, bind_idx, fv, sql_type)
}

#[cold]
#[inline(never)]
fn bind_fast_rpc_param_slow(
    stmt: *mut rusqlite::ffi::sqlite3_stmt,
    bind_idx: std::ffi::c_int,
    fv: FastRpcVal<'_>,
    sql_type: &SqlType,
) -> Result<std::ffi::c_int, SqlError> {
    use rusqlite::types::Value;
    let converted = fast_rpc_val_to_sql_value(fv, sql_type)?;
    let value = sql_value_to_sqlite_param(&converted);
    // Converted buffers are temporary. SQLite must own a copy after this call.
    Ok(match &value {
        Value::Text(t) => bind_raw_text(stmt, bind_idx, t, true),
        Value::Blob(b) => bind_raw_blob(stmt, bind_idx, b, true),
        _ => bind_raw_sqlite_value(stmt, bind_idx, &value),
    })
}

#[inline]
fn numeric_cell(val: rusqlite::types::ValueRef<'_>, expected: &SqlType) -> Result<FastCellRef<'static>, SqlError> {
    use pockettsql_binder::lower::decode_numeric;
    Ok(match decode_numeric(val, expected)? {
        SqlValue::Null => FastCellRef::Null,
        SqlValue::Bit(v) => FastCellRef::Bit(v),
        SqlValue::TinyInt(v) => FastCellRef::Int(i64::from(v)),
        SqlValue::SmallInt(v) => FastCellRef::Int(i64::from(v)),
        SqlValue::Int(v) => FastCellRef::Int(i64::from(v)),
        SqlValue::BigInt(v) => FastCellRef::Int(v),
        SqlValue::Float(v) => FastCellRef::Float(v),
        SqlValue::Real(v) => FastCellRef::Float(f64::from(v)),
        SqlValue::Decimal(d) => FastCellRef::Decimal(d),
        v => FastCellRef::Owned(v),
    })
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
        FastColKind::Int32 if col_ty == ffi::SQLITE_INTEGER => {
            let i = unsafe { ffi::sqlite3_column_int64(raw_stmt, col_idx) };
            if (i as i32 as i64) == i {
                Ok(FastCellRef::Int(i))
            } else {
                numeric_cell(rusqlite::types::ValueRef::Integer(i), expected)
            }
        }
        FastColKind::Int64 if col_ty == ffi::SQLITE_INTEGER => {
            Ok(FastCellRef::Int(unsafe { ffi::sqlite3_column_int64(raw_stmt, col_idx) }))
        }
        FastColKind::Int if col_ty == ffi::SQLITE_INTEGER => {
            let i = unsafe { ffi::sqlite3_column_int64(raw_stmt, col_idx) };
            if expected.accepts_integer_storage(i) {
                Ok(FastCellRef::Int(i))
            } else {
                numeric_cell(rusqlite::types::ValueRef::Integer(i), expected)
            }
        }
        FastColKind::Text if col_ty == ffi::SQLITE_TEXT => {
            let ptr = unsafe { ffi::sqlite3_column_text(raw_stmt, col_idx) };
            let len = unsafe { ffi::sqlite3_column_bytes(raw_stmt, col_idx) }.max(0) as usize;
            if ptr.is_null() || len == 0 {
                Ok(FastCellRef::Str(""))
            } else {
                let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
                Ok(FastCellRef::Str(storage_text(slice, expected)?))
            }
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
        ty if ty.is_numeric() || *ty == SqlType::Null => numeric_cell(val, ty),
        SqlType::UniqueIdentifier => match val {
            ValueRef::Blob(b) if b.len() == 16 => {
                let arr: [u8; 16] = b.try_into().unwrap();
                Ok(FastCellRef::Guid(arr))
            }
            ValueRef::Text(t) => {
                let s = storage_text(t, expected)?;
                Ok(FastCellRef::Guid(pockettsql_types::parse_guid_str(s)?))
            }
            _ => Err(SqlError::conversion_failed("value", "uniqueidentifier")),
        },
        SqlType::Char(_)
        | SqlType::VarChar(_)
        | SqlType::NChar(_)
        | SqlType::NVarChar(_) => match val {
            ValueRef::Text(t) => Ok(FastCellRef::Str(storage_text(t, expected)?)),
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
                && let Some(dt) = pockettsql_catalog::parse_datetime_any(storage_text(t, expected)?)
            {
                return Ok(FastCellRef::Date(dt.date()));
            }
            Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?))
        }
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => {
            if let ValueRef::Text(t) = val
                && let Some(dt) = pockettsql_catalog::parse_datetime_any(storage_text(t, expected)?)
            {
                return Ok(FastCellRef::DateTime2(dt));
            }
            Ok(FastCellRef::Owned(sqlite_value_to_sql_value(val, expected)?))
        }
        SqlType::DateTimeOffset(_) => {
            if let ValueRef::Text(t) = val
                && let Some((dt, offset_minutes)) = pockettsql_catalog::tz::parse_datetimeoffset_any(storage_text(t, expected)?)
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
        "LANGID" => Some((SqlType::SmallInt, SqlValue::SmallInt(pockettsql_types::language::Language::current().id))),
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

    // The procedure refuses a text that is not Unicode.
    if !matches!(b.get(i), Some(b'N' | b'n')) {
        return None;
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

    if !matches!(b.get(i), Some(b'N' | b'n')) {
        return None;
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
            let unicode = matches!(b[i], b'N' | b'n');
            i = next_i;
            if unicode { FastRpcVal::Str(s) } else { FastRpcVal::VarChar(s) }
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
            let v: i32 = sql[num_start..i].parse().ok()?;
            FastRpcVal::Int(i64::from(v))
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

/// Whether the value at `i` is compared with another constant, as in `1 = 1`. The server knows
/// the result before it reads a row, so the statement must keep its literals.
fn compares_constants(b: &[u8], i: usize) -> bool {
    let left = b[..i].trim_ascii_end();
    let end = left.iter().rposition(|c| !matches!(c, b'=' | b'<' | b'>' | b'!')).map_or(0, |at| at + 1);
    let left = left[..end].trim_ascii_end();
    match left.last() {
        Some(b'\'') => true,
        // The value of a function or a query matters only next to another condition.
        Some(b')') => b.windows(2).any(|word| word.eq_ignore_ascii_case(b"or")),
        Some(c) if c.is_ascii_digit() => {
            let start = left.iter().rposition(|c| !(c.is_ascii_digit() || *c == b'.')).map_or(0, |at| at + 1);
            !left[..start].last().is_some_and(|c| is_ident_byte(*c) || matches!(c, b']' | b'"'))
        }
        _ => false,
    }
}

// A literal longer than NVARCHAR(4000) has MAX semantics. Never send
// it through a bounded assignment on the way to a comparison or a write.
// UTF-8 byte length is an upper bound on the number of UTF-16 units.
fn simple_text_type(text: &str) -> &'static str {
    if text.len() <= 4000 || text.encode_utf16().take(4001).count() <= 4000 {
        " NVARCHAR(4000)"
    } else {
        " NVARCHAR(MAX)"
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
            if after_cmp && compares_constants(b, i) {
                return 0;
            }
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
                        // Larger integer constants need exact numeric precision from the binder.
                        && let Ok(v) = sql[lit_start..j].parse::<i32>()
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
                        norm_pdef.push_str(" INT");
                        out_args[count] = (pname, FastRpcVal::Int(i64::from(v)));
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
                    norm_pdef.push_str(simple_text_type(inner));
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

fn dml_verb(tds_cur_cmd: u16) -> &'static str {
    match tds_cur_cmd {
        0x00C4 => "UPDATE",
        0x00C5 => "DELETE",
        _ => "INSERT",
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

        if in_where && in_target_zone && expect_lit && compares_constants(b, i) {
            return 0;
        }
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
                    // Larger integer constants need exact numeric precision from the binder.
                    && let Ok(v) = sql[lit_start..j].parse::<i32>()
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
                    norm_pdef.push_str(" INT");
                    out_args[count] = (pname, FastRpcVal::Int(i64::from(v)));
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
                if c == b'\'' {
                    norm_pdef.push_str(if inner.len() <= 8000 { " VARCHAR(8000)" } else { " VARCHAR(MAX)" });
                    out_args[count] = (pname, FastRpcVal::VarChar(inner));
                } else {
                    norm_pdef.push_str(simple_text_type(inner));
                    out_args[count] = (pname, FastRpcVal::Str(inner));
                }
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

fn select_is_parallel_group_by_candidate(sel: &SelectStmt) -> bool {
    if !sel.ctes.is_empty()
        || !sel.order_by.is_empty()
        || sel.offset.is_some()
        || sel.fetch.is_some()
        || sel.for_json.is_some()
        || sel.for_xml.is_some()
    {
        return false;
    }
    let SetExpr::Query(q) = &sel.body else {
        return false;
    };
    if q.distinct
        || q.top.is_some()
        || q.into.is_some()
        || q.having.is_some()
        || q.where_clause.is_some()
        || q.group_by_sets.is_some()
        || q.from.len() != 1
        || !q.from[0].joins.is_empty()
        || !matches!(q.from[0].factor, TableFactor::Table { .. })
    {
        return false;
    }
    let mut agg_count = 0usize;
    for item in &q.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return false;
        };
        match expr {
            Expr::FunctionCall {
                name,
                args,
                distinct,
                over,
                within_group,
                ..
            } if !*distinct && over.is_none() && within_group.is_none() && args.len() <= 1 => {
                let fname = name.table_name();
                if fname.eq_ignore_ascii_case("COUNT")
                    || fname.eq_ignore_ascii_case("COUNT_BIG")
                    || fname.eq_ignore_ascii_case("SUM")
                    || fname.eq_ignore_ascii_case("MIN")
                    || fname.eq_ignore_ascii_case("MAX")
                {
                    agg_count += 1;
                } else {
                    return false;
                }
            }
            _ => {
                if q.group_by.is_empty() || !q.group_by.iter().any(|g| g == expr) {
                    return false;
                }
            }
        }
    }
    agg_count > 0
}

fn extract_simple_col_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Ident(s) | Expr::QuotedIdent(s) => Some(s.as_str()),
        Expr::CompoundIdent(parts) if parts.len() == 2 => Some(parts[1].as_str()),
        Expr::Cast {
            expr,
            sql_type,
            is_try: false,
        } if *sql_type == SqlType::BigInt => extract_simple_col_name(expr),
        _ => None,
    }
}

fn build_parallel_raw_int_scan(
    q: &pockettsql_parser::QuerySpec,
    table_ident: &str,
    ops: &[crate::engine::ParallelAggOp],
    bound_columns: &[ColumnMeta],
) -> Option<crate::engine::ParallelRawIntScan> {
    use crate::engine::{ParallelAggOp, ParallelRawIntScan};
    use pockettsql_parser::FunctionArg;

    if q.group_by.len() > 1 || ops.len() > 8 || ops.len() != bound_columns.len() {
        return None;
    }
    if !bound_columns
        .iter()
        .all(|c| c.sql_type.is_integer() || matches!(c.sql_type, SqlType::Bit))
    {
        return None;
    }

    let mut scan_cols: Vec<String> = Vec::new();
    let mut intern_col = |name: &str| -> usize {
        if let Some(pos) = scan_cols.iter().position(|c| c.same_name(name)) {
            pos
        } else {
            let pos = scan_cols.len();
            scan_cols.push(name.to_string());
            pos
        }
    };

    let key_scan_col = if q.group_by.len() == 1 {
        let col = extract_simple_col_name(&q.group_by[0])?;
        Some(intern_col(col))
    } else {
        None
    };

    let mut out_specs: Vec<(ParallelAggOp, Option<usize>)> = Vec::with_capacity(ops.len());
    for (item, &op) in q.projection.iter().zip(ops.iter()) {
        let SelectItem::Expr { expr, .. } = item else {
            return None;
        };
        match op {
            ParallelAggOp::GroupKey => {
                out_specs.push((ParallelAggOp::GroupKey, key_scan_col));
            }
            ParallelAggOp::Count => {
                let Expr::FunctionCall { args, .. } = expr else {
                    return None;
                };
                match args.first() {
                    None
                    | Some(FunctionArg::Star)
                    | Some(FunctionArg::Expr(Expr::Int(_))) => {
                        out_specs.push((ParallelAggOp::Count, None));
                    }
                    Some(FunctionArg::Expr(arg_e)) => {
                        let col = extract_simple_col_name(arg_e)?;
                        out_specs.push((ParallelAggOp::Count, Some(intern_col(col))));
                    }
                }
            }
            ParallelAggOp::Sum | ParallelAggOp::Min | ParallelAggOp::Max => {
                let Expr::FunctionCall { args, .. } = expr else {
                    return None;
                };
                let Some(FunctionArg::Expr(arg_e)) = args.first() else {
                    return None;
                };
                let col = extract_simple_col_name(arg_e)?;
                out_specs.push((op, Some(intern_col(col))));
            }
        }
    }

    let arg_list = scan_cols
        .iter()
        .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");
    let scan_sql = format!(
        "SELECT __pql_raw_agg({arg_list}) FROM {table_ident} WHERE rowid >= ?1 AND rowid <= ?2"
    );
    let scan_cols_boxed: Box<[Box<str>]> = scan_cols
        .into_iter()
        .map(|s| Box::from(s.as_str()))
        .collect();
    Some(ParallelRawIntScan {
        scan_sql: Box::from(scan_sql),
        scan_cols: scan_cols_boxed,
        key_scan_col,
        out_specs: out_specs.into_boxed_slice(),
    })
}

fn build_parallel_group_by_plan(
    conn: &rusqlite::Connection,
    sel: &SelectStmt,
    bound_sql: &str,
    bound_columns: &[ColumnMeta],
    params_empty: bool,
) -> Option<Box<crate::engine::ParallelGroupByPlan>> {
    use crate::engine::{ParallelAggOp, ParallelGroupByPlan};

    if !params_empty
        || !sel.ctes.is_empty()
        || !sel.order_by.is_empty()
        || sel.offset.is_some()
        || sel.fetch.is_some()
        || sel.for_json.is_some()
        || sel.for_xml.is_some()
    {
        return None;
    }
    let SetExpr::Query(q) = &sel.body else {
        return None;
    };
    if q.distinct
        || q.top.is_some()
        || q.into.is_some()
        || q.having.is_some()
        || q.where_clause.is_some()
        || q.group_by_sets.is_some()
        || q.from.len() != 1
    {
        return None;
    }
    let from = &q.from[0];
    if !from.joins.is_empty() {
        return None;
    }
    if !matches!(from.factor, TableFactor::Table { .. }) {
        return None;
    }

    let mut ops = Vec::with_capacity(q.projection.len());
    let mut agg_count = 0usize;
    for item in &q.projection {
        let SelectItem::Expr { expr, .. } = item else {
            return None;
        };
        match expr {
            Expr::FunctionCall {
                name,
                args,
                distinct,
                over,
                within_group,
                ..
            } if !*distinct
                && over.is_none()
                && within_group.is_none()
                && args.len() <= 1 =>
            {
                let fname = name.table_name();
                if fname.eq_ignore_ascii_case("COUNT") || fname.eq_ignore_ascii_case("COUNT_BIG") {
                    ops.push(ParallelAggOp::Count);
                    agg_count += 1;
                } else if fname.eq_ignore_ascii_case("SUM") {
                    ops.push(ParallelAggOp::Sum);
                    agg_count += 1;
                } else if fname.eq_ignore_ascii_case("MIN") {
                    ops.push(ParallelAggOp::Min);
                    agg_count += 1;
                } else if fname.eq_ignore_ascii_case("MAX") {
                    ops.push(ParallelAggOp::Max);
                    agg_count += 1;
                } else {
                    return None;
                }
            }
            _ => {
                if !q.group_by.is_empty() && q.group_by.iter().any(|g| g == expr) {
                    ops.push(ParallelAggOp::GroupKey);
                } else {
                    return None;
                }
            }
        }
    }
    // Worker merge uses exact integer equality and needs every grouping key.
    // Text collation, decimal representation and hidden keys require the regular plan.
    if agg_count == 0
        || ops.len() != bound_columns.len()
        || bound_columns.iter().any(|c| !c.sql_type.is_integer())
        || q.group_by.iter().any(|key| !q.projection.iter().any(|item|
            matches!(item, SelectItem::Expr { expr, .. } if expr == key)))
    {
        return None;
    }

    // Extract the bound physical table identifier after ` FROM ` (allow optional `"main".`
    // prefix; reject attached DBs or temp tables).
    let from_pos = bound_sql.find(" FROM ")?;
    let mut after_from = &bound_sql[from_pos + 6..];
    if let Some(rest) = after_from.strip_prefix("\"main\".") {
        after_from = rest;
    }
    if !after_from.starts_with('"') {
        return None;
    }
    let end_quote = after_from[1..].find('"')? + 2;
    let table_ident = &after_from[..end_quote];
    if table_ident.contains("__temp_")
        || table_ident.contains("__tmp_")
        || table_ident.contains('#')
        || table_ident.contains("__db_")
        || after_from[end_quote..].starts_with('.')
    {
        return None;
    }

    // The worker partition predicates and bounds use the physical rowid.
    // A user-defined rowid can contain duplicates, NULLs or non-integers.
    let TableFactor::Table { name, .. } = &from.factor else { return None; };
    let meta = find_table(conn, name.schema_name().unwrap_or("dbo"), name.table_name()).ok()??;
    if meta.storage_rowid().ok()? != "rowid" || sqlite_ident(&meta.physical_name) != table_ident {
        return None;
    }
    // Reordering signed sums can hide an overflowing prefix. Only split
    // widened inputs whose worst-case total fits even without cancellation.
    for ((item, op), out) in q.projection.iter().zip(&ops).zip(bound_columns) {
        if !matches!(op, ParallelAggOp::Sum) { continue; }
        let SelectItem::Expr { expr: Expr::FunctionCall { args, .. }, .. } = item else { return None };
        let [pockettsql_parser::FunctionArg::Expr(arg)] = args.as_slice() else { return None };
        let column = extract_simple_col_name(arg)?;
        let input = meta.columns.iter().find(|c| c.name.same_name(column))?;
        if out.sql_type != SqlType::BigInt || !matches!(input.sql_type,
            SqlType::TinyInt | SqlType::SmallInt | SqlType::Int) {
            return None;
        }
    }
    let has_group_by = !q.group_by.is_empty();
    let partial_sql = if has_group_by {
        let gb_pos = bound_sql.find(" GROUP BY ")?;
        format!(
            "{} WHERE rowid >= ?1 AND rowid <= ?2{}",
            &bound_sql[..gb_pos],
            &bound_sql[gb_pos..]
        )
    } else {
        format!("{bound_sql} WHERE rowid >= ?1 AND rowid <= ?2")
    };

    let raw_int_scan = build_parallel_raw_int_scan(q, table_ident, &ops, bound_columns);

    Some(Box::new(ParallelGroupByPlan {
        table_ident: Box::from(table_ident),
        partial_sql: Box::from(partial_sql),
        ops: ops.into_boxed_slice(),
        has_group_by,
        raw_int_scan,
    }))
}

#[derive(Clone, Copy)]
pub(super) struct RawIntAcc {
    pub(super) val: i64,
    pub(super) has_val: bool,
    pub(super) null_seen: bool,
}

impl RawIntAcc {
    #[inline]
    fn empty(op: crate::engine::ParallelAggOp) -> Self {
        match op {
            crate::engine::ParallelAggOp::Count => Self {
                val: 0,
                has_val: true,
                null_seen: false,
            },
            crate::engine::ParallelAggOp::Sum => Self {
                val: 0,
                has_val: false,
                null_seen: false,
            },
            crate::engine::ParallelAggOp::Min => Self {
                val: i64::MAX,
                has_val: false,
                null_seen: false,
            },
            crate::engine::ParallelAggOp::Max => Self {
                val: i64::MIN,
                has_val: false,
                null_seen: false,
            },
            crate::engine::ParallelAggOp::GroupKey => Self {
                val: 0,
                has_val: false,
                null_seen: false,
            },
        }
    }

    #[inline]
    fn merge(&mut self, op: crate::engine::ParallelAggOp, other: Self) -> Option<()> {
        self.null_seen |= other.null_seen;
        if !other.has_val {
            return Some(());
        }
        match op {
            crate::engine::ParallelAggOp::Count | crate::engine::ParallelAggOp::Sum => {
                self.val = self.val.checked_add(other.val)?;
                self.has_val = true;
            }
            crate::engine::ParallelAggOp::Min => {
                if !self.has_val || other.val < self.val {
                    self.val = other.val;
                    self.has_val = true;
                }
            }
            crate::engine::ParallelAggOp::Max => {
                if !self.has_val || other.val > self.val {
                    self.val = other.val;
                    self.has_val = true;
                }
            }
            crate::engine::ParallelAggOp::GroupKey => {}
        }
        Some(())
    }
}

pub(super) fn empty_raw_accs(
    out_specs: &[(crate::engine::ParallelAggOp, Option<usize>)],
) -> [RawIntAcc; 8] {
    let mut accs = [RawIntAcc {
        val: 0,
        has_val: false,
        null_seen: false,
    }; 8];
    for (i, &(op, _)) in out_specs.iter().enumerate() {
        accs[i] = RawIntAcc::empty(op);
    }
    accs
}

struct WorkerRawAggState {
    key_col: Option<usize>,
    out_specs: [(crate::engine::ParallelAggOp, Option<usize>); 8],
    n_out: usize,
    small: Vec<(Option<i64>, [RawIntAcc; 8])>,
    big: Option<HashMap<Option<i64>, [RawIntAcc; 8]>>,
    ungrouped: [RawIntAcc; 8],
    had_any_row: bool,
    aborted: bool,
}

unsafe extern "C" fn pql_raw_agg_step(
    ctx: *mut rusqlite::ffi::sqlite3_context,
    argc: std::ffi::c_int,
    argv: *mut *mut rusqlite::ffi::sqlite3_value,
) {
    use crate::engine::ParallelAggOp;
    use rusqlite::ffi;

    unsafe {
        let st = &mut *(ffi::sqlite3_user_data(ctx) as *mut WorkerRawAggState);
        if st.aborted {
            return;
        }
        st.had_any_row = true;
        let argc_u = argc as usize;

        let accs: &mut [RawIntAcc; 8] = if let Some(kc) = st.key_col {
            if kc >= argc_u {
                st.aborted = true;
                return;
            }
            let kv = *argv.add(kc);
            let kty = ffi::sqlite3_value_type(kv);
            let key = if kty == ffi::SQLITE_INTEGER {
                Some(ffi::sqlite3_value_int64(kv))
            } else if kty == ffi::SQLITE_NULL {
                None
            } else {
                st.aborted = true;
                return;
            };
            if let Some(ref mut map) = st.big {
                map.entry(key)
                    .or_insert_with(|| empty_raw_accs(&st.out_specs[..st.n_out]))
            } else if let Some(pos) = st.small.iter().position(|(k, _)| *k == key) {
                &mut st.small[pos].1
            } else if st.small.len() < 32 {
                st.small
                    .push((key, empty_raw_accs(&st.out_specs[..st.n_out])));
                let idx = st.small.len() - 1;
                &mut st.small[idx].1
            } else {
                let mut map: HashMap<Option<i64>, [RawIntAcc; 8]> = HashMap::with_capacity(64);
                for (k, v) in st.small.drain(..) {
                    map.insert(k, v);
                }
                st.big = Some(map);
                st.big
                    .as_mut()
                    .unwrap()
                    .entry(key)
                    .or_insert_with(|| empty_raw_accs(&st.out_specs[..st.n_out]))
            }
        } else {
            &mut st.ungrouped
        };

        for (acc, &(op, col_opt)) in accs.iter_mut().zip(st.out_specs.iter()).take(st.n_out) {
            match op {
                ParallelAggOp::GroupKey => {}
                ParallelAggOp::Count => match col_opt {
                    None => {
                        acc.val += 1;
                    }
                    Some(ci) => {
                        if ci >= argc_u {
                            st.aborted = true;
                            return;
                        }
                        if ffi::sqlite3_value_type(*argv.add(ci)) != ffi::SQLITE_NULL {
                            acc.val += 1;
                        } else {
                            acc.null_seen = true;
                        }
                    }
                },
                ParallelAggOp::Sum => {
                    let ci = col_opt.unwrap();
                    if ci >= argc_u {
                        st.aborted = true;
                        return;
                    }
                    let val = *argv.add(ci);
                    let ty = ffi::sqlite3_value_type(val);
                    if ty == ffi::SQLITE_INTEGER {
                        let Some(sum) = acc.val.checked_add(ffi::sqlite3_value_int64(val)) else {
                            st.aborted = true;
                            return;
                        };
                        acc.val = sum;
                        acc.has_val = true;
                    } else if ty != ffi::SQLITE_NULL {
                        st.aborted = true;
                        return;
                    } else {
                        acc.null_seen = true;
                    }
                }
                ParallelAggOp::Min => {
                    let ci = col_opt.unwrap();
                    if ci >= argc_u {
                        st.aborted = true;
                        return;
                    }
                    let val = *argv.add(ci);
                    let ty = ffi::sqlite3_value_type(val);
                    if ty == ffi::SQLITE_INTEGER {
                        let v = ffi::sqlite3_value_int64(val);
                        if !acc.has_val || v < acc.val {
                            acc.val = v;
                            acc.has_val = true;
                        }
                    } else if ty != ffi::SQLITE_NULL {
                        st.aborted = true;
                        return;
                    } else {
                        acc.null_seen = true;
                    }
                }
                ParallelAggOp::Max => {
                    let ci = col_opt.unwrap();
                    if ci >= argc_u {
                        st.aborted = true;
                        return;
                    }
                    let val = *argv.add(ci);
                    let ty = ffi::sqlite3_value_type(val);
                    if ty == ffi::SQLITE_INTEGER {
                        let v = ffi::sqlite3_value_int64(val);
                        if !acc.has_val || v > acc.val {
                            acc.val = v;
                            acc.has_val = true;
                        }
                    } else if ty != ffi::SQLITE_NULL {
                        st.aborted = true;
                        return;
                    } else {
                        acc.null_seen = true;
                    }
                }
            }
        }
    }
}

unsafe extern "C" fn pql_raw_agg_final(ctx: *mut rusqlite::ffi::sqlite3_context) {
    unsafe {
        rusqlite::ffi::sqlite3_result_null(ctx);
    }
}

#[allow(clippy::too_many_arguments)]
fn try_exec_parallel_raw_int_scan<S: CompiledRowSink>(
    plan: &CompiledSelectPlan,
    par: &crate::engine::ParallelGroupByPlan,
    raw: &crate::engine::ParallelRawIntScan,
    mut work_conns: Vec<(rusqlite::Connection, bool)>,
    ro_pool: &crate::engine::ParallelRoConnPool,
    db_path: &std::path::Path,
    range: (i64, i64),
    client_ce: bool,
    sink: &mut S,
    nulls: &std::sync::atomic::AtomicBool,
) -> Option<u64> {
    use crate::engine::ParallelAggOp;
    use rusqlite::ffi;

    let (min_id, max_id) = range;
    let workers = work_conns.len();
    let scan_sql = &*raw.scan_sql;
    let key_col = raw.key_scan_col;
    let out_specs = &*raw.out_specs;
    let n_out = out_specs.len();
    let mut specs_arr = [(ParallelAggOp::GroupKey, None); 8];
    specs_arr[..n_out].copy_from_slice(out_specs);
    // Dynamic work-stealing chunk size: eliminates stragglers on heterogeneous cores
    // (e.g. P+E cores) and cloud vCPU preemption while keeping per-chunk bind overhead < 0.05%.
    const CHUNK_ROWS: i64 = 32_768;
    let next_rowid = std::sync::atomic::AtomicI64::new(min_id);

    type WorkerGroups = Vec<(Option<i64>, [RawIntAcc; 8])>;
    type RawWorkerOut = (rusqlite::Connection, bool, Option<WorkerGroups>);

    let worker_results: Vec<RawWorkerOut> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for (conn, has_ext) in work_conns.drain(..) {
            let next_ref = &next_rowid;
            handles.push(s.spawn(move || {
                let res = (|| -> Option<WorkerGroups> {
                    struct OwnedStmt(*mut ffi::sqlite3_stmt);
                    impl Drop for OwnedStmt {
                        fn drop(&mut self) {
                            if !self.0.is_null() {
                                unsafe {
                                    ffi::sqlite3_finalize(self.0);
                                }
                            }
                        }
                    }
                    struct UnregisterFn(*mut ffi::sqlite3);
                    impl Drop for UnregisterFn {
                        fn drop(&mut self) {
                            unsafe {
                                ffi::sqlite3_create_function_v2(
                                    self.0,
                                    c"__pql_raw_agg".as_ptr(),
                                    -1,
                                    ffi::SQLITE_UTF8 | ffi::SQLITE_DETERMINISTIC,
                                    std::ptr::null_mut(),
                                    None,
                                    None,
                                    None,
                                    None,
                                );
                            }
                        }
                    }

                    let mut state = Box::new(WorkerRawAggState {
                        key_col,
                        out_specs: specs_arr,
                        n_out,
                        small: Vec::with_capacity(16),
                        big: None,
                        ungrouped: empty_raw_accs(&specs_arr[..n_out]),
                        had_any_row: false,
                        aborted: false,
                    });

                    let db_handle = unsafe { conn.handle() };
                    let reg_rc = unsafe {
                        ffi::sqlite3_create_function_v2(
                            db_handle,
                            c"__pql_raw_agg".as_ptr(),
                            -1,
                            ffi::SQLITE_UTF8 | ffi::SQLITE_DETERMINISTIC,
                            (&mut *state as *mut WorkerRawAggState).cast::<std::ffi::c_void>(),
                            None,
                            Some(pql_raw_agg_step),
                            Some(pql_raw_agg_final),
                            None,
                        )
                    };
                    if reg_rc != ffi::SQLITE_OK {
                        return None;
                    }
                    // Drop order: `_stmt_guard` drops first, then `_unreg`, then `state`.
                    let _unreg = UnregisterFn(db_handle);

                    let mut raw_stmt: *mut ffi::sqlite3_stmt = std::ptr::null_mut();
                    let prep_rc = unsafe {
                        ffi::sqlite3_prepare_v2(
                            db_handle,
                            scan_sql.as_ptr().cast::<std::ffi::c_char>(),
                            scan_sql.len() as std::ffi::c_int,
                            &mut raw_stmt,
                            std::ptr::null_mut(),
                        )
                    };
                    if prep_rc != ffi::SQLITE_OK || raw_stmt.is_null() {
                        return None;
                    }
                    let _stmt_guard = OwnedStmt(raw_stmt);

                    loop {
                        let lo = next_ref.fetch_add(CHUNK_ROWS, Ordering::Relaxed);
                        if lo > max_id {
                            break;
                        }
                        let hi = lo.saturating_add(CHUNK_ROWS - 1).min(max_id);
                        unsafe {
                            ffi::sqlite3_reset(raw_stmt);
                            if ffi::sqlite3_bind_int64(raw_stmt, 1, lo) != ffi::SQLITE_OK
                                || ffi::sqlite3_bind_int64(raw_stmt, 2, hi) != ffi::SQLITE_OK
                            {
                                return None;
                            }
                            // Single `sqlite3_step` stays inside SQLite's tight C VDBE loop for all
                            // 32,768 rows in this chunk without exiting per row.
                            let rc = ffi::sqlite3_step(raw_stmt);
                            if rc != ffi::SQLITE_ROW && rc != ffi::SQLITE_DONE {
                                return None;
                            }
                            if state.aborted {
                                return None;
                            }
                        }
                    }

                    drop(_stmt_guard);
                    drop(_unreg);

                    if key_col.is_some() {
                        if let Some(map) = state.big {
                            Some(map.into_iter().collect())
                        } else {
                            Some(state.small)
                        }
                    } else if state.had_any_row {
                        Some(vec![(None, state.ungrouped)])
                    } else {
                        Some(Vec::new())
                    }
                })();
                (conn, has_ext, res)
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("parallel raw int scan worker panicked"))
            .collect()
    });

    let mut all_groups: Vec<(Option<i64>, [RawIntAcc; 8])> = Vec::new();
    let mut ok = true;
    let mut returned = Vec::with_capacity(worker_results.len());
    for (conn, has_ext, res) in worker_results {
        returned.push((conn, has_ext));
        match res {
            Some(g) => all_groups.extend(g),
            None => ok = false,
        }
    }
    ro_pool.release(db_path, returned);
    if !ok {
        return None;
    }
    emit_raw_int_groups(plan, par, raw, all_groups, client_ce, sink, nulls)
}

fn emit_raw_int_groups<S: CompiledRowSink>(
    plan: &CompiledSelectPlan,
    par: &crate::engine::ParallelGroupByPlan,
    raw: &crate::engine::ParallelRawIntScan,
    all_groups: Vec<(Option<i64>, [RawIntAcc; 8])>,
    client_ce: bool,
    sink: &mut S,
    nulls: &std::sync::atomic::AtomicBool,
) -> Option<u64> {
    use crate::engine::ParallelAggOp;
    let out_specs = &*raw.out_specs;
    let n_out = out_specs.len();

    let final_rows: Vec<(Option<i64>, [RawIntAcc; 8])> = if par.has_group_by {
        let mut merged: Vec<(Option<i64>, [RawIntAcc; 8])> = Vec::with_capacity(16);
        let mut merged_big: Option<HashMap<Option<i64>, [RawIntAcc; 8]>> = None;
        for (k, accs) in all_groups {
            if let Some(ref mut map) = merged_big {
                if let Some(existing) = map.get_mut(&k) {
                    for i in 0..n_out {
                        existing[i].merge(out_specs[i].0, accs[i])?;
                    }
                } else {
                    map.insert(k, accs);
                }
            } else if let Some(pos) = merged.iter().position(|(ek, _)| *ek == k) {
                let existing = &mut merged[pos].1;
                for i in 0..n_out {
                    existing[i].merge(out_specs[i].0, accs[i])?;
                }
            } else if merged.len() < 64 {
                merged.push((k, accs));
            } else {
                let mut map: HashMap<Option<i64>, [RawIntAcc; 8]> = HashMap::with_capacity(128);
                for (ek, ev) in merged.drain(..) {
                    map.insert(ek, ev);
                }
                map.insert(k, accs);
                merged_big = Some(map);
            }
        }
        if let Some(map) = merged_big {
            map.into_iter().collect()
        } else {
            merged
        }
    } else {
        let mut acc = empty_raw_accs(out_specs);
        for (_, w_accs) in all_groups {
            for i in 0..n_out {
                acc[i].merge(out_specs[i].0, w_accs[i])?;
            }
        }
        vec![(None, acc)]
    };

    if par.partial_sql.contains("tsql_null_seen()") && final_rows.iter().any(|(_, accs)| accs[..n_out].iter().any(|a| a.null_seen)) {
        nulls.store(true, Ordering::Relaxed);
    }

    // A partial plan may fall back only before writing metadata or rows.
    for (key, accs) in &final_rows {
        for (i, (op, _)) in out_specs.iter().enumerate() {
            let value = if *op == ParallelAggOp::GroupKey {
                *key
            } else {
                accs[i].has_val.then_some(accs[i].val)
            };
            if value.is_some_and(|v| !plan.columns[i].sql_type.accepts_integer_storage(v)) {
                return None;
            }
        }
    }
    let wire_cache = if client_ce {
        &plan.colmeta_ce_wire
    } else {
        &plan.colmeta_wire
    };
    sink.on_columns_cached(&plan.columns, wire_cache);
    let mut emitted = 0u64;
    for (key, accs) in final_rows {
        if sink.should_abort() { break; }
        sink.on_row_start();
        for i in 0..n_out {
            let col = &plan.columns[i];
            let cell = match out_specs[i].0 {
                ParallelAggOp::GroupKey => match key {
                    Some(v) => FastCellRef::Int(v),
                    None => FastCellRef::Null,
                },
                ParallelAggOp::Count => FastCellRef::Int(accs[i].val),
                ParallelAggOp::Sum | ParallelAggOp::Min | ParallelAggOp::Max => {
                    if accs[i].has_val {
                        FastCellRef::Int(accs[i].val)
                    } else {
                        FastCellRef::Null
                    }
                }
            };
            sink.on_cell(col, cell);
        }
        sink.on_row_end();
        emitted += 1;
    }
    Some(emitted)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ParGroupKeyVal {
    Null,
    Int(i64),
    FloatBits(u64),
    Text(String),
    Blob(Vec<u8>),
}

impl ParGroupKeyVal {
    fn from_sqlite(v: &rusqlite::types::Value) -> Self {
        match v {
            rusqlite::types::Value::Null => Self::Null,
            rusqlite::types::Value::Integer(i) => Self::Int(*i),
            rusqlite::types::Value::Real(f) => Self::FloatBits(f.to_bits()),
            rusqlite::types::Value::Text(s) => Self::Text(s.clone()),
            rusqlite::types::Value::Blob(b) => Self::Blob(b.clone()),
        }
    }
}

fn merge_sqlite_agg(
    op: crate::engine::ParallelAggOp,
    acc: &mut rusqlite::types::Value,
    val: rusqlite::types::Value,
) -> Option<()> {
    use crate::engine::ParallelAggOp;
    use rusqlite::types::Value;
    match op {
        ParallelAggOp::GroupKey => {}
        ParallelAggOp::Count | ParallelAggOp::Sum => match (&*acc, val) {
            (_, Value::Null) => {}
            (Value::Null, v) => *acc = v,
            (Value::Integer(a), Value::Integer(b)) => *acc = Value::Integer(a.checked_add(b)?),
            (Value::Real(a), Value::Real(b)) => *acc = Value::Real(a + b),
            (Value::Integer(a), Value::Real(b)) => *acc = Value::Real(*a as f64 + b),
            (Value::Real(a), Value::Integer(b)) => *acc = Value::Real(a + b as f64),
            _ => {}
        },
        ParallelAggOp::Min => match (&*acc, val) {
            (_, Value::Null) => {}
            (Value::Null, v) => *acc = v,
            (Value::Integer(a), Value::Integer(b)) if b < *a => *acc = Value::Integer(b),
            (Value::Real(a), Value::Real(b)) if b < *a => *acc = Value::Real(b),
            (Value::Text(a), Value::Text(b)) if b < *a => *acc = Value::Text(b),
            (Value::Blob(a), Value::Blob(b)) if b < *a => *acc = Value::Blob(b),
            _ => {}
        },
        ParallelAggOp::Max => match (&*acc, val) {
            (_, Value::Null) => {}
            (Value::Null, v) => *acc = v,
            (Value::Integer(a), Value::Integer(b)) if b > *a => *acc = Value::Integer(b),
            (Value::Real(a), Value::Real(b)) if b > *a => *acc = Value::Real(b),
            (Value::Text(a), Value::Text(b)) if b > *a => *acc = Value::Text(b),
            (Value::Blob(a), Value::Blob(b)) if b > *a => *acc = Value::Blob(b),
            _ => {}
        },
    }
    Some(())
}

impl Session {
    fn try_exec_parallel_group_by<S: CompiledRowSink>(
        &mut self,
        plan: &CompiledSelectPlan,
        par: &crate::engine::ParallelGroupByPlan,
        client_ce: bool,
        sink: &mut S,
    ) -> Result<Option<u64>, SqlError> {
        use crate::engine::ParallelAggOp;
        use rusqlite::types::Value;

        let Some(db_path) = self.instance.parallel_read_db_path(&self.current_db_cached) else {
            return Ok(None);
        };
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 8);
        if workers < 2 {
            return Ok(None);
        }

        // Two scalar subqueries trigger SQLite's O(1) B-tree edge-seek optimization (~10 us);
        // a single `SELECT MIN(rowid), MAX(rowid)` disables the optimization and full-scans!
        let bounds_sql = format!(
            "SELECT (SELECT MIN(rowid) FROM {t}), (SELECT MAX(rowid) FROM {t})",
            t = par.table_ident
        );
        let bounds: Result<(Option<i64>, Option<i64>), _> =
            self.conn.query_row(&bounds_sql, [], |r| Ok((r.get(0)?, r.get(1)?)));
        let Ok((Some(min_id), Some(max_id))) = bounds else {
            return Ok(None);
        };
        let Some(span) = max_id.checked_sub(min_id) else {
            return Ok(None);
        };
        // At most 2^32 - 1 rows, each with magnitude at most 2^31.
        if span >= i64::from(u32::MAX) && par.ops.iter().any(|op| matches!(op, crate::engine::ParallelAggOp::Sum)) {
            return Ok(None);
        }
        // Reserve space for the final work-stealing increments on all workers.
        if span < 50_000 || max_id > i64::MAX - (workers as i64 + 1) * 32_768 {
            return Ok(None);
        }

        let nulls = Arc::clone(&self.null_eliminated);
        // Fastest path: direct zero-unsafe parallel SQLite B-tree leaf scanner (bypasses VDBE
        // bytecode completely while holding a WAL-consistent BEGIN DEFERRED snapshot).
        if let Some(ref raw) = par.raw_int_scan {
            self.release_read_snapshot();
            if let Some(all_groups) = super::btree_scan::try_direct_btree_parallel_int_scan(
                &self.conn,
                &db_path,
                &par.table_ident,
                raw,
                workers,
            ) {
                return Ok(emit_raw_int_groups(plan, par, raw, all_groups, client_ce, sink, &nulls));
            }
        }

        // Borrow `workers` read-only connections from the single bounded instance-level RO pool
        // (`cache_size = -128`, `mmap_size = 0`, dropped after 30s idle). Skip registering 400
        // SQLite UDF extensions when running `raw_int_scan`.
        let needs_extensions = par.raw_int_scan.is_none();
        let Some(mut work_conns) = self.shared.par_ro_pool.acquire(
            &db_path,
            workers,
            needs_extensions,
            &self.runtime,
        ) else {
            return Ok(None);
        };

        if let Some(ref raw) = par.raw_int_scan {
            if let Some(emitted) = try_exec_parallel_raw_int_scan(
                plan,
                par,
                raw,
                work_conns,
                &self.shared.par_ro_pool,
                &db_path,
                (min_id, max_id),
                client_ce,
                sink,
                &nulls,
            ) {
                return Ok(Some(emitted));
            }
            return Ok(None);
        }

        let ncols = plan.columns.len();
        let partial_sql = &*par.partial_sql;
        // The connections belong to the shared pool, which other sessions use too.
        for (conn, _) in &work_conns {
            if pockettsql_catalog::functions::register_null_notice(conn, Arc::clone(&nulls)).is_err() {
                self.shared.par_ro_pool.release(&db_path, work_conns);
                return Ok(None);
            }
        }
        let step = (span / workers as i64).max(1);

        type ParWorkerOut = (rusqlite::Connection, bool, Result<Vec<Vec<Value>>, rusqlite::Error>);
        let worker_results: Vec<ParWorkerOut> =
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(workers);
                for (w, (conn, has_ext)) in work_conns.drain(..).enumerate() {
                    let lo = min_id + (w as i64) * step;
                    let hi = if w + 1 == workers {
                        max_id
                    } else {
                        min_id + ((w + 1) as i64) * step - 1
                    };
                    handles.push(s.spawn(move || {
                        let res = (|| -> Result<Vec<Vec<Value>>, rusqlite::Error> {
                            let mut stmt = conn.prepare_cached(partial_sql)?;
                            let mut rows = stmt.query(rusqlite::params![lo, hi])?;
                            let mut out = Vec::new();
                            while let Some(r) = rows.next()? {
                                let mut row = Vec::with_capacity(ncols);
                                for c in 0..ncols {
                                    row.push(r.get::<_, Value>(c)?);
                                }
                                out.push(row);
                            }
                            Ok(out)
                        })();
                        (conn, has_ext, res)
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().expect("parallel group-by worker panicked"))
                    .collect()
            });

        let mut merged_partials = Vec::new();
        let mut any_err = None;
        let mut returned = Vec::with_capacity(worker_results.len());
        for (conn, has_ext, res) in worker_results {
            returned.push((conn, has_ext));
            match res {
                Ok(rows) => merged_partials.extend(rows),
                Err(e) if any_err.is_none() => any_err = Some(e),
                Err(_) => {}
            }
        }
        self.shared.par_ro_pool.release(&db_path, returned);
        if any_err.is_some() {
            return Ok(None);
        }

        // Merge partial aggregates from all workers.
        let mut final_rows: Vec<Vec<Value>> = if par.has_group_by {
            let mut map: HashMap<Vec<ParGroupKeyVal>, usize> = HashMap::new();
            let mut rows_out: Vec<Vec<Value>> = Vec::new();
            for row in merged_partials {
                let mut key = Vec::new();
                for (i, op) in par.ops.iter().enumerate() {
                    if *op == ParallelAggOp::GroupKey {
                        key.push(ParGroupKeyVal::from_sqlite(&row[i]));
                    }
                }
                if let Some(&idx) = map.get(&key) {
                    let acc = &mut rows_out[idx];
                    for (i, op) in par.ops.iter().enumerate() {
                        if merge_sqlite_agg(*op, &mut acc[i], row[i].clone()).is_none() { return Ok(None); }
                    }
                } else {
                    map.insert(key, rows_out.len());
                    rows_out.push(row);
                }
            }
            rows_out
        } else {
            let mut acc: Option<Vec<Value>> = None;
            for row in merged_partials {
                if let Some(ref mut a) = acc {
                    for (i, op) in par.ops.iter().enumerate() {
                        if merge_sqlite_agg(*op, &mut a[i], row[i].clone()).is_none() { return Ok(None); }
                    }
                } else {
                    acc = Some(row);
                }
            }
            acc.into_iter().collect()
        };

        if final_rows.iter().any(|row| row.iter().zip(plan.columns.iter()).any(|(cell, col)| {
            match cell {
                Value::Null => false,
                Value::Integer(n) => !col.sql_type.accepts_integer_storage(*n),
                _ => true,
            }
        })) {
            return Ok(None);
        }
        let wire_cache = if client_ce {
            &plan.colmeta_ce_wire
        } else {
            &plan.colmeta_wire
        };
        if plan.has_clr_columns {
            pockettsql_types::hierarchy::enter_database(&self.current_db_cached);
        }
        sink.on_columns_cached(&plan.columns, wire_cache);
        let mut emitted = 0u64;
        for row in final_rows.drain(..) {
            if sink.should_abort() { break; }
            sink.on_row_start();
            for (i, val) in row.iter().enumerate() {
                let col = &plan.columns[i];
                let cell = match val {
                    Value::Null => FastCellRef::Null,
                    Value::Integer(n) => FastCellRef::Int(*n),
                    Value::Real(f) => FastCellRef::Float(*f),
                    Value::Text(s) => FastCellRef::Str(s.as_str()),
                    Value::Blob(b) => FastCellRef::Bin(b.as_slice()),
                };
                sink.on_cell(col, cell);
            }
            sink.on_row_end();
            emitted += 1;
        }
        Ok(Some(emitted))
    }
}

#[cfg(test)]
mod parallel_gb_tests {
    use super::*;

    #[test]
    fn window_overflow_preserves_the_completed_prefix() {
        let eng = crate::Engine::new(pockettsql_catalog::Instance::in_memory().unwrap());
        let mut sess = eng.open_session("master", "sa").unwrap();
        sess.execute_batch("CREATE TABLE PrefixRows(id INT PRIMARY KEY, v INT);
            INSERT PrefixRows VALUES (1,2147483647),(2,1),(3,-1)").unwrap();
        for op in ["SUM", "AVG"] {
            let sql = format!("SELECT {op}(v) OVER (ORDER BY id ROWS UNBOUNDED PRECEDING) FROM PrefixRows WHERE id <= 3 ORDER BY id");
            let entry = sess.parse_cached(&sql).unwrap();
            let Stmt::Select(sel) = &entry.batches[0].statements[0] else { panic!() };
            let bound = bind_select(sel, &sess.conn, &sess).unwrap();
            let (result, err) = sess.read_bound_query(&bound).unwrap();
            assert_eq!(err.unwrap().number, 8115);
            assert_eq!(result.rows, vec![vec![SqlValue::Int(i32::MAX)]], "{}", bound.sql);
        }
    }

    #[test]
    fn unsafe_partials_require_serial_execution() {
        let eng = crate::Engine::new(pockettsql_catalog::Instance::in_memory().unwrap());
        let mut sess = eng.open_session("master", "sa").unwrap();
        sess.execute_batch("CREATE TABLE Parts(id INT PRIMARY KEY, k INT, label NVARCHAR(5), d DECIMAL(10,2))").unwrap();
        for sql in [
            "SELECT COUNT(*) FROM Parts GROUP BY k",
            "SELECT k, COUNT(*) FROM Parts GROUP BY k, id",
            "SELECT label, COUNT(*) FROM Parts GROUP BY label",
            "SELECT MIN(label), MAX(label) FROM Parts",
            "SELECT SUM(d) FROM Parts",
        ] {
            let entry = sess.parse_cached(sql).unwrap();
            let Stmt::Select(sel) = &entry.batches[0].statements[0] else { panic!() };
            let bound = bind_select(sel, &sess.conn, &sess).unwrap();
            assert!(build_parallel_group_by_plan(&sess.conn, sel, &bound.sql, &bound.columns, true).is_none(), "{sql}");
        }
        use crate::engine::ParallelAggOp::Sum;
        use rusqlite::types::Value;
        let mut acc = RawIntAcc { val: i64::MAX, has_val: true, null_seen: false };
        assert!(acc.merge(Sum, RawIntAcc { val: 1, has_val: true, null_seen: false }).is_none());
        let mut partial = Value::Integer(i64::MIN);
        assert!(merge_sqlite_agg(Sum, &mut partial, Value::Integer(-1)).is_none());
    }

    #[test]
    fn parallel_group_by_plan_builds_for_status_count_sum() {
        let dir = std::env::temp_dir().join(format!("pql_pgb_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let inst = pockettsql_catalog::Instance::open_dir(&dir).unwrap();
        let eng = crate::Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        sess.execute_batch(
            "CREATE TABLE dbo.bench_accounts (id INT NOT NULL PRIMARY KEY, customer_id INT NOT NULL, balance INT NOT NULL, status INT NOT NULL, payload NVARCHAR(100) NOT NULL);",
        )
        .unwrap();
        let sql = "SELECT status, COUNT(*) AS cnt, SUM(CAST(balance AS BIGINT)) AS total FROM dbo.bench_accounts GROUP BY status";
        let entry = sess.parse_cached(sql).unwrap();
        let Stmt::Select(sel) = &entry.batches[0].statements[0] else {
            panic!("not select");
        };
        assert!(select_is_parallel_group_by_candidate(sel), "not candidate");
        let bound = bind_select(sel, &sess.conn, &sess).unwrap();
        eprintln!("BOUND_SQL={}", bound.sql);
        let par = build_parallel_group_by_plan(
            &sess.conn, sel,
            &bound.sql,
            &bound.columns,
            bound.params.is_empty(),
        );
        eprintln!("PAR_PLAN={:?}", par.as_ref().map(|p| (&p.table_ident, &p.partial_sql, p.raw_int_scan.as_ref().map(|r| &r.scan_sql))));
        assert!(par.is_some(), "parallel plan was None for bound_sql={}", bound.sql);
        assert!(par.as_ref().unwrap().raw_int_scan.is_some(), "raw_int_scan was None");
        // Verify direct B-tree leaf scanner itself succeeds on Unix (Windows uses VDBE fallback).
        #[cfg(unix)]
        {
            let entry = sess.parse_cached(sql).unwrap();
            let Stmt::Select(sel) = &entry.batches[0].statements[0] else {
                panic!("not select");
            };
            let bound = bind_select(sel, &sess.conn, &sess).unwrap();
            let par = build_parallel_group_by_plan(&sess.conn, sel, &bound.sql, &bound.columns, true).unwrap();
            let raw = par.raw_int_scan.as_ref().unwrap();
            let db_path = sess.instance.parallel_read_db_path("master").unwrap();
            let direct = super::btree_scan::try_direct_btree_parallel_int_scan(
                &sess.conn,
                &db_path,
                &par.table_ident,
                raw,
                4,
            );
            assert!(direct.is_some(), "direct B-tree scan returned None and fell back!");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_raw_int_scan_matches_exact_aggregates_with_nulls() {
        struct CollectSink {
            rows: Vec<Vec<Option<i64>>>,
        }
        impl CompiledRowSink for CollectSink {
            fn on_columns(&mut self, _cols: &[ColumnMeta]) {}
            fn on_columns_cached(
                &mut self,
                _columns: &[ColumnMeta],
                _wire_cache: &std::sync::OnceLock<Box<[u8]>>,
            ) {
            }
            fn on_row_start(&mut self) {
                self.rows.push(Vec::new());
            }
            fn on_cell(&mut self, _col: &ColumnMeta, val: FastCellRef<'_>) {
                let v = match val {
                    FastCellRef::Null => None,
                    FastCellRef::Int(n) => Some(n),
                    _ => panic!("unexpected non-int cell"),
                };
                self.rows.last_mut().unwrap().push(v);
            }
        }

        let dir = std::env::temp_dir().join(format!("pql_pgb_exec_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let inst = pockettsql_catalog::Instance::open_dir(&dir).unwrap();
        let eng = crate::Engine::new(inst);
        let mut sess = eng.open_session("master", "sa").unwrap();
        sess.execute_batch(
            "CREATE TABLE dbo.par_test (id INT NOT NULL PRIMARY KEY, status INT NULL, balance INT NULL);",
        )
        .unwrap();

        // Populate 60,000 rows directly in SQLite so we cross the 50,000 rowid threshold fast.
        {
            let tx = sess.conn.unchecked_transaction().unwrap();
            let mut stmt = tx
                .prepare("INSERT INTO dbo__par_test (id, status, balance) VALUES (?1, ?2, ?3)")
                .unwrap();
            for i in 1..=60_000i64 {
                let status: Option<i64> = if i % 10 == 0 { None } else { Some(i % 5) };
                let balance: Option<i64> = if i % 7 == 0 { None } else { Some(i * 3) };
                stmt.execute(rusqlite::params![i, status, balance]).unwrap();
            }
            drop(stmt);
            tx.commit().unwrap();
        }

        let sql = "SELECT status, COUNT(*) AS cnt, COUNT(balance) AS non_null_cnt, SUM(CAST(balance AS BIGINT)) AS total, MIN(balance) AS mn, MAX(balance) AS mx FROM dbo.par_test GROUP BY status";
        let mut sink = CollectSink { rows: Vec::new() };
        let rc = sess
            .execute_compiled_select_streaming(sql, "", &[], false, &mut sink)
            .unwrap();
        assert!(rc.is_some(), "expected parallel fast path to handle query");

        // Compute exact reference in Rust.
        let mut expected: HashMap<Option<i64>, (i64, i64, i64, i64, i64)> = HashMap::new();
        for i in 1..=60_000i64 {
            let status = if i % 10 == 0 { None } else { Some(i % 5) };
            let balance = if i % 7 == 0 { None } else { Some(i * 3) };
            let e = expected
                .entry(status)
                .or_insert((0, 0, 0, i64::MAX, i64::MIN));
            e.0 += 1;
            if let Some(b) = balance {
                e.1 += 1;
                e.2 += b;
                e.3 = e.3.min(b);
                e.4 = e.4.max(b);
            }
        }
        assert_eq!(sink.rows.len(), expected.len());
        for row in &sink.rows {
            let key = row[0];
            let exp = expected.get(&key).expect("unexpected group key");
            assert_eq!(row[1], Some(exp.0), "COUNT(*) mismatch for key={key:?}");
            assert_eq!(row[2], Some(exp.1), "COUNT(balance) mismatch for key={key:?}");
            assert_eq!(row[3], Some(exp.2), "SUM mismatch for key={key:?}");
            assert_eq!(row[4], Some(exp.3), "MIN mismatch for key={key:?}");
            assert_eq!(row[5], Some(exp.4), "MAX mismatch for key={key:?}");
        }

        // Also test ungrouped aggregation.
        let sql_ungrouped = "SELECT COUNT(*), SUM(CAST(balance AS BIGINT)), MIN(balance), MAX(balance) FROM dbo.par_test";
        let mut sink2 = CollectSink { rows: Vec::new() };
        let rc2 = sess
            .execute_compiled_select_streaming(sql_ungrouped, "", &[], false, &mut sink2)
            .unwrap();
        assert_eq!(rc2, Some(1));
        let exp_tot_sum: i64 = (1..=60_000i64).filter(|i| i % 7 != 0).map(|i| i * 3).sum();
        assert_eq!(
            sink2.rows[0],
            vec![Some(60_000), Some(exp_tot_sum), Some(3), Some(60_000 * 3)]
        );

        // The same sum without BIGINT promotion exceeds INT. No wrapped row
        // may escape the optimized sink, including when a fallback is needed.
        let mut overflow = CollectSink { rows: Vec::new() };
        let err = sess.execute_compiled_select_streaming(
            "SELECT SUM(balance) FROM dbo.par_test", "", &[], false, &mut overflow,
        ).unwrap_err();
        assert_eq!(err.number, 8115);
        assert!(overflow.rows.is_empty());
        assert!(!sess.read_snap_active);

        // Verify direct B-tree leaf scanner itself succeeds on Unix (Windows uses VDBE fallback).
        #[cfg(unix)]
        {
            let entry = sess.parse_cached(sql).unwrap();
            let Stmt::Select(sel) = &entry.batches[0].statements[0] else {
                panic!("not select");
            };
            let bound = bind_select(sel, &sess.conn, &sess).unwrap();
            let par = build_parallel_group_by_plan(&sess.conn, sel, &bound.sql, &bound.columns, true).unwrap();
            let raw = par.raw_int_scan.as_ref().unwrap();
            let db_path = sess.instance.parallel_read_db_path("master").unwrap();
            let direct = super::btree_scan::try_direct_btree_parallel_int_scan(
                &sess.conn,
                &db_path,
                &par.table_ident,
                raw,
                4,
            );
            assert!(direct.is_some(), "direct B-tree scan returned None and fell back!");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod numeric_path_tests {
    use super::*;
    use rusqlite::types::ValueRef;

    #[test]
    fn buffered_and_streamed_reject_the_same_invalid_cells() {
        for (cell, ty) in [
            (ValueRef::Integer(256), SqlType::TinyInt),
            (ValueRef::Integer(-32769), SqlType::SmallInt),
            (ValueRef::Real(9223372036854775808.0), SqlType::BigInt),
            (ValueRef::Text(b"unknown"), SqlType::Int),
            (ValueRef::Text(b"12.995"), SqlType::Decimal { precision: 3, scale: 2 }),
            (ValueRef::Text(b"214748.3648"), SqlType::SmallMoney),
            (ValueRef::Blob(&[0xff]), SqlType::Int),
            (ValueRef::Text(b"nan"), SqlType::Float),
        ] {
            let buffered = sqlite_value_to_sql_value(cell, &ty).unwrap_err();
            let streamed = sqlite_value_ref_to_fast_cell(cell, &ty).unwrap_err();
            assert_eq!(buffered.number, streamed.number, "{ty:?}");
        }
    }

    #[test]
    fn malformed_text_never_becomes_an_empty_value_or_epoch() {
        let cell = ValueRef::Text(&[0xff]);
        for ty in [
            SqlType::VarChar(None), SqlType::NVarChar(None), SqlType::Date,
            SqlType::DateTime2(7), SqlType::DateTimeOffset(7), SqlType::Time(7),
            SqlType::SqlVariant, SqlType::Json, SqlType::UniqueIdentifier, SqlType::Int,
        ] {
            let buffered = sqlite_value_to_sql_value(cell, &ty).unwrap_err();
            let streamed = sqlite_value_ref_to_fast_cell(cell, &ty).unwrap_err();
            assert_eq!(buffered.number, streamed.number, "{ty:?}");
        }
        let ty = SqlType::VarBinary(None);
        assert_eq!(sqlite_value_to_sql_value(cell, &ty).unwrap(), SqlValue::Binary(vec![255]));
        assert!(matches!(sqlite_value_ref_to_fast_cell(cell, &ty), Ok(FastCellRef::Bin([255]))));
    }

    #[test]
    fn untagged_variant_preserves_integer_range_and_utf16_width() {
        for (raw, ty, value) in [
            (ValueRef::Integer(42), SqlType::Int, SqlValue::Int(42)),
            (ValueRef::Integer(i64::MAX), SqlType::BigInt, SqlValue::BigInt(i64::MAX)),
            (ValueRef::Integer(i64::MIN), SqlType::BigInt, SqlValue::BigInt(i64::MIN)),
            (ValueRef::Text("😀".as_bytes()), SqlType::NVarChar(Some(2)), SqlValue::String("😀".into())),
        ] {
            let expected = SqlValue::Variant { base_type: Box::new(ty), value: Box::new(value) };
            assert_eq!(sqlite_value_to_sql_value(raw, &SqlType::SqlVariant).unwrap(), expected);
            assert!(matches!(sqlite_value_ref_to_fast_cell(raw, &SqlType::SqlVariant),
                Ok(FastCellRef::Owned(actual)) if actual == expected));
        }
    }
}
