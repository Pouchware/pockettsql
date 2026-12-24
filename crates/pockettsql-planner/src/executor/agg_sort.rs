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

// Each worker summarizes an ordered slice. Translate its prefix extrema by
// the preceding total before checking the complete stream's SQL domain.
#[derive(Debug, Clone, Default)]
pub(super) struct IntegerTotals {
    total: i128,
    low: i128,
    high: i128,
    count: i64,
}

fn aggregate_overflow() -> SqlError {
    SqlError::arithmetic_overflow("Arithmetic overflow in aggregate.")
}

fn overflow_of(ty: &SqlType) -> SqlError {
    SqlError::arithmetic_overflow(format!("Arithmetic overflow error converting expression to data type {}.", ty.sql_server_name()))
}

impl IntegerTotals {
    fn append(&mut self, value: i128, count: i64) -> Result<(), SqlError> {
        self.total = self.total.checked_add(value).ok_or_else(aggregate_overflow)?;
        self.low = self.low.min(self.total);
        self.high = self.high.max(self.total);
        self.count = self.count.checked_add(count).ok_or_else(aggregate_overflow)?;
        Ok(())
    }

    fn merge(&mut self, other: Self) -> Result<(), SqlError> {
        self.low = self.low.min(self.total.checked_add(other.low).ok_or_else(aggregate_overflow)?);
        self.high = self.high.max(self.total.checked_add(other.high).ok_or_else(aggregate_overflow)?);
        self.append(other.total, other.count)
    }

    fn result(self, ty: &SqlType, average: bool) -> Result<SqlValue, SqlError> {
        if self.count == 0 { return Ok(SqlValue::Null); }
        for bound in [self.low, self.high] {
            let value = i64::try_from(bound).map_err(|_| overflow_of(ty))?;
            if !ty.accepts_integer_storage(value) { return Err(overflow_of(ty)); }
        }
        let value = if average { self.total / i128::from(self.count) } else { self.total };
        ty.checked_integer(i64::try_from(value).map_err(|_| overflow_of(ty))?)
    }
}

#[derive(Debug, Clone)]
pub(super) enum PartialAccum {
    Count(i64),
    CountDistinct(HashSet<SqlKey>),
    Integer(IntegerTotals, bool),
    Approximate { total: f64, count: i64, average: bool },
    Min(Option<(SqlKey, SqlValue)>),
    Max(Option<(SqlKey, SqlValue)>),
}

impl PartialAccum {
    fn new(kind: &AggFuncKind, ty: &SqlType) -> Self {
        match kind {
            AggFuncKind::CountStar | AggFuncKind::CountExpr(_) => PartialAccum::Count(0),
            AggFuncKind::CountDistinct(_) => PartialAccum::CountDistinct(HashSet::new()),
            AggFuncKind::Sum(_) | AggFuncKind::Avg(_) | AggFuncKind::CombineAvg { .. } => {
                let average = !matches!(kind, AggFuncKind::Sum(_));
                if ty.is_integer() {
                    Self::Integer(IntegerTotals::default(), average)
                } else {
                    Self::Approximate { total: 0.0, count: 0, average }
                }
            }
            AggFuncKind::Min(_) => PartialAccum::Min(None),
            AggFuncKind::Max(_) => PartialAccum::Max(None),
        }
    }

