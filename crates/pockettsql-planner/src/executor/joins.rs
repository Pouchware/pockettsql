use super::*;

pub(super) static SPILL_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) struct TempSpillDir(PathBuf);

impl TempSpillDir {
    fn new() -> Result<Self, SqlError> {
        let id = SPILL_DIR_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pockettsql_hash_spill_{}_{}",
            std::process::id(),
            id
        ));
        std::fs::create_dir_all(&dir).map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(Self(dir))
    }
}

impl Drop for TempSpillDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn approx_value_bytes(v: &SqlValue) -> usize {
    match v {
        SqlValue::String(s) => 24 + s.len(),
        SqlValue::Binary(b) => 24 + b.len(),
        SqlValue::Variant { value, .. } => 40 + approx_value_bytes(value),
        _ => 24,
    }
}

pub(super) fn approx_row_bytes(row: &[SqlValue]) -> usize {
    row.iter().map(approx_value_bytes).sum::<usize>() + 24
}

pub(super) fn write_sql_value_bin(w: &mut impl Write, v: &SqlValue) -> std::io::Result<()> {
    match v {
        SqlValue::Null => w.write_all(&[0]),
        SqlValue::Bit(b) => w.write_all(&[1, u8::from(*b)]),
        SqlValue::TinyInt(x) => w.write_all(&[2, *x]),
        SqlValue::SmallInt(x) => {
            w.write_all(&[3])?;
            w.write_all(&x.to_le_bytes())
        }
        SqlValue::Int(x) => {
            w.write_all(&[4])?;
            w.write_all(&x.to_le_bytes())
        }
        SqlValue::BigInt(x) => {
            w.write_all(&[5])?;
            w.write_all(&x.to_le_bytes())
        }
        SqlValue::Real(x) => {
            w.write_all(&[6])?;
            w.write_all(&x.to_le_bytes())
        }
        SqlValue::Float(x) => {
            w.write_all(&[7])?;
            w.write_all(&x.to_le_bytes())
        }
        SqlValue::Decimal(d) => {
            w.write_all(&[8, d.scale])?;
            w.write_all(&d.unscaled.to_le_bytes())
        }
        SqlValue::String(s) => {
            let b = s.as_bytes();
            w.write_all(&[9])?;
            w.write_all(&(b.len() as u32).to_le_bytes())?;
            w.write_all(b)
        }
        SqlValue::Binary(b) => {
            w.write_all(&[10])?;
            w.write_all(&(b.len() as u32).to_le_bytes())?;
            w.write_all(b)
        }
        SqlValue::Guid(g) => {
            w.write_all(&[11])?;
            w.write_all(g)
        }
        SqlValue::Date(d) => {
            w.write_all(&[12])?;
            w.write_all(&d.num_days_from_ce().to_le_bytes())
        }
        SqlValue::DateTime2(dt) => {
            w.write_all(&[13])?;
            w.write_all(&dt.and_utc().timestamp().to_le_bytes())?;
            w.write_all(&dt.and_utc().timestamp_subsec_nanos().to_le_bytes())
        }
        SqlValue::DateTimeOffset { dt, offset_minutes } => {
            w.write_all(&[14])?;
            w.write_all(&dt.and_utc().timestamp().to_le_bytes())?;
            w.write_all(&dt.and_utc().timestamp_subsec_nanos().to_le_bytes())?;
            w.write_all(&offset_minutes.to_le_bytes())
        }
        SqlValue::Variant { value, .. } => {
            w.write_all(&[15])?;
            write_sql_value_bin(w, value)
        }
    }
}

pub(super) fn read_sql_value_bin(r: &mut impl Read) -> std::io::Result<SqlValue> {
    let mut tag = [0u8; 1];
    r.read_exact(&mut tag)?;
    match tag[0] {
        0 => Ok(SqlValue::Null),
        1 => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            Ok(SqlValue::Bit(b[0] != 0))
        }
        2 => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            Ok(SqlValue::TinyInt(b[0]))
        }
        3 => {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)?;
            Ok(SqlValue::SmallInt(i16::from_le_bytes(b)))
        }
        4 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b)?;
            Ok(SqlValue::Int(i32::from_le_bytes(b)))
        }
        5 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            Ok(SqlValue::BigInt(i64::from_le_bytes(b)))
        }
        6 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b)?;
            Ok(SqlValue::Real(f32::from_le_bytes(b)))
        }
        7 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            Ok(SqlValue::Float(f64::from_le_bytes(b)))
        }
        8 => {
            let mut sc = [0u8; 1];
            let mut ub = [0u8; 16];
            r.read_exact(&mut sc)?;
            r.read_exact(&mut ub)?;
            Ok(SqlValue::Decimal(SqlDecimal {
                unscaled: i128::from_le_bytes(ub),
                scale: sc[0],
            }))
        }
        9 => {
            let mut lb = [0u8; 4];
            r.read_exact(&mut lb)?;
            let mut buf = vec![0u8; u32::from_le_bytes(lb) as usize];
            r.read_exact(&mut buf)?;
            Ok(SqlValue::String(
                String::from_utf8(buf).map_err(std::io::Error::other)?,
            ))
        }
        10 => {
            let mut lb = [0u8; 4];
            r.read_exact(&mut lb)?;
            let mut buf = vec![0u8; u32::from_le_bytes(lb) as usize];
            r.read_exact(&mut buf)?;
            Ok(SqlValue::Binary(buf))
        }
        11 => {
            let mut g = [0u8; 16];
            r.read_exact(&mut g)?;
            Ok(SqlValue::Guid(g))
        }
        12 => {
            let mut db = [0u8; 4];
            r.read_exact(&mut db)?;
            let d = NaiveDate::from_num_days_from_ce_opt(i32::from_le_bytes(db))
                .ok_or_else(|| std::io::Error::other("invalid spilled date"))?;
            Ok(SqlValue::Date(d))
        }
        13 => {
            let mut sb = [0u8; 8];
            let mut nb = [0u8; 4];
            r.read_exact(&mut sb)?;
            r.read_exact(&mut nb)?;
            let dt = DateTime::from_timestamp(i64::from_le_bytes(sb), u32::from_le_bytes(nb))
                .ok_or_else(|| std::io::Error::other("invalid spilled datetime2"))?
                .naive_utc();
            Ok(SqlValue::DateTime2(dt))
        }
        14 => {
            let mut sb = [0u8; 8];
            let mut nb = [0u8; 4];
            let mut ob = [0u8; 2];
            r.read_exact(&mut sb)?;
            r.read_exact(&mut nb)?;
            r.read_exact(&mut ob)?;
            let dt = DateTime::from_timestamp(i64::from_le_bytes(sb), u32::from_le_bytes(nb))
                .ok_or_else(|| std::io::Error::other("invalid spilled datetimeoffset"))?
                .naive_utc();
            Ok(SqlValue::DateTimeOffset {
                dt,
                offset_minutes: i16::from_le_bytes(ob),
            })
        }
        15 => {
            let value = read_sql_value_bin(r)?;
            let base_type = Box::new(value.default_type());
            Ok(SqlValue::Variant {
                base_type,
                value: Box::new(value),
            })
        }
        other => Err(std::io::Error::other(format!("unknown spill tag {other}"))),
    }
}

