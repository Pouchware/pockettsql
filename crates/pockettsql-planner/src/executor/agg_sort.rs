use super::*;

pub(super) fn exec_minmax_index_agg(
    rel: &RelScanSpec,
    targets: &[crate::plan::MinMaxTarget],
    conn: &Connection,
    vars: &VarsSnapshot,
) -> Result<Vec<ExecRow>, SqlError> {
    let phys_q = sqlite_ident(&rel.table_meta.physical_name);
    let mut row = Vec::with_capacity(targets.len());

    for t in targets {
        let col_q = sqlite_ident(&t.col_name);
        let dir = if t.is_max { "DESC" } else { "ASC" };
        let mut clauses = vec![format!("{col_q} IS NOT NULL")];
        let mut params = Vec::new();
        for (eq_col, eq_expr) in &t.eq_preds {
            if let Some(cm) = rel
                .table_meta
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(eq_col))
                && let Some(sv) = eval_pure_const(eq_expr, vars)
            {
                clauses.push(format!("{} = ?", sqlite_ident(&cm.name)));
                params.push(sql_value_to_sqlite_param(&sv));
            }
        }
        let sql = format!(
            "SELECT {col_q} FROM {phys_q} WHERE {} ORDER BY {col_q} {dir} LIMIT 1",
            clauses.join(" AND ")
        );
        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(|e| SqlError::internal(format!("MinMaxIndexAgg prepare failed: {e}")))?;
        let val_opt: Option<SqlValue> = stmt
            .query_row(params_from_iter(params.iter()), |r| {
                let vr = r.get_ref(0)?;
                sqlite_value_to_sql_value(vr, &t.sql_type)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })
            .optional()
            .map_err(|e| SqlError::internal(format!("MinMaxIndexAgg query failed: {e}")))?;
        row.push(val_opt.unwrap_or(SqlValue::Null));
    }

    Ok(vec![row])
}

#[derive(Debug, Clone)]
pub(super) enum PartialAccum {
    Count(i64),
    CountDistinct(HashSet<SqlKey>),
    Sum(Option<f64>, bool, i128), // (float_acc, is_int, int_acc)
    Avg { sum_f: f64, sum_i: i128, count: i64, is_int: bool, is_dec: bool },
    Min(Option<(SqlKey, SqlValue)>),
    Max(Option<(SqlKey, SqlValue)>),
}

impl PartialAccum {
    fn new(kind: &AggFuncKind, ty: &SqlType) -> Self {
        match kind {
            AggFuncKind::CountStar | AggFuncKind::CountExpr(_) => PartialAccum::Count(0),
            AggFuncKind::CountDistinct(_) => PartialAccum::CountDistinct(HashSet::new()),
            AggFuncKind::Sum(_) => PartialAccum::Sum(None, ty.is_integer(), 0),
            AggFuncKind::Avg(_) | AggFuncKind::CombineAvg { .. } => PartialAccum::Avg {
                sum_f: 0.0,
                sum_i: 0,
                count: 0,
                is_int: ty.is_integer(),
                is_dec: ty.is_decimal(),
            },
            AggFuncKind::Min(_) => PartialAccum::Min(None),
            AggFuncKind::Max(_) => PartialAccum::Max(None),
        }
    }

    fn update(&mut self, val: &SqlValue, ci_as: bool) {
        match self {
            PartialAccum::Count(c) => {
                if !val.is_null() {
                    *c += 1;
                }
            }
            PartialAccum::CountDistinct(set) => {
                if !val.is_null() {
                    set.insert(SqlKey::from_sql_value(val, ci_as));
                }
            }
            PartialAccum::Sum(f_opt, is_int, i_acc) => {
                if val.is_null() {
                    return;
                }
                if *is_int && let Some(iv) = sql_as_i128(val) {
                    *i_acc = i_acc.saturating_add(iv);
                    *f_opt = Some(*i_acc as f64);
                } else if let Some(fv) = sql_as_f64(val) {
                    *is_int = false;
                    *f_opt = Some(f_opt.unwrap_or(0.0) + fv);
                }
            }
            PartialAccum::Avg {
                sum_f,
                sum_i,
                count,
                is_int,
                ..
            } => {
                if val.is_null() {
                    return;
                }
                *count += 1;
                if *is_int && let Some(iv) = sql_as_i128(val) {
                    *sum_i = sum_i.saturating_add(iv);
                    *sum_f += iv as f64;
                } else if let Some(fv) = sql_as_f64(val) {
                    *is_int = false;
                    *sum_f += fv;
                }
            }
            PartialAccum::Min(cur) => {
                if val.is_null() {
                    return;
                }
                let k = SqlKey::from_sql_value(val, ci_as);
                if cur.as_ref().is_none_or(|(ck, _)| &k < ck) {
                    *cur = Some((k, val.clone()));
                }
            }
            PartialAccum::Max(cur) => {
                if val.is_null() {
                    return;
                }
                let k = SqlKey::from_sql_value(val, ci_as);
                if cur.as_ref().is_none_or(|(ck, _)| &k > ck) {
                    *cur = Some((k, val.clone()));
                }
            }
        }
    }