    fn update(&mut self, val: &SqlValue, collation: Collation, weight: i64) -> Result<(), SqlError> {
        if val.is_null() { return Ok(()); }
        match self {
            PartialAccum::Count(c) => *c = c.checked_add(1).ok_or_else(aggregate_overflow)?,
            PartialAccum::CountDistinct(set) => {
                set.insert(SqlKey::from_sql_value(val, collation));
            }
            Self::Integer(state, _) => {
                let value = sql_as_i128(val).ok_or_else(aggregate_overflow)?;
                state.append(value, weight)?;
            }
            Self::Approximate { total, count, .. } => {
                *total += sql_as_f64(val).ok_or_else(aggregate_overflow)?;
                *count = count.checked_add(weight).ok_or_else(aggregate_overflow)?;
            }
            PartialAccum::Min(cur) => {
                let k = SqlKey::from_sql_value(val, collation);
                if cur.as_ref().is_none_or(|(ck, _)| &k < ck) {
                    *cur = Some((k, val.clone()));
                }
            }
            PartialAccum::Max(cur) => {
                let k = SqlKey::from_sql_value(val, collation);
                if cur.as_ref().is_none_or(|(ck, _)| &k > ck) {
                    *cur = Some((k, val.clone()));
                }
            }
        }
        Ok(())
    }