pub(super) fn write_row_bin(w: &mut impl Write, row: &[SqlValue]) -> Result<(), SqlError> {
    (|| -> std::io::Result<()> {
        w.write_all(&(row.len() as u32).to_le_bytes())?;
        for v in row {
            write_sql_value_bin(w, v)?;
        }
        Ok(())
    })()
    .map_err(|e| SqlError::internal(format!("hash spill write failed: {e}")))
}

pub(super) fn read_row_bin_opt(r: &mut impl Read) -> Result<Option<ExecRow>, SqlError> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(SqlError::internal(format!("hash spill read failed: {e}"))),
    }
    let cols = u32::from_le_bytes(len_buf) as usize;
    let mut row = Vec::with_capacity(cols);
    for _ in 0..cols {
        row.push(
            read_sql_value_bin(r)
                .map_err(|e| SqlError::internal(format!("hash spill read value failed: {e}")))?,
        );
    }
    Ok(Some(row))
}

pub(super) fn partition_of_keys(keys: &[SqlKey], num_batches: usize) -> usize {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    keys.hash(&mut h);
    (h.finish() as usize) % num_batches
}

pub(super) fn combine_hash_rows(p_row: &[SqlValue], b_row: &[SqlValue], build_right: bool) -> ExecRow {
    let mut combined = Vec::with_capacity(p_row.len() + b_row.len());
    if build_right {
        combined.extend(p_row.iter().cloned());
        combined.extend(b_row.iter().cloned());
    } else {
        combined.extend(b_row.iter().cloned());
        combined.extend(p_row.iter().cloned());
    }
    combined
}

pub(super) fn make_unmatched_probe_row(
    p_row: &[SqlValue],
    join_type: JoinOp,
    build_right: bool,
    l_width: usize,
    r_width: usize,
) -> ExecRow {
    if join_type == JoinOp::Anti {
        return p_row.to_vec();
    }
    let null_build_len = if build_right { r_width } else { l_width };
    let mut combined = Vec::with_capacity(l_width + r_width);
    if build_right {
        combined.extend(p_row.iter().cloned());
        combined.resize(l_width + null_build_len, SqlValue::Null);
    } else {
        combined.resize(null_build_len, SqlValue::Null);
        combined.extend(p_row.iter().cloned());
    }
    combined
}

pub(super) fn make_unmatched_build_row(
    b_row: ExecRow,
    build_right: bool,
    l_width: usize,
    r_width: usize,
) -> ExecRow {
    let null_probe_len = if build_right { l_width } else { r_width };
    let mut combined = Vec::with_capacity(l_width + r_width);
    if build_right {
        combined.resize(null_probe_len, SqlValue::Null);
        combined.extend(b_row);
    } else {
        combined.extend(b_row);
        combined.resize(l_width + null_probe_len, SqlValue::Null);
    }
    combined
}

pub(super) type EvalJoinKeys = Option<(Vec<SqlKey>, Option<SqlValue>)>;