    fn merge(&mut self, other: Self) {
        match (self, other) {
            (PartialAccum::Count(a), PartialAccum::Count(b)) => *a += b,
            (PartialAccum::CountDistinct(a), PartialAccum::CountDistinct(b)) => a.extend(b),
            (
                PartialAccum::Sum(fa, isa, ia),
                PartialAccum::Sum(fb, isb, ib),
            ) => {
                if fb.is_none() {
                    return;
                }
                if fa.is_none() {
                    *fa = fb;
                    *isa = isb;
                    *ia = ib;
                } else if *isa && isb {
                    *ia = ia.saturating_add(ib);
                    *fa = Some(*ia as f64);
                } else {
                    *isa = false;
                    *fa = Some(fa.unwrap_or(0.0) + fb.unwrap_or(0.0));
                }
            }
            (
                PartialAccum::Avg {
                    sum_f: sfa,
                    sum_i: sia,
                    count: ca,
                    is_int: isa,
                    ..
                },
                PartialAccum::Avg {
                    sum_f: sfb,
                    sum_i: sib,
                    count: cb,
                    is_int: isb,
                    ..
                },
            ) => {
                *ca += cb;
                *sfa += sfb;
                *isa = *isa && isb;
                *sia = sia.saturating_add(sib);
            }
            (PartialAccum::Min(ca), PartialAccum::Min(cb)) => {
                if let Some((kb, vb)) = cb
                    && ca.as_ref().is_none_or(|(ka, _)| &kb < ka)
                {
                    *ca = Some((kb, vb));
                }
            }
            (PartialAccum::Max(ca), PartialAccum::Max(cb)) => {
                if let Some((kb, vb)) = cb
                    && ca.as_ref().is_none_or(|(ka, _)| &kb > ka)
                {
                    *ca = Some((kb, vb));
                }
            }
            _ => {}
        }
    }