    fn merge(&mut self, other: Self) -> Result<(), SqlError> {
        match (self, other) {
            (PartialAccum::Count(a), PartialAccum::Count(b)) => *a = a.checked_add(b).ok_or_else(aggregate_overflow)?,
            (PartialAccum::CountDistinct(a), PartialAccum::CountDistinct(b)) => a.extend(b),
            (Self::Integer(a, _), Self::Integer(b, _)) => a.merge(b)?,
            (Self::Approximate { total, count, .. }, Self::Approximate { total: t, count: c, .. }) => {
                *total += t;
                *count = count.checked_add(c).ok_or_else(aggregate_overflow)?;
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
            _ => return Err(SqlError::internal("Mismatched partial aggregate states.")),
        }
        Ok(())
    }

    fn finalize(self, out_type: &SqlType) -> Result<SqlValue, SqlError> {
        Ok(match self {
            Self::Count(c) => out_type.checked_integer(c)?,
            Self::CountDistinct(set) => out_type.checked_integer(i64::try_from(set.len()).map_err(|_| aggregate_overflow())?)?,
            Self::Integer(state, average) => return state.result(out_type, average),
            Self::Approximate { total, count, average } => {
                if count == 0 { SqlValue::Null }
                else if average { SqlValue::Float(total / count as f64) }
                else { SqlValue::Float(total) }
            }
            PartialAccum::Min(v) | PartialAccum::Max(v) => {
                v.map(|(_, sv)| sv).unwrap_or(SqlValue::Null)
            }
        })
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

    let gb_collations: Vec<Collation> = group_by
        .iter()
        .map(|(ex, m)| {
            if let Some(slot) = in_schema.resolve_slot(ex) {
                in_schema.cols[slot].collation
            } else {
                m.collation
            }
        })
        .collect();
    let agg_collations: Vec<Collation> = aggs
        .iter()
        .map(|a| in_schema.aggregate_collation(&a.kind))
        .collect();

    type AggMap = HashMap<Vec<SqlKey>, (Vec<SqlValue>, Vec<PartialAccum>)>;

    let agg_chunk = |chunk: &[ExecRow]| -> Result<AggMap, SqlError> {
        let mut map: AggMap = HashMap::new();
        for row in chunk {
            let mut key = Vec::with_capacity(group_by.len());
            let mut gb_vals = Vec::with_capacity(group_by.len());
            for (gi, (ex, _)) in group_by.iter().enumerate() {
                let v = eval_expr(ex, row, &in_schema, vars)?;
                key.push(SqlKey::from_sql_value(&v, gb_collations[gi]));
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
                            *c = c.checked_add(1).ok_or_else(aggregate_overflow)?;
                        }
                    }
                    AggFuncKind::CombineAvg {
                        sum_expr,
                        count_expr,
                    } => {
                        let sv = eval_expr(sum_expr, row, &in_schema, vars)?;
                        let cv = eval_expr(count_expr, row, &in_schema, vars)?;
                        let c = sql_as_i128(&cv).and_then(|n| i64::try_from(n).ok())
                            .filter(|n| *n >= 0).ok_or_else(aggregate_overflow)?;
                        if c > 0 { entry.1[ai].update(&sv, agg_collations[ai], c)?; }
                    }
                    AggFuncKind::CountExpr(e)
                    | AggFuncKind::CountDistinct(e)
                    | AggFuncKind::Sum(e)
                    | AggFuncKind::Avg(e)
                    | AggFuncKind::Min(e)
                    | AggFuncKind::Max(e) => {
                        let v = eval_expr(e, row, &in_schema, vars)?;
                        if v.is_null() { vars.nulls.store(true, AtomicOrdering::Relaxed); }
                        entry.1[ai].update(&v, agg_collations[ai], 1)?;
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
                            for (dst, src) in target_accs.iter_mut().zip(accs) {
                                dst.merge(src)?;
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
    for (a, &collation) in aggs.iter().zip(&agg_collations) {
        out_schema_cols.push(RowColMeta {
            rel_idx: usize::MAX,
            alias_lower: String::new(),
            col_name: a.key.clone(),
            col_lower: a.key.to_ascii_lowercase(),
            sql_type: a.sql_type.clone(),
            nullable: a.nullable,
            collation,
        });
    }
    let out_schema = RowSchema::from_vec(out_schema_cols);

    let mut out_rows = Vec::with_capacity(final_map.len());
    for (_, (mut gvals, accs)) in final_map {
        for (acc, spec) in accs.into_iter().zip(aggs.iter()) {
            gvals.push(acc.finalize(&spec.sql_type)?);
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
    let collations: Vec<Collation> = order_by.iter().map(|ob| schema.col_collation(&ob.expr)).collect();
    let mut keys = Vec::with_capacity(rows.len());
    for row in rows {
        let mut ks = Vec::with_capacity(order_by.len());
        for (i, ob) in order_by.iter().enumerate() {
            let v = eval_expr(&ob.expr, row, schema, vars)?;
            ks.push(SqlKey::from_sql_value(&v, collations[i]));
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
    let prefix_collations: Vec<Collation> = prefix_exprs
        .iter()
        .map(|ob| schema.col_collation(&ob.expr))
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
            pkey.push(SqlKey::from_sql_value(&v, prefix_collations[i]));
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

    let collations: Vec<Collation> = order_by.iter().map(|ob| schema.col_collation(&ob.expr)).collect();
    let mut heap: BinaryHeap<TopNItem<'_>> = BinaryHeap::with_capacity(keep + 1);

    for (seq, row) in rows.into_iter().enumerate() {
        let mut keys = Vec::with_capacity(order_by.len());
        for (i, ob) in order_by.iter().enumerate() {
            let v = eval_expr(&ob.expr, &row, schema, vars)?;
            keys.push(SqlKey::from_sql_value(&v, collations[i]));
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



#[cfg(test)]
mod prefix_tests {
    use super::*;

    #[test]
    fn every_partition_preserves_integer_overflow_and_cancellation() {
        for (ty, hi, lo) in [
            (SqlType::Int, i128::from(i32::MAX), i128::from(i32::MIN)),
            (SqlType::BigInt, i128::from(i64::MAX), i128::from(i64::MIN)),
        ] {
            for (values, overflow) in [
                ([hi, 1, -1], true), ([lo, -1, 1], true),
                ([-1, hi, 1], false), ([1, lo, -1], false),
            ] {
                for cut in 0..=values.len() {
                    let mut left = IntegerTotals::default();
                    let mut right = IntegerTotals::default();
                    for &v in &values[..cut] { left.append(v, 1).unwrap(); }
                    for &v in &values[cut..] { right.append(v, 1).unwrap(); }
                    left.merge(right).unwrap();
                    for average in [true, false] {
                        let result = left.clone().result(&ty, average);
                        if overflow {
                            assert_eq!(result.unwrap_err().number, 8115);
                        } else {
                            let expected = values.iter().sum::<i128>() / if average { 3 } else { 1 };
                            assert_eq!(sql_as_i128(&result.unwrap()), Some(expected));
                        }
                    }
                }
            }
        }
    }
}