pub(super) fn eval_join_keys_for_row(
    row: &[SqlValue],
    exprs: &[&Expr],
    collations: &[Collation],
    schema: &RowSchema,
    vars: &VarsSnapshot,
) -> Result<EvalJoinKeys, SqlError> {
    let mut keys = Vec::with_capacity(exprs.len());
    let mut first_val = None;
    for (ki, ex) in exprs.iter().enumerate() {
        let val = eval_expr(ex, row, schema, vars)?;
        let k = SqlKey::from_sql_value(&val, collations[ki]);
        if k.is_null() {
            return Ok(None);
        }
        if ki == 0 {
            first_val = Some(val);
        }
        keys.push(k);
    }
    Ok(Some((keys, first_val)))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn exec_hash_join(
    left: &PhysicalPlan,
    right: &PhysicalPlan,
    join_type: JoinOp,
    eq_keys: &[(Expr, Expr)],
    extra_preds: &[Expr],
    build_right: bool,
    inner_unique: bool,
    parallel: bool,
    workers: usize,
    push_minmax: bool,
    probe_mcv: &[SqlKey],
    conn: &Connection,
    vars: &VarsSnapshot,
    cfg: &PlannerConfig,
) -> Result<Vec<ExecRow>, SqlError> {
    let l_schema = RowSchema::from_vec(left.output_schema());
    let r_schema = RowSchema::from_vec(right.output_schema());
    let l_width = l_schema.len();
    let r_width = r_schema.len();

    let mut out_meta = left.output_schema();
    out_meta.extend(right.output_schema());
    let out_schema = RowSchema::from_vec(out_meta);

    let (build_plan, probe_plan, build_schema, probe_schema) = if build_right {
        (right, left, &r_schema, &l_schema)
    } else {
        (left, right, &l_schema, &r_schema)
    };

    let build_rows = execute_node(build_plan, conn, vars, cfg, None)?;

    // Short-circuit Inner / Semi join if build side is empty!
    if matches!(join_type, JoinOp::Inner | JoinOp::Cross | JoinOp::Semi) && build_rows.is_empty()
    {
        return Ok(Vec::new());
    }

    let build_exprs: Vec<&Expr> = eq_keys
        .iter()
        .map(|(le, re)| if build_right { re } else { le })
        .collect();
    let probe_exprs: Vec<&Expr> = eq_keys
        .iter()
        .map(|(le, re)| if build_right { le } else { re })
        .collect();
    let build_collations: Vec<Collation> = build_exprs.iter().map(|e| build_schema.col_collation(e)).collect();
    let probe_collations: Vec<Collation> = probe_exprs.iter().map(|e| probe_schema.col_collation(e)).collect();

    let is_semi = join_type == JoinOp::Semi;
    let is_anti = matches!(join_type, JoinOp::Anti | JoinOp::AntiNullPad);
    let probe_unmatched_emits = match join_type {
        JoinOp::Left | JoinOp::Anti | JoinOp::AntiNullPad => build_right,
        JoinOp::Right => !build_right,
        JoinOp::Full => true,
        JoinOp::Inner | JoinOp::Cross | JoinOp::Semi => false,
    };
    let build_unmatched_emits = match join_type {
        JoinOp::Left => !build_right,
        JoinOp::Right => build_right,
        JoinOp::Full => true,
        JoinOp::Inner | JoinOp::Cross | JoinOp::Semi | JoinOp::Anti | JoinOp::AntiNullPad => {
            false
        }
    };

    // PG 19 `nodeHash.c` #12: Switch to Grace Hash multi-batch spill + MCV `skewBucket` if build exceeds `work_mem`
    let build_bytes: usize = build_rows.iter().map(|r| approx_row_bytes(r)).sum();
    let work_mem = cfg.effective_work_mem_bytes();
    if build_bytes > work_mem && build_rows.len() >= 16 {
        let spill_dir = TempSpillDir::new()?;
        let num_batches = ((build_bytes / work_mem).saturating_mul(2)).clamp(4, 64);
        let skew_keys: HashSet<SqlKey> = probe_mcv
            .iter()
            .filter(|k| !k.is_null())
            .cloned()
            .collect();

        let mut skew_build_rows: Vec<ExecRow> = Vec::new();
        let mut skew_map: HashMap<SqlKey, Vec<usize>> = HashMap::new();
        let mut null_build_rows: Vec<ExecRow> = Vec::new();
        let mut build_counts = vec![0usize; num_batches];
        let mut build_writers: Vec<Option<BufWriter<File>>> =
            (0..num_batches).map(|_| None).collect();
        let mut min_val_opt: Option<(SqlKey, SqlValue)> = None;
        let mut max_val_opt: Option<(SqlKey, SqlValue)> = None;

        for b_row in build_rows {
            let Some((keys, first_val)) =
                eval_join_keys_for_row(&b_row, &build_exprs, &build_collations, build_schema, vars)?
            else {
                if build_unmatched_emits {
                    null_build_rows.push(b_row);
                }
                continue;
            };
            if push_minmax && let Some(fv) = first_val {
                let fk = &keys[0];
                if min_val_opt.as_ref().is_none_or(|(mk, _)| fk < mk) {
                    min_val_opt = Some((fk.clone(), fv.clone()));
                }
                if max_val_opt.as_ref().is_none_or(|(xk, _)| fk > xk) {
                    max_val_opt = Some((fk.clone(), fv));
                }
            }
            if keys.len() == 1 && skew_keys.contains(&keys[0]) {
                let idx = skew_build_rows.len();
                skew_map.entry(keys[0].clone()).or_default().push(idx);
                skew_build_rows.push(b_row);
            } else {
                let b = partition_of_keys(&keys, num_batches);
                if build_writers[b].is_none() {
                    let f = File::create(spill_dir.0.join(format!("build_{b}.bin")))
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    build_writers[b] = Some(BufWriter::new(f));
                }
                if let Some(w) = &mut build_writers[b] {
                    write_row_bin(w, &b_row)?;
                    build_counts[b] += 1;
                }
            }
        }
        for w in build_writers.into_iter().flatten() {
            let mut w = w;
            w.flush().map_err(|e| SqlError::internal(e.to_string()))?;
        }

        let dyn_range = if push_minmax
            && let (Some((_, mn)), Some((_, mx)), Some(Expr::CompoundIdent(parts))) =
                (min_val_opt, max_val_opt, probe_exprs.first().copied())
        {
            parts.last().map(|col| DynamicRangeFilter {
                col_lower: col.to_ascii_lowercase(),
                min_val: mn,
                max_val: mx,
            })
        } else {
            None
        };

        let probe_rows = execute_node(probe_plan, conn, vars, cfg, dyn_range.as_ref())?;
        let mut skew_matched = if build_unmatched_emits {
            vec![false; skew_build_rows.len()]
        } else {
            Vec::new()
        };
        let mut out = Vec::new();
        let mut probe_counts = vec![0usize; num_batches];
        let mut probe_writers: Vec<Option<BufWriter<File>>> =
            (0..num_batches).map(|_| None).collect();

        for p_row in probe_rows {
            let Some((p_keys, _)) =
                eval_join_keys_for_row(&p_row, &probe_exprs, &probe_collations, probe_schema, vars)?
            else {
                if probe_unmatched_emits {
                    out.push(make_unmatched_probe_row(
                        &p_row,
                        join_type,
                        build_right,
                        l_width,
                        r_width,
                    ));
                }
                continue;
            };

            if p_keys.len() == 1 && skew_keys.contains(&p_keys[0]) {
                let mut matched_any = false;
                if let Some(b_indices) = skew_map.get(&p_keys[0]) {
                    for &b_idx in b_indices {
                        let combined = combine_hash_rows(&p_row, &skew_build_rows[b_idx], build_right);
                        let mut pred_ok = true;
                        for ep in extra_preds {
                            if !eval_predicate(ep, &combined, &out_schema, vars)? {
                                pred_ok = false;
                                break;
                            }
                        }
                        if pred_ok {
                            matched_any = true;
                            if build_unmatched_emits {
                                skew_matched[b_idx] = true;
                            }
                            if is_semi {
                                out.push(p_row.clone());
                                break;
                            } else if is_anti {
                                break;
                            } else {
                                out.push(combined);
                                if inner_unique {
                                    break;
                                }
                            }
                        }
                    }
                }
                if !matched_any && probe_unmatched_emits {
                    out.push(make_unmatched_probe_row(
                        &p_row,
                        join_type,
                        build_right,
                        l_width,
                        r_width,
                    ));
                }
            } else {
                let b = partition_of_keys(&p_keys, num_batches);
                if build_counts[b] == 0 {
                    if probe_unmatched_emits {
                        out.push(make_unmatched_probe_row(
                            &p_row,
                            join_type,
                            build_right,
                            l_width,
                            r_width,
                        ));
                    }
                } else {
                    if probe_writers[b].is_none() {
                        let f = File::create(spill_dir.0.join(format!("probe_{b}.bin")))
                            .map_err(|e| SqlError::internal(e.to_string()))?;
                        probe_writers[b] = Some(BufWriter::new(f));
                    }
                    if let Some(w) = &mut probe_writers[b] {
                        write_row_bin(w, &p_row)?;
                        probe_counts[b] += 1;
                    }
                }
            }
        }
        for w in probe_writers.into_iter().flatten() {
            let mut w = w;
            w.flush().map_err(|e| SqlError::internal(e.to_string()))?;
        }

        // Probe spilled batches one partition at a time inside `work_mem`
        for b in 0..num_batches {
            if build_counts[b] == 0 {
                continue;
            }
            let b_file = File::open(spill_dir.0.join(format!("build_{b}.bin")))
                .map_err(|e| SqlError::internal(e.to_string()))?;
            let mut b_reader = BufReader::new(b_file);
            let mut b_rows = Vec::with_capacity(build_counts[b]);
            while let Some(r) = read_row_bin_opt(&mut b_reader)? {
                b_rows.push(r);
            }

            if probe_counts[b] == 0 {
                if build_unmatched_emits {
                    for br in b_rows {
                        out.push(make_unmatched_build_row(br, build_right, l_width, r_width));
                    }
                }
                continue;
            }

            let mut b_map: HashMap<Vec<SqlKey>, Vec<usize>> = HashMap::with_capacity(b_rows.len());
            for (idx, br) in b_rows.iter().enumerate() {
                if let Some((keys, _)) =
                    eval_join_keys_for_row(br, &build_exprs, &build_collations, build_schema, vars)?
                {
                    b_map.entry(keys).or_default().push(idx);
                }
            }
            let mut b_matched = if build_unmatched_emits {
                vec![false; b_rows.len()]
            } else {
                Vec::new()
            };

            let p_file = File::open(spill_dir.0.join(format!("probe_{b}.bin")))
                .map_err(|e| SqlError::internal(e.to_string()))?;
            let mut p_reader = BufReader::new(p_file);
            while let Some(p_row) = read_row_bin_opt(&mut p_reader)? {
                let mut matched_any = false;
                if let Some((p_keys, _)) =
                    eval_join_keys_for_row(&p_row, &probe_exprs, &probe_collations, probe_schema, vars)?
                    && let Some(b_indices) = b_map.get(&p_keys)
                {
                    for &b_idx in b_indices {
                        let combined = combine_hash_rows(&p_row, &b_rows[b_idx], build_right);
                        let mut pred_ok = true;
                        for ep in extra_preds {
                            if !eval_predicate(ep, &combined, &out_schema, vars)? {
                                pred_ok = false;
                                break;
                            }
                        }
                        if pred_ok {
                            matched_any = true;
                            if build_unmatched_emits {
                                b_matched[b_idx] = true;
                            }
                            if is_semi {
                                out.push(p_row.clone());
                                break;
                            } else if is_anti {
                                break;
                            } else {
                                out.push(combined);
                                if inner_unique {
                                    break;
                                }
                            }
                        }
                    }
                }
                if !matched_any && probe_unmatched_emits {
                    out.push(make_unmatched_probe_row(
                        &p_row,
                        join_type,
                        build_right,
                        l_width,
                        r_width,
                    ));
                }
            }

            if build_unmatched_emits {
                for (b_idx, br) in b_rows.into_iter().enumerate() {
                    if !b_matched[b_idx] {
                        out.push(make_unmatched_build_row(br, build_right, l_width, r_width));
                    }
                }
            }
        }

        if build_unmatched_emits {
            for (b_idx, br) in skew_build_rows.into_iter().enumerate() {
                if !skew_matched[b_idx] {
                    out.push(make_unmatched_build_row(br, build_right, l_width, r_width));
                }
            }
            for br in null_build_rows {
                out.push(make_unmatched_build_row(br, build_right, l_width, r_width));
            }
        }
        return Ok(out);
    }

    // Zero-overhead in-memory Hash Join fast path
    let mut map: HashMap<Vec<SqlKey>, Vec<usize>> = HashMap::with_capacity(build_rows.len());
    let mut min_val_opt: Option<(SqlKey, SqlValue)> = None;
    let mut max_val_opt: Option<(SqlKey, SqlValue)> = None;

    for (idx, row) in build_rows.iter().enumerate() {
        let Some((keys, first_val)) =
            eval_join_keys_for_row(row, &build_exprs, &build_collations, build_schema, vars)?
        else {
            continue;
        };
        if push_minmax && let Some(fv) = first_val {
            let fk = &keys[0];
            if min_val_opt.as_ref().is_none_or(|(mk, _)| fk < mk) {
                min_val_opt = Some((fk.clone(), fv.clone()));
            }
            if max_val_opt.as_ref().is_none_or(|(xk, _)| fk > xk) {
                max_val_opt = Some((fk.clone(), fv));
            }
        }
        map.entry(keys).or_default().push(idx);
    }

    let dyn_range = if push_minmax
        && let (Some((_, mn)), Some((_, mx)), Some(Expr::CompoundIdent(parts))) =
            (min_val_opt, max_val_opt, probe_exprs.first().copied())
    {
        parts.last().map(|col| DynamicRangeFilter {
            col_lower: col.to_ascii_lowercase(),
            min_val: mn,
            max_val: mx,
        })
    } else {
        None
    };

    let probe_rows = execute_node(probe_plan, conn, vars, cfg, dyn_range.as_ref())?;

    let build_matched: Vec<AtomicBool> = if build_unmatched_emits {
        (0..build_rows.len()).map(|_| AtomicBool::new(false)).collect()
    } else {
        Vec::new()
    };

    let probe_chunk = |chunk: &[ExecRow]| -> Result<Vec<ExecRow>, SqlError> {
        let mut local = Vec::with_capacity(chunk.len());

        for p_row in chunk {
            let mut matched_any = false;
            if let Some((p_keys, _)) =
                eval_join_keys_for_row(p_row, &probe_exprs, &probe_collations, probe_schema, vars)?
                && let Some(b_indices) = map.get(&p_keys)
            {
                for &b_idx in b_indices {
                    let combined = combine_hash_rows(p_row, &build_rows[b_idx], build_right);
                    let mut pred_ok = true;
                    for ep in extra_preds {
                        if !eval_predicate(ep, &combined, &out_schema, vars)? {
                            pred_ok = false;
                            break;
                        }
                    }
                    if pred_ok {
                        matched_any = true;
                        if build_unmatched_emits {
                            build_matched[b_idx].store(true, AtomicOrdering::Relaxed);
                        }
                        if is_semi {
                            local.push(p_row.clone());
                            break;
                        } else if is_anti {
                            break;
                        } else {
                            local.push(combined);
                            if inner_unique {
                                break;
                            }
                        }
                    }
                }
            }

            if !matched_any && probe_unmatched_emits {
                local.push(make_unmatched_probe_row(
                    p_row,
                    join_type,
                    build_right,
                    l_width,
                    r_width,
                ));
            }
        }
        Ok(local)
    };

    let mut out = if parallel && probe_rows.len() >= 1024 && workers > 1 {
        let chunk_sz = probe_rows.len().div_ceil(workers);
        let parts: Vec<Result<Vec<ExecRow>, SqlError>> = std::thread::scope(|s| {
            let handles: Vec<_> = probe_rows
                .chunks(chunk_sz)
                .map(|ch| s.spawn(|| probe_chunk(ch)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(SqlError::internal("hash join worker panicked")))
                })
                .collect()
        });
        let mut all = Vec::new();
        for p in parts {
            all.extend(p?);
        }
        all
    } else {
        probe_chunk(&probe_rows)?
    };

    if build_unmatched_emits {
        for (b_idx, b_row) in build_rows.into_iter().enumerate() {
            if !build_matched[b_idx].load(AtomicOrdering::Relaxed) {
                out.push(make_unmatched_build_row(b_row, build_right, l_width, r_width));
            }
        }
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn exec_merge_join(
    left: &PhysicalPlan,
    right: &PhysicalPlan,
    join_type: JoinOp,
    eq_keys: &[(Expr, Expr, bool)],
    extra_preds: &[Expr],
    inner_unique: bool,
    conn: &Connection,
    vars: &VarsSnapshot,
    cfg: &PlannerConfig,
) -> Result<Vec<ExecRow>, SqlError> {
    let l_schema = RowSchema::from_vec(left.output_schema());
    let r_schema = RowSchema::from_vec(right.output_schema());
    let l_width = l_schema.len();
    let r_width = r_schema.len();
    let mut out_meta = left.output_schema();
    out_meta.extend(right.output_schema());
    let out_schema = RowSchema::from_vec(out_meta);

    let l_rows = execute_node(left, conn, vars, cfg, None)?;
    let r_rows = execute_node(right, conn, vars, cfg, None)?;

    let extract_keys = |rows: &[ExecRow], schema: &RowSchema, is_left: bool| -> Result<Vec<Option<Vec<SqlKey>>>, SqlError> {
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let mut ks = Vec::with_capacity(eq_keys.len());
            let mut has_null = false;
            for (le, re, _) in eq_keys {
                let ex = if is_left { le } else { re };
                let collation = schema.col_collation(ex);
                let val = eval_expr(ex, row, schema, vars)?;
                let k = SqlKey::from_sql_value(&val, collation);
                if k.is_null() {
                    has_null = true;
                    break;
                }
                ks.push(k);
            }
            out.push(if has_null { None } else { Some(ks) });
        }
        Ok(out)
    };

    let l_keys = extract_keys(&l_rows, &l_schema, true)?;
    let r_keys = extract_keys(&r_rows, &r_schema, false)?;

    let is_semi = join_type == JoinOp::Semi;
    let is_anti = matches!(join_type, JoinOp::Anti | JoinOp::AntiNullPad);
    let emit_left_null = matches!(
        join_type,
        JoinOp::Left | JoinOp::Full | JoinOp::Anti | JoinOp::AntiNullPad
    );
    let emit_right_null = matches!(join_type, JoinOp::Right | JoinOp::Full);

    let push_unmatched_left = |out: &mut Vec<ExecRow>, l_row: &ExecRow| {
        if join_type == JoinOp::Anti {
            out.push(l_row.clone());
        } else if emit_left_null {
            let mut combined = l_row.clone();
            combined.resize(l_width + r_width, SqlValue::Null);
            out.push(combined);
        }
    };

    let cmp_key_vecs = |a: &[SqlKey], b: &[SqlKey]| -> Ordering {
        for (i, (ka, kb)) in a.iter().zip(b.iter()).enumerate() {
            let asc = eq_keys.get(i).map(|t| t.2).unwrap_or(true);
            let ord = if asc { ka.cmp(kb) } else { ka.cmp(kb).reverse() };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    };

    let mut out = Vec::new();
    let mut li = 0usize;
    let mut ri = 0usize;

    // NULLs sort first in ascending SQL order and never equate
    while li < l_rows.len() && l_keys[li].is_none() {
        push_unmatched_left(&mut out, &l_rows[li]);
        li += 1;
    }
    while ri < r_rows.len() && r_keys[ri].is_none() {
        if emit_right_null {
            let mut combined = vec![SqlValue::Null; l_width];
            combined.extend(r_rows[ri].iter().cloned());
            out.push(combined);
        }
        ri += 1;
    }

    while li < l_rows.len() && ri < r_rows.len() {
        let Some(lk) = &l_keys[li] else {
            push_unmatched_left(&mut out, &l_rows[li]);
            li += 1;
            continue;
        };
        let Some(rk) = &r_keys[ri] else {
            if emit_right_null {
                let mut combined = vec![SqlValue::Null; l_width];
                combined.extend(r_rows[ri].iter().cloned());
                out.push(combined);
            }
            ri += 1;
            continue;
        };

        match cmp_key_vecs(lk, rk) {
            Ordering::Less => {
                push_unmatched_left(&mut out, &l_rows[li]);
                li += 1;
            }
            Ordering::Greater => {
                if emit_right_null {
                    let mut combined = vec![SqlValue::Null; l_width];
                    combined.extend(r_rows[ri].iter().cloned());
                    out.push(combined);
                }
                ri += 1;
            }
            Ordering::Equal => {
                let mut l_end = li + 1;
                while l_end < l_rows.len()
                    && l_keys[l_end]
                        .as_ref()
                        .is_some_and(|k| cmp_key_vecs(k, lk) == Ordering::Equal)
                {
                    l_end += 1;
                }
                let mut r_end = ri + 1;
                while r_end < r_rows.len()
                    && r_keys[r_end]
                        .as_ref()
                        .is_some_and(|k| cmp_key_vecs(k, rk) == Ordering::Equal)
                {
                    r_end += 1;
                }

                let mut r_matched = vec![false; r_end - ri];
                for l_row in l_rows.iter().take(l_end).skip(li) {
                    let mut l_any = false;
                    for (r_off, r_pos) in (ri..r_end).enumerate() {
                        let mut combined = Vec::with_capacity(l_width + r_width);
                        combined.extend(l_row.iter().cloned());
                        combined.extend(r_rows[r_pos].iter().cloned());
                        let mut ok = true;
                        for ep in extra_preds {
                            if !eval_predicate(ep, &combined, &out_schema, vars)? {
                                ok = false;
                                break;
                            }
                        }
                        if ok {
                            l_any = true;
                            r_matched[r_off] = true;
                            if is_semi {
                                out.push(l_row.clone());
                                break;
                            } else if is_anti {
                                break;
                            } else {
                                out.push(combined);
                                if inner_unique {
                                    break;
                                }
                            }
                        }
                    }
                    if !l_any {
                        push_unmatched_left(&mut out, l_row);
                    }
                }
                if emit_right_null {
                    for (r_off, r_pos) in (ri..r_end).enumerate() {
                        if !r_matched[r_off] {
                            let mut combined = vec![SqlValue::Null; l_width];
                            combined.extend(r_rows[r_pos].iter().cloned());
                            out.push(combined);
                        }
                    }
                }
                li = l_end;
                ri = r_end;
            }
        }
    }

    while li < l_rows.len() {
        push_unmatched_left(&mut out, &l_rows[li]);
        li += 1;
    }
    while ri < r_rows.len() {
        if emit_right_null {
            let mut combined = vec![SqlValue::Null; l_width];
            combined.extend(r_rows[ri].iter().cloned());
            out.push(combined);
        }
        ri += 1;
    }

    Ok(out)
}

pub(super) struct MemoizeLru {
    map: HashMap<Vec<SqlKey>, (u64, Vec<ExecRow>)>,
    tick: u64,
    max_entries: usize,
}

impl MemoizeLru {
    fn new(max_entries: usize) -> Self {
        Self {
            map: HashMap::with_capacity(max_entries.min(4096)),
            tick: 0,
            max_entries: max_entries.max(16),
        }
    }

    fn get(&mut self, k: &[SqlKey]) -> Option<&[ExecRow]> {
        self.tick += 1;
        let t = self.tick;
        if let Some(entry) = self.map.get_mut(k) {
            entry.0 = t;
            Some(&entry.1)
        } else {
            None
        }
    }

    fn insert(&mut self, k: Vec<SqlKey>, rows: Vec<ExecRow>) {
        if self.map.len() >= self.max_entries
            && !self.map.contains_key(&k)
            && let Some(evict_k) = self
                .map
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(ek, _)| ek.clone())
        {
            self.map.remove(&evict_k);
        }
        self.tick += 1;
        self.map.insert(k, (self.tick, rows));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn exec_nested_loop_memoize(
    left: &PhysicalPlan,
    memo_child: &PhysicalPlan,
    cache_keys: &[Expr],
    inner_keys: &[String],
    max_entries: usize,
    join_type: JoinOp,
    extra_preds: &[Expr],
    inner_unique: bool,
    conn: &Connection,
    vars: &VarsSnapshot,
    cfg: &PlannerConfig,
) -> Result<Vec<ExecRow>, SqlError> {
    let l_schema = RowSchema::from_vec(left.output_schema());
    let r_schema = RowSchema::from_vec(memo_child.output_schema());
    let l_width = l_schema.len();
    let r_width = r_schema.len();
    let mut out_meta = left.output_schema();
    out_meta.extend(memo_child.output_schema());
    let out_schema = RowSchema::from_vec(out_meta);

    let l_rows = execute_node(left, conn, vars, cfg, None)?;
    let key_collations: Vec<Collation> = cache_keys.iter().map(|e| l_schema.col_collation(e)).collect();

    // Check if inner can be probed directly via parameterized SQLite point lookup (exact integer keys)
    let int_scan_spec: Option<(&RelScanSpec, String, Vec<rusqlite::types::Value>)> = match memo_child {
        PhysicalPlan::SeqScan { rel, .. } | PhysicalPlan::IndexSeek { rel, .. } => {
            let all_int_cols: Option<Vec<String>> = inner_keys
                .iter()
                .map(|ik| {
                    rel.table_meta
                        .columns
                        .iter()
                        .find(|c| {
                            c.name.eq_ignore_ascii_case(ik)
                                && matches!(
                                    c.sql_type,
                                    SqlType::Bit
                                        | SqlType::TinyInt
                                        | SqlType::SmallInt
                                        | SqlType::Int
                                        | SqlType::BigInt
                                )
                        })
                        .map(|c| c.name.clone())
                })
                .collect();
            all_int_cols.map(|cols| {
                let select_cols: Vec<String> = rel
                    .needed_cols
                    .iter()
                    .map(|(n, _, _, _)| sqlite_ident(n))
                    .collect();
                let (mut base_clauses, base_params) = translate_simple_sqlite_filter(rel, vars, None);
                for c in cols {
                    base_clauses.push(format!("{} = ?", sqlite_ident(&c)));
                }
                let sql = format!(
                    "SELECT {} FROM {} WHERE {}",
                    select_cols.join(", "),
                    sqlite_ident(&rel.table_meta.physical_name),
                    base_clauses.join(" AND ")
                );
                (rel, sql, base_params)
            })
        }
        _ => None,
    };

    // Pre-index fallback map when inner key is non-integer or child isn't a direct base scan
    let mut fallback_index: Option<HashMap<Vec<SqlKey>, Vec<ExecRow>>> = None;
    let mut cache = MemoizeLru::new(max_entries);

    let is_semi = join_type == JoinOp::Semi;
    let is_anti = matches!(join_type, JoinOp::Anti | JoinOp::AntiNullPad);
    let emit_left_null = matches!(
        join_type,
        JoinOp::Left | JoinOp::Anti | JoinOp::AntiNullPad
    );

    let mut out = Vec::new();
    for l_row in &l_rows {
        let mut l_vals = Vec::with_capacity(cache_keys.len());
        let mut l_keys = Vec::with_capacity(cache_keys.len());
        let mut has_null = false;
        for (ki, ex) in cache_keys.iter().enumerate() {
            let v = eval_expr(ex, l_row, &l_schema, vars)?;
            let k = SqlKey::from_sql_value(&v, key_collations[ki]);
            if k.is_null() {
                has_null = true;
                break;
            }
            l_vals.push(v);
            l_keys.push(k);
        }

        let matched_rows: Vec<ExecRow> = if has_null {
            Vec::new()
        } else if let Some(cached) = cache.get(&l_keys) {
            cached.to_vec()
        } else {
            let fetched = if let Some((rel, sql, base_params)) = &int_scan_spec
                && l_vals.iter().all(|v| {
                    matches!(
                        v,
                        SqlValue::Bit(_)
                            | SqlValue::TinyInt(_)
                            | SqlValue::SmallInt(_)
                            | SqlValue::Int(_)
                            | SqlValue::BigInt(_)
                    )
                })
            {
                let mut params = base_params.clone();
                for v in &l_vals {
                    params.push(sql_value_to_sqlite_param(v));
                }
                scan_sqlite_conn(conn, sql, &params, rel, &r_schema, vars)?
            } else {
                let idx_map = match &fallback_index {
                    Some(m) => m,
                    None => {
                        let all_r = execute_node(memo_child, conn, vars, cfg, None)?;
                        let r_key_slots: Vec<(usize, Collation)> = inner_keys
                            .iter()
                            .filter_map(|ik| {
                                let low = ik.to_ascii_lowercase();
                                r_schema
                                    .cols
                                    .iter()
                                    .position(|m| m.col_lower == low)
                                    .map(|s| (s, r_schema.cols[s].collation))
                            })
                            .collect();
                        let mut built: HashMap<Vec<SqlKey>, Vec<ExecRow>> = HashMap::new();
                        for r in all_r {
                            let mut rk = Vec::with_capacity(r_key_slots.len());
                            let mut ok = r_key_slots.len() == inner_keys.len();
                            for &(slot, collation) in &r_key_slots {
                                let k = SqlKey::from_sql_value(&r[slot], collation);
                                if k.is_null() {
                                    ok = false;
                                    break;
                                }
                                rk.push(k);
                            }
                            if ok {
                                built.entry(rk).or_default().push(r);
                            }
                        }
                        fallback_index = Some(built);
                        fallback_index.as_ref().expect("just initialized")
                    }
                };
                idx_map.get(&l_keys).cloned().unwrap_or_default()
            };
            cache.insert(l_keys, fetched.clone());
            fetched
        };

        let mut any = false;
        for r_row in &matched_rows {
            let mut combined = Vec::with_capacity(l_width + r_width);
            combined.extend(l_row.iter().cloned());
            combined.extend(r_row.iter().cloned());
            let mut ok = true;
            for p in extra_preds {
                if !eval_predicate(p, &combined, &out_schema, vars)? {
                    ok = false;
                    break;
                }
            }
            if ok {
                any = true;
                if is_semi {
                    out.push(l_row.clone());
                    break;
                } else if is_anti {
                    break;
                } else {
                    out.push(combined);
                    if inner_unique {
                        break;
                    }
                }
            }
        }
        if !any && emit_left_null {
            if join_type == JoinOp::Anti {
                out.push(l_row.clone());
            } else {
                let mut combined = l_row.clone();
                combined.resize(l_width + r_width, SqlValue::Null);
                out.push(combined);
            }
        }
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn exec_nested_loop(
    left: &PhysicalPlan,
    right: &PhysicalPlan,
    join_type: JoinOp,
    extra_preds: &[Expr],
    inner_unique: bool,
    conn: &Connection,
    vars: &VarsSnapshot,
    cfg: &PlannerConfig,
) -> Result<Vec<ExecRow>, SqlError> {
    if let PhysicalPlan::Memoize {
        child,
        cache_keys,
        inner_keys,
        max_entries,
        ..
    } = right
    {
        return exec_nested_loop_memoize(
            left,
            child,
            cache_keys,
            inner_keys,
            *max_entries,
            join_type,
            extra_preds,
            inner_unique,
            conn,
            vars,
            cfg,
        );
    }
    let l_schema = RowSchema::from_vec(left.output_schema());
    let r_schema = RowSchema::from_vec(right.output_schema());
    let l_width = l_schema.len();
    let r_width = r_schema.len();
    let mut out_meta = left.output_schema();
    out_meta.extend(right.output_schema());
    let out_schema = RowSchema::from_vec(out_meta);

    let l_rows = execute_node(left, conn, vars, cfg, None)?;
    let r_rows = execute_node(right, conn, vars, cfg, None)?;

    let is_semi = join_type == JoinOp::Semi;
    let is_anti = matches!(join_type, JoinOp::Anti | JoinOp::AntiNullPad);
    let emit_left_null = matches!(
        join_type,
        JoinOp::Left | JoinOp::Full | JoinOp::Anti | JoinOp::AntiNullPad
    );
    let emit_right_null = matches!(join_type, JoinOp::Right | JoinOp::Full);
    let mut r_matched = if emit_right_null {
        vec![false; r_rows.len()]
    } else {
        Vec::new()
    };

    let mut out = Vec::new();
    for l_row in &l_rows {
        let mut any = false;
        for (ri, r_row) in r_rows.iter().enumerate() {
            let mut combined = Vec::with_capacity(l_width + r_width);
            combined.extend(l_row.iter().cloned());
            combined.extend(r_row.iter().cloned());
            let mut ok = true;
            for p in extra_preds {
                if !eval_predicate(p, &combined, &out_schema, vars)? {
                    ok = false;
                    break;
                }
            }
            if ok {
                any = true;
                if emit_right_null {
                    r_matched[ri] = true;
                }
                if is_semi {
                    out.push(l_row.clone());
                    break;
                } else if is_anti {
                    break;
                } else {
                    out.push(combined);
                    if inner_unique {
                        break;
                    }
                }
            }
        }
        if !any && emit_left_null {
            if join_type == JoinOp::Anti {
                out.push(l_row.clone());
            } else {
                let mut combined = l_row.clone();
                combined.resize(l_width + r_width, SqlValue::Null);
                out.push(combined);
            }
        }
    }

    if emit_right_null {
        for (ri, r_row) in r_rows.into_iter().enumerate() {
            if !r_matched[ri] {
                let mut combined = vec![SqlValue::Null; l_width];
                combined.extend(r_row);
                out.push(combined);
            }
        }
    }

    Ok(out)
}