    fn finalize(self, out_type: &SqlType) -> SqlValue {
        match self {
            PartialAccum::Count(c) => match out_type {
                SqlType::BigInt => SqlValue::BigInt(c),
                _ => SqlValue::Int(c as i32),
            },
            PartialAccum::CountDistinct(set) => {
                let c = set.len() as i64;
                match out_type {
                    SqlType::BigInt => SqlValue::BigInt(c),
                    _ => SqlValue::Int(c as i32),
                }
            }
            PartialAccum::Sum(f_opt, is_int, i_acc) => {
                let Some(f_val) = f_opt else {
                    return SqlValue::Null;
                };
                if is_int {
                    match out_type {
                        SqlType::BigInt => SqlValue::BigInt(i_acc as i64),
                        _ if i_acc >= i32::MIN as i128 && i_acc <= i32::MAX as i128 => {
                            SqlValue::Int(i_acc as i32)
                        }
                        _ => SqlValue::BigInt(i_acc as i64),
                    }
                } else if let SqlType::Decimal { scale, .. } = out_type {
                    let s = (*scale).min(SqlDecimal::MAX_PRECISION);
                    let unscaled = (f_val * 10f64.powi(s as i32)).round() as i128;
                    SqlValue::Decimal(SqlDecimal { unscaled, scale: s })
                } else {
                    SqlValue::Float(f_val)
                }
            }
            PartialAccum::Avg {
                sum_f,
                sum_i,
                count,
                is_int,
                is_dec,
            } => {
                if count == 0 {
                    return SqlValue::Null;
                }
                if is_int {
                    let avg_i = sum_i / (count as i128);
                    match out_type {
                        SqlType::BigInt => SqlValue::BigInt(avg_i as i64),
                        _ => SqlValue::Int(avg_i as i32),
                    }
                } else if is_dec || out_type.is_decimal() {
                    let scale = match out_type {
                        SqlType::Decimal { scale, .. } => (*scale).min(SqlDecimal::MAX_PRECISION),
                        _ => 6,
                    };
                    let unscaled = ((sum_f / count as f64) * 10f64.powi(scale as i32)).round() as i128;
                    SqlValue::Decimal(SqlDecimal { unscaled, scale })
                } else {
                    SqlValue::Float(sum_f / count as f64)
                }
            }
            PartialAccum::Min(v) | PartialAccum::Max(v) => {
                v.map(|(_, sv)| sv).unwrap_or(SqlValue::Null)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn exec_parallel_hash_agg(
    child: &PhysicalPlan,
    group_by: &[(Expr, RowColMeta)],
    aggs: &[AggSpec],
    having: Option<&Expr>,
    workers: usize,
    conn: &Connection,
    vars: &VarsSnapshot,
    cfg: &PlannerConfig,
) -> Result<Vec<ExecRow>, SqlError> {
    let in_schema = RowSchema::from_vec(child.output_schema());
    let rows = execute_node(child, conn, vars, cfg, None)?;

    let gb_ci: Vec<bool> = group_by
        .iter()
        .map(|(ex, m)| {
            if let Some(slot) = in_schema.resolve_slot(ex) {
                in_schema.cols[slot].ci_as
            } else {
                m.ci_as
            }
        })
        .collect();
    let agg_ci: Vec<bool> = aggs
        .iter()
        .map(|a| match &a.kind {
            AggFuncKind::CountExpr(e)
            | AggFuncKind::CountDistinct(e)
            | AggFuncKind::Sum(e)
            | AggFuncKind::Avg(e)
            | AggFuncKind::Min(e)
            | AggFuncKind::Max(e) => in_schema.col_ci_as(e),
            AggFuncKind::CombineAvg { sum_expr, .. } => in_schema.col_ci_as(sum_expr),
            AggFuncKind::CountStar => true,
        })
        .collect();

    type AggMap = HashMap<Vec<SqlKey>, (Vec<SqlValue>, Vec<PartialAccum>)>;

    let agg_chunk = |chunk: &[ExecRow]| -> Result<AggMap, SqlError> {
        let mut map: AggMap = HashMap::new();
        for row in chunk {
            let mut key = Vec::with_capacity(group_by.len());
            let mut gb_vals = Vec::with_capacity(group_by.len());
            for (gi, (ex, _)) in group_by.iter().enumerate() {
                let v = eval_expr(ex, row, &in_schema, vars)?;
                key.push(SqlKey::from_sql_value(&v, gb_ci[gi]));
                gb_vals.push(v);
            }
            let entry = map.entry(key).or_insert_with(|| {
                let accums = aggs
                    .iter()
                    .map(|a| PartialAccum::new(&a.kind, &a.sql_type))
                    .collect();
                (gb_vals, accums)
            });
            for (ai, agg) in aggs.iter().enumerate() {
                match &agg.kind {
                    AggFuncKind::CountStar => {
                        if let PartialAccum::Count(c) = &mut entry.1[ai] {
                            *c += 1;
                        }
                    }
                    AggFuncKind::CombineAvg {
                        sum_expr,
                        count_expr,
                    } => {
                        let sv = eval_expr(sum_expr, row, &in_schema, vars)?;
                        let cv = eval_expr(count_expr, row, &in_schema, vars)?;
                        let c = sql_as_i128(&cv).unwrap_or(0) as i64;
                        if c > 0
                            && !sv.is_null()
                            && let PartialAccum::Avg {
                                sum_f,
                                sum_i,
                                count,
                                is_int,
                                ..
                            } = &mut entry.1[ai]
                        {
                            *count += c;
                            if *is_int && let Some(iv) = sql_as_i128(&sv) {
                                *sum_i = sum_i.saturating_add(iv);
                                *sum_f += iv as f64;
                            } else if let Some(fv) = sql_as_f64(&sv) {
                                *is_int = false;
                                *sum_f += fv;
                            }
                        }
                    }
                    AggFuncKind::CountExpr(e)
                    | AggFuncKind::CountDistinct(e)
                    | AggFuncKind::Sum(e)
                    | AggFuncKind::Avg(e)
                    | AggFuncKind::Min(e)
                    | AggFuncKind::Max(e) => {
                        let v = eval_expr(e, row, &in_schema, vars)?;
                        entry.1[ai].update(&v, agg_ci[ai]);
                    }
                }
            }
        }
        Ok(map)
    };

    // Phase 1: Parallel Partial Aggregation
    let mut final_map: AggMap = if workers > 1 && rows.len() >= 2048 {
        let chunk_sz = rows.len().div_ceil(workers);
            let partial_maps: Vec<Result<_, SqlError>> = std::thread::scope(|s| {
                let handles: Vec<_> = rows.chunks(chunk_sz).map(|ch| s.spawn(|| agg_chunk(ch))).collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|_| Err(SqlError::internal("agg worker panicked")))
                    })
                    .collect()
            });
            // Phase 2: Merge partial states
            let mut merged: HashMap<Vec<SqlKey>, (Vec<SqlValue>, Vec<PartialAccum>)> = HashMap::new();
            for p_res in partial_maps {
                for (k, (gvals, accs)) in p_res? {
                    match merged.entry(k) {
                        std::collections::hash_map::Entry::Vacant(v) => {
                            v.insert((gvals, accs));
                        }
                        std::collections::hash_map::Entry::Occupied(mut occ) => {
                            let target_accs = &mut occ.get_mut().1;
                            for (dst, src) in target_accs.iter_mut().zip(accs.into_iter()) {
                                dst.merge(src);
                            }
                        }
                    }
                }
            }
            merged
        } else {
            agg_chunk(&rows)?
        };

    // Global aggregate on empty input must still emit 1 row unless HAVING filters it out
    if final_map.is_empty() && group_by.is_empty() {
        let accs = aggs
            .iter()
            .map(|a| PartialAccum::new(&a.kind, &a.sql_type))
            .collect();
        final_map.insert(Vec::new(), (Vec::new(), accs));
    }

    let mut out_schema_cols: Vec<RowColMeta> = group_by.iter().map(|(_, m)| m.clone()).collect();
    for a in aggs {
        out_schema_cols.push(RowColMeta {
            rel_idx: usize::MAX,
            alias_lower: String::new(),
            col_name: a.key.clone(),
            col_lower: a.key.to_ascii_lowercase(),
            sql_type: a.sql_type.clone(),
            nullable: a.nullable,
            ci_as: true,
        });
    }
    let out_schema = RowSchema::from_vec(out_schema_cols);

    let mut out_rows = Vec::with_capacity(final_map.len());
    for (_, (mut gvals, accs)) in final_map {
        for (acc, spec) in accs.into_iter().zip(aggs.iter()) {
            gvals.push(acc.finalize(&spec.sql_type));
        }
        if let Some(h) = having
            && !eval_predicate(h, &gvals, &out_schema, vars)?
        {
            continue;
        }
        out_rows.push(gvals);
    }

    Ok(out_rows)
}

pub(super) fn extract_sort_keys(
    rows: &[ExecRow],
    order_by: &[OrderByExpr],
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<Vec<Vec<SqlKey>>, SqlError> {
    let ci_flags: Vec<bool> = order_by.iter().map(|ob| schema.col_ci_as(&ob.expr)).collect();
    let mut keys = Vec::with_capacity(rows.len());
    for row in rows {
        let mut ks = Vec::with_capacity(order_by.len());
        for (i, ob) in order_by.iter().enumerate() {
            let v = eval_expr(&ob.expr, row, schema, vars)?;
            ks.push(SqlKey::from_sql_value(&v, ci_flags[i]));
        }
        keys.push(ks);
    }
    Ok(keys)
}

pub(super) fn cmp_sort_key_slices(a: &[SqlKey], b: &[SqlKey], order_by: &[OrderByExpr]) -> Ordering {
    for (i, ob) in order_by.iter().enumerate() {
        let ord = if ob.asc {
            a[i].cmp(&b[i])
        } else {
            a[i].cmp(&b[i]).reverse()
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

pub(super) fn exec_sort(
    rows: Vec<ExecRow>,
    order_by: &[OrderByExpr],
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<Vec<ExecRow>, SqlError> {
    if rows.len() <= 1 || order_by.is_empty() {
        return Ok(rows);
    }
    let keys = extract_sort_keys(&rows, order_by, schema, vars)?;
    let mut indexed: Vec<(usize, Vec<SqlKey>)> = keys.into_iter().enumerate().collect();
    indexed.sort_by(|a, b| cmp_sort_key_slices(&a.1, &b.1, order_by).then_with(|| a.0.cmp(&b.0)));

    let mut opt_rows: Vec<Option<ExecRow>> = rows.into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(indexed.len());
    for (idx, _) in indexed {
        if let Some(r) = opt_rows[idx].take() {
            out.push(r);
        }
    }
    Ok(out)
}

/// PG 19 `nodeIncrementalSort.c` #13: Group-wise sort over presorted leading prefix keys with early limit stop.
pub(super) fn exec_incremental_sort(
    rows: Vec<ExecRow>,
    presorted_keys: usize,
    order_by: &[OrderByExpr],
    limit: Option<usize>,
    offset: usize,
    schema: &RowSchema,
    vars: &VarsSnapshot,
) -> Result<Vec<ExecRow>, SqlError> {
    let p = presorted_keys.min(order_by.len());
    if p == 0 || p >= order_by.len() {
        let sorted = exec_sort(rows, order_by, schema, vars)?;
        let iter = sorted.into_iter().skip(offset);
        return Ok(match limit {
            Some(l) => iter.take(l).collect(),
            None => iter.collect(),
        });
    }
    let prefix_exprs = &order_by[..p];
    let suffix_exprs = &order_by[p..];
    let prefix_ci: Vec<bool> = prefix_exprs
        .iter()
        .map(|ob| schema.col_ci_as(&ob.expr))
        .collect();

    let mut out = Vec::new();
    let mut skipped = 0usize;
    let mut cur_key: Option<Vec<SqlKey>> = None;
    let mut group_buf: Vec<ExecRow> = Vec::new();

    let mut flush_group = |buf: Vec<ExecRow>| -> Result<bool, SqlError> {
        if buf.is_empty() {
            return Ok(false);
        }
        let sorted_grp = exec_sort(buf, suffix_exprs, schema, vars)?;
        for r in sorted_grp {
            if skipped < offset {
                skipped += 1;
                continue;
            }
            out.push(r);
            if let Some(lim) = limit
                && out.len() >= lim
            {
                return Ok(true);
            }
        }
        Ok(false)
    };

    for row in rows {
        let mut pkey = Vec::with_capacity(p);
        for (i, ob) in prefix_exprs.iter().enumerate() {
            let v = eval_expr(&ob.expr, &row, schema, vars)?;
            pkey.push(SqlKey::from_sql_value(&v, prefix_ci[i]));
        }
        if cur_key.as_ref().is_some_and(|ck| ck != &pkey) {
            let stop = flush_group(std::mem::take(&mut group_buf))?;
            if stop {
                return Ok(out);
            }
        }
        cur_key = Some(pkey);
        group_buf.push(row);
    }
    let _ = flush_group(group_buf)?;
    Ok(out)
}

pub(super) struct TopNItem<'a> {
    seq: usize,
    keys: Vec<SqlKey>,
    row: ExecRow,
    order_by: &'a [OrderByExpr],
}

impl PartialEq for TopNItem<'_> {
    fn eq(&self, other: &Self) -> bool {
        cmp_sort_key_slices(&self.keys, &other.keys, self.order_by) == Ordering::Equal
            && self.seq == other.seq
    }
}
impl Eq for TopNItem<'_> {}
impl PartialOrd for TopNItem<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TopNItem<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        // Max-heap by (sort_key, seq) so peek() is the worst element to evict!
        cmp_sort_key_slices(&self.keys, &other.keys, self.order_by)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

pub(super) fn exec_top_n_sort(
    rows: Vec<ExecRow>,
    order_by: &[OrderByExpr],
    limit: usize,
    offset: usize,
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<Vec<ExecRow>, SqlError> {
    let keep = limit.saturating_add(offset);
    if keep == 0 || rows.is_empty() {
        return Ok(Vec::new());
    }
    if keep >= rows.len() {
        let sorted = exec_sort(rows, order_by, schema, vars)?;
        return Ok(sorted.into_iter().skip(offset).take(limit).collect());
    }

    let ci_flags: Vec<bool> = order_by.iter().map(|ob| schema.col_ci_as(&ob.expr)).collect();
    let mut heap: BinaryHeap<TopNItem<'_>> = BinaryHeap::with_capacity(keep + 1);

    for (seq, row) in rows.into_iter().enumerate() {
        let mut keys = Vec::with_capacity(order_by.len());
        for (i, ob) in order_by.iter().enumerate() {
            let v = eval_expr(&ob.expr, &row, schema, vars)?;
            keys.push(SqlKey::from_sql_value(&v, ci_flags[i]));
        }
        let item = TopNItem {
            seq,
            keys,
            row,
            order_by,
        };
        if heap.len() < keep {
            heap.push(item);
        } else if let Some(top) = heap.peek()
            && item < *top
        {
            heap.pop();
            heap.push(item);
        }
    }

    let sorted = heap.into_sorted_vec();
    Ok(sorted
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|i| i.row)
        .collect())
}

// ============================================================================
// Pure-Rust Expression Evaluator
// ============================================================================

