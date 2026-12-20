use super::analysis::*;
use super::expr_resolve::*;
use super::*;

#[derive(Debug, Clone)]
pub(super) struct JoinEdge {
    pub(super) right_rel: usize,
    pub(super) join_op: JoinOp,
    pub(super) hint: Option<JoinHint>,
    pub(super) eq_keys: Vec<(usize, String, usize, String)>, // (rel_a, col_a, rel_b, col_b)
    pub(super) extra_preds: Vec<Expr>,
}

pub(super) fn eval_const_usize(expr: &Expr, vars: &dyn SessionVarsView) -> Option<usize> {
    match expr {
        Expr::Int(s) => usize::try_from(s.parse::<i64>().ok()?).ok(),
        Expr::Var(v) => match vars.get_var(v)?.1 {
            SqlValue::Int(i) => usize::try_from(i).ok(),
            SqlValue::BigInt(i) => usize::try_from(i).ok(),
            SqlValue::SmallInt(i) => usize::try_from(i).ok(),
            SqlValue::TinyInt(i) => Some(i as usize),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn index_pages_fetched(tuples_fetched: f64, pages: f64, total_table_pages: f64) -> f64 {
    let t = pages.max(1.0);
    let total_pages = (total_table_pages + 1.0).max(t);
    let mut b = EFFECTIVE_CACHE_SIZE_PAGES * t / total_pages;
    if b <= 1.0 {
        b = 1.0;
    } else {
        b = b.ceil();
    }
    let fetched = if t <= b {
        ((2.0 * t * tuples_fetched) / (2.0 * t + tuples_fetched)).min(t)
    } else {
        let lim = (2.0 * t * b) / (2.0 * t - b);
        if tuples_fetched <= lim {
            (2.0 * t * tuples_fetched) / (2.0 * t + tuples_fetched)
        } else {
            b + (tuples_fetched - lim) * (t - b) / t
        }
    };
    fetched.ceil().min(t)
}

pub(super) fn build_single_rel_paths(
    rel: &RelScanSpec,
    vars: &dyn SessionVarsView,
    cfg: &PlannerConfig,
) -> Vec<PhysicalPlan> {
    let total_rows = (rel.stats.row_count as f64).max(1.0);
    let pages = (rel.stats.page_count as f64).max(1.0);
    let est_rows = (total_rows * rel.selectivity).max(1.0);

    let mut paths = Vec::new();

    // 1. Sequential Scan
    let seq_cost = Cost {
        startup: 0.0,
        total: pages * SEQ_PAGE_COST + total_rows * CPU_TUPLE_COST + est_rows * CPU_OPERATOR_COST,
        rows: est_rows,
    };
    paths.push(PhysicalPlan::SeqScan {
        rel: rel.clone(),
        est_rows,
        cost: seq_cost,
        pathkeys: Vec::new(),
    });

    // 2. Parallel Sequential Scan (only when on-disk WAL + trancount == 0 + enough rows or MAXDOP > 1)
    let workers = cfg.effective_workers();
    let par_threshold = if cfg.maxdop > 1 { 512.0 } else { PARALLEL_SCAN_MIN_ROWS };
    if cfg.allow_parallel_disk() && workers > 1 && total_rows >= par_threshold {
        let par_factor = (workers as f64).min(6.0) * 0.85;
        let par_cost = Cost {
            startup: PARALLEL_SETUP_COST,
            total: PARALLEL_SETUP_COST
                + (pages * SEQ_PAGE_COST + total_rows * CPU_TUPLE_COST) / par_factor
                + est_rows * PARALLEL_TUPLE_COST,
            rows: est_rows,
        };
        add_path(
            &mut paths,
            PhysicalPlan::ParallelSeqScan {
                rel: rel.clone(),
                workers,
                est_rows,
                cost: par_cost,
            },
        );
    }

    // 3. Index Seek candidates
    let mut alias_set = HashSet::new();
    alias_set.insert(rel.alias_lower.clone());

    for idx in &rel.indexes {
        if idx.columns.is_empty() {
            continue;
        }
        let mut eq_preds = Vec::new();
        let mut range_preds = Vec::new();
        let mut matched_exprs = Vec::new();

        for key_col in &idx.columns {
            let key_low = key_col.to_ascii_lowercase();
            let mut found_eq = false;
            for f in &rel.base_filters {
                if let Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left,
                    right,
                } = f
                {
                    if let Some((_, c)) = extract_col_ref(left)
                        && c.eq_ignore_ascii_case(&key_low)
                        && is_const_literal(right)
                    {
                        eq_preds.push((key_low.clone(), right.as_ref().clone()));
                        matched_exprs.push(f.clone());
                        found_eq = true;
                        break;
                    } else if let Some((_, c)) = extract_col_ref(right)
                        && c.eq_ignore_ascii_case(&key_low)
                        && is_const_literal(left)
                    {
                        eq_preds.push((key_low.clone(), left.as_ref().clone()));
                        matched_exprs.push(f.clone());
                        found_eq = true;
                        break;
                    }
                }
            }
            if !found_eq {
                // Check trailing range on this prefix column
                for f in &rel.base_filters {
                    if let Expr::BinaryOp { op, left, right } = f
                        && matches!(
                            op,
                            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
                        )
                    {
                        if let Some((_, c)) = extract_col_ref(left)
                            && c.eq_ignore_ascii_case(&key_low)
                            && is_const_literal(right)
                        {
                            range_preds.push((key_low.clone(), *op, right.as_ref().clone()));
                            matched_exprs.push(f.clone());
                        } else if let Some((_, c)) = extract_col_ref(right)
                            && c.eq_ignore_ascii_case(&key_low)
                            && is_const_literal(left)
                        {
                            let flipped = match op {
                                BinaryOp::Lt => BinaryOp::Gt,
                                BinaryOp::Le => BinaryOp::Ge,
                                BinaryOp::Gt => BinaryOp::Lt,
                                BinaryOp::Ge => BinaryOp::Le,
                                x => *x,
                            };
                            range_preds.push((key_low.clone(), flipped, left.as_ref().clone()));
                            matched_exprs.push(f.clone());
                        }
                    }
                }
                break;
            }
        }

        // Also allow PK/unique index sorted path scan for ORDER BY / MergeJoin sort elision!
        let mut idx_sel = 1.0;
        for m in &matched_exprs {
            idx_sel *= estimate_predicate_selectivity(m, &alias_set, &rel.stats, vars);
        }
        let seek_rows = if !matched_exprs.is_empty() {
            (total_rows * idx_sel).max(1.0)
        } else {
            total_rows
        };

        let sqlite_ordered = idx.columns.iter().all(|c_name| {
            rel.table_meta
                .columns
                .iter()
                .find(|cm| cm.name.eq_ignore_ascii_case(c_name))
                .is_some_and(|cm| {
                    matches!(
                        cm.sql_type,
                        SqlType::Bit
                            | SqlType::TinyInt
                            | SqlType::SmallInt
                            | SqlType::Int
                            | SqlType::BigInt
                            | SqlType::Real
                            | SqlType::Float
                            | SqlType::Date
                            | SqlType::DateTime
                            | SqlType::SmallDateTime
                            | SqlType::DateTime2(_)
                    )
                })
        });
        let pathkeys: Vec<PathKey> = if sqlite_ordered {
            idx.columns
                .iter()
                .map(|c| (rel.rel_idx, c.to_ascii_lowercase(), true))
                .collect()
        } else {
            Vec::new()
        };

        if !matched_exprs.is_empty() {
            let io_pages = if seek_rows <= 4.0 {
                0.25 * seek_rows
            } else {
                let max_io = index_pages_fetched(seek_rows, pages, pages);
                let min_io = (seek_rows / total_rows * pages).clamp(1.0, pages);
                let corr = idx
                    .columns
                    .first()
                    .and_then(|c| rel.stats.column(c))
                    .map(|cs| cs.correlation)
                    .unwrap_or(if idx.is_primary_key { 1.0 } else { 0.0 });
                let csq = (corr * corr).clamp(0.0, 1.0);
                (max_io + csq * (min_io - max_io)).clamp(1.0, pages)
            };
            let cost = Cost {
                startup: 0.0,
                total: RANDOM_PAGE_COST * io_pages
                    + seek_rows * (CPU_INDEX_TUPLE_COST + CPU_TUPLE_COST),
                rows: est_rows,
            };
            add_path(
                &mut paths,
                PhysicalPlan::IndexSeek {
                    rel: rel.clone(),
                    seek: IndexSeekSpec {
                        index_name: idx.name.clone(),
                        key_cols: idx.columns.clone(),
                        eq_preds,
                        range_preds,
                    },
                    est_rows,
                    cost,
                    pathkeys,
                },
            );
        } else if !rel.needed_cols.is_empty() && !pathkeys.is_empty() {
            // Unfiltered ordered index scan (correlation-adjusted I/O cost matching PG 19 `cost_index`)
            let corr = idx
                .columns
                .first()
                .and_then(|c| rel.stats.column(c))
                .map(|cs| cs.correlation)
                .unwrap_or(if idx.is_primary_key { 1.0 } else { 0.0 });
            let csq = (corr * corr).clamp(0.0, 1.0);
            let eff_page_cost = RANDOM_PAGE_COST - (RANDOM_PAGE_COST - SEQ_PAGE_COST) * csq;
            let cost = Cost {
                startup: eff_page_cost,
                total: pages * eff_page_cost + total_rows * CPU_TUPLE_COST,
                rows: est_rows,
            };
            add_path(
                &mut paths,
                PhysicalPlan::SeqScan {
                    rel: rel.clone(),
                    est_rows,
                    cost,
                    pathkeys,
                },
            );
        }
    }

    paths
}

pub(super) fn find_col_stats<'a>(
    rels: &'a [RelScanSpec],
    rel_idx: usize,
    col_lower: &str,
) -> Option<&'a crate::stats::ColumnStats> {
    rels.get(rel_idx).and_then(|r| r.stats.column(col_lower))
}

pub(super) type MaskEqResult = (Vec<(Expr, Expr)>, Vec<(usize, String, usize, String)>);

pub(super) fn mask_eq_keys(
    left_mask: usize,
    right_mask: usize,
    all_eqs: &[(usize, String, usize, String)],
    rels: &[RelScanSpec],
) -> MaskEqResult {
    let mut exprs = Vec::new();
    let mut pairs = Vec::new();
    let mut seen = HashSet::new();

    for (ra, ca, rb, cb) in all_eqs {
        let a_in_l = (left_mask & (1 << ra)) != 0;
        let b_in_l = (left_mask & (1 << rb)) != 0;
        let a_in_r = (right_mask & (1 << ra)) != 0;
        let b_in_r = (right_mask & (1 << rb)) != 0;

        if a_in_l && b_in_r {
            let key = (*ra, ca.clone(), *rb, cb.clone());
            if seen.insert(key) {
                let le = Expr::CompoundIdent(vec![rels[*ra].alias_lower.clone(), ca.clone()]);
                let re = Expr::CompoundIdent(vec![rels[*rb].alias_lower.clone(), cb.clone()]);
                exprs.push((le, re));
                pairs.push((*ra, ca.clone(), *rb, cb.clone()));
            }
        } else if b_in_l && a_in_r {
            let key = (*rb, cb.clone(), *ra, ca.clone());
            if seen.insert(key) {
                let le = Expr::CompoundIdent(vec![rels[*rb].alias_lower.clone(), cb.clone()]);
                let re = Expr::CompoundIdent(vec![rels[*ra].alias_lower.clone(), ca.clone()]);
                exprs.push((le, re));
                pairs.push((*rb, cb.clone(), *ra, ca.clone()));
            }
        }
    }
    (exprs, pairs)
}

pub(super) fn plan_is_unique_on_cols(
    plan: &PhysicalPlan,
    eq_cols_for_plan: &[String],
    rels: &[RelScanSpec],
) -> bool {
    if eq_cols_for_plan.is_empty() {
        return false;
    }
    let rel_idx = match plan {
        PhysicalPlan::SeqScan { rel, .. }
        | PhysicalPlan::ParallelSeqScan { rel, .. }
        | PhysicalPlan::IndexSeek { rel, .. } => rel.rel_idx,
        _ => return false,
    };
    let Some(rel) = rels.get(rel_idx) else {
        return false;
    };
    rel_is_unique_on_cols(rel, eq_cols_for_plan)
}

pub(super) fn rel_is_unique_on_cols(rel: &RelScanSpec, eq_cols: &[String]) -> bool {
    if eq_cols.is_empty() {
        return false;
    }
    rel.indexes.iter().any(|idx| {
        (idx.is_primary_key || idx.is_unique)
            && !idx.columns.is_empty()
            && idx
                .columns
                .iter()
                .all(|ic| eq_cols.iter().any(|ec| ec.eq_ignore_ascii_case(ic)))
    })
}

pub(super) fn estimate_join_pair_rows(
    left_rows: f64,
    right_rows: f64,
    join_op: JoinOp,
    pairs: &[(usize, String, usize, String)],
    rels: &[RelScanSpec],
) -> f64 {
    if pairs.is_empty() {
        return match join_op {
            JoinOp::Semi => left_rows.max(1.0),
            JoinOp::Anti | JoinOp::AntiNullPad => 1.0,
            _ => (left_rows * right_rows).max(1.0),
        };
    }
    let mut sel = 1.0;
    for (ra, ca, rb, cb) in pairs {
        let s = estimate_join_selectivity(
            left_rows,
            find_col_stats(rels, *ra, ca),
            right_rows,
            find_col_stats(rels, *rb, cb),
        );
        sel *= s;
    }
    let inner_est = (left_rows * right_rows * sel).max(1.0);
    match join_op {
        JoinOp::Inner | JoinOp::Cross => inner_est,
        JoinOp::Left => inner_est.max(left_rows),
        JoinOp::Right => inner_est.max(right_rows),
        JoinOp::Full => inner_est.max(left_rows + right_rows * 0.5),
        JoinOp::Semi => {
            // PG 19 compute_semi_anti_join_factors: semi match fraction scaled by inner NDV/distinctness
            let (ra, ca, rb, cb) = &pairs[0];
            let l_ndv = find_col_stats(rels, *ra, ca)
                .map(|c| (c.ndv as f64).max(1.0))
                .unwrap_or(left_rows.max(1.0));
            let r_ndv = find_col_stats(rels, *rb, cb)
                .map(|c| (c.ndv as f64).max(1.0))
                .unwrap_or(right_rows.max(1.0));
            let hit_frac = (r_ndv / l_ndv.max(r_ndv)).clamp(0.01, 1.0);
            (left_rows * hit_frac).clamp(1.0, left_rows.max(1.0))
        }
        JoinOp::Anti | JoinOp::AntiNullPad => {
            let (ra, ca, rb, cb) = &pairs[0];
            let l_ndv = find_col_stats(rels, *ra, ca)
                .map(|c| (c.ndv as f64).max(1.0))
                .unwrap_or(left_rows.max(1.0));
            let r_ndv = find_col_stats(rels, *rb, cb)
                .map(|c| (c.ndv as f64).max(1.0))
                .unwrap_or(right_rows.max(1.0));
            let miss_frac = (1.0 - (r_ndv / l_ndv.max(r_ndv))).clamp(0.01, 1.0);
            (left_rows * miss_frac).clamp(1.0, left_rows.max(1.0))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn generate_join_candidates(
    left: &PhysicalPlan,
    right: &PhysicalPlan,
    join_op: JoinOp,
    hint: Option<JoinHint>,
    eq_exprs: &[(Expr, Expr)],
    eq_pairs: &[(usize, String, usize, String)],
    extra_preds: &[Expr],
    est_rows: f64,
    rels: &[RelScanSpec],
    cfg: &PlannerConfig,
) -> Vec<PhysicalPlan> {
    let mut candidates = Vec::new();
    let lc = left.cost();
    let rc = right.cost();
    let l_rows = lc.rows.max(1.0);
    let r_rows = rc.rows.max(1.0);
    let workers = cfg.effective_workers();

    let left_cols: Vec<String> = eq_pairs.iter().map(|(_, ca, _, _)| ca.clone()).collect();
    let right_cols: Vec<String> = eq_pairs.iter().map(|(_, _, _, cb)| cb.clone()).collect();
    let right_unique = plan_is_unique_on_cols(right, &right_cols, rels);
    let left_unique = plan_is_unique_on_cols(left, &left_cols, rels);

    let allow_hash = hint.is_none() || hint == Some(JoinHint::Hash);
    let allow_merge = hint.is_none() || hint == Some(JoinHint::Merge);
    let allow_loop = hint.is_none() || hint == Some(JoinHint::Loop);

    // 1. HashJoin (when equi-join keys exist)
    if allow_hash && !eq_exprs.is_empty() {
        let build_right = match join_op {
            JoinOp::Inner | JoinOp::Full | JoinOp::Cross => r_rows <= l_rows,
            JoinOp::Left | JoinOp::Semi | JoinOp::Anti | JoinOp::AntiNullPad => true,
            JoinOp::Right => false,
        };
        let build_unique = if build_right { right_unique } else { left_unique };
        let (build_c, probe_c) = if build_right { (rc, lc) } else { (lc, rc) };
        let par_probe = cfg.allow_parallel_disk() && workers > 1 && probe_c.rows >= 1024.0;
        let startup = build_c.total + build_c.rows * CPU_OPERATOR_COST * 2.0;
        let probe_cpu = if par_probe {
            (probe_c.rows * CPU_TUPLE_COST) / (workers as f64).min(4.0)
        } else {
            probe_c.rows * CPU_TUPLE_COST
        };
        let total = startup + probe_c.total + probe_cpu + est_rows * CPU_TUPLE_COST;
        let push_minmax = eq_exprs.len() == 1
            && matches!(join_op, JoinOp::Inner | JoinOp::Semi)
            && ((build_right
                && matches!(left, PhysicalPlan::SeqScan { .. } | PhysicalPlan::ParallelSeqScan { .. }))
                || (!build_right
                    && matches!(right, PhysicalPlan::SeqScan { .. } | PhysicalPlan::ParallelSeqScan { .. })));
        let probe_mcv: Vec<crate::key::SqlKey> = if eq_pairs.len() == 1 {
            let (probe_rel, probe_col) = if build_right {
                (eq_pairs[0].0, &eq_pairs[0].1)
            } else {
                (eq_pairs[0].2, &eq_pairs[0].3)
            };
            find_col_stats(rels, probe_rel, probe_col)
                .filter(|cs| cs.mcv.iter().map(|m| m.freq).sum::<f64>() >= 0.02)
                .map(|cs| {
                    cs.mcv
                        .iter()
                        .take(16)
                        .map(|m| m.key.clone())
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        candidates.push(PhysicalPlan::HashJoin {
            left: Box::new(left.clone()),
            right: Box::new(right.clone()),
            join_type: join_op,
            eq_keys: eq_exprs.to_vec(),
            extra_preds: extra_preds.to_vec(),
            build_right,
            inner_unique: build_unique,
            parallel: par_probe,
            workers,
            push_minmax,
            probe_mcv,
            est_rows,
            cost: Cost {
                startup,
                total,
                rows: est_rows,
            },
        });
    }

    // 2. MergeJoin (when equi-join keys exist; AntiNullPad handled via Hash/Loop or same merge structure)
    if allow_merge && !eq_exprs.is_empty() {
        let l_need: Vec<PathKey> = eq_pairs.iter().map(|(ra, ca, _, _)| (*ra, ca.clone(), true)).collect();
        let r_need: Vec<PathKey> = eq_pairs.iter().map(|(_, _, rb, cb)| (*rb, cb.clone(), true)).collect();

        let (l_child, l_cost) = if pathkeys_satisfy(left.pathkeys(), &l_need) {
            (left.clone(), lc)
        } else {
            let cmp_cost = l_rows * l_rows.log2().max(1.0) * CPU_OPERATOR_COST * 2.0;
            let c = Cost {
                startup: lc.total + cmp_cost,
                total: lc.total + cmp_cost + l_rows * CPU_TUPLE_COST,
                rows: l_rows,
            };
            let ob = eq_exprs
                .iter()
                .map(|(le, _)| OrderByExpr {
                    expr: le.clone(),
                    asc: true,
                })
                .collect();
            (
                PhysicalPlan::Sort {
                    child: Box::new(left.clone()),
                    order_by: ob,
                    est_rows: l_rows,
                    cost: c,
                },
                c,
            )
        };

        let (r_child, r_cost) = if pathkeys_satisfy(right.pathkeys(), &r_need) {
            (right.clone(), rc)
        } else {
            let cmp_cost = r_rows * r_rows.log2().max(1.0) * CPU_OPERATOR_COST * 2.0;
            let c = Cost {
                startup: rc.total + cmp_cost,
                total: rc.total + cmp_cost + r_rows * CPU_TUPLE_COST,
                rows: r_rows,
            };
            let ob = eq_exprs
                .iter()
                .map(|(_, re)| OrderByExpr {
                    expr: re.clone(),
                    asc: true,
                })
                .collect();
            (
                PhysicalPlan::Sort {
                    child: Box::new(right.clone()),
                    order_by: ob,
                    est_rows: r_rows,
                    cost: c,
                },
                c,
            )
        };

        let merge_startup = l_cost.startup.max(r_cost.startup);
        let merge_total =
            l_cost.total + r_cost.total + (l_rows + r_rows) * CPU_TUPLE_COST + est_rows * CPU_TUPLE_COST;
        let out_pathkeys = if matches!(
            join_op,
            JoinOp::Inner | JoinOp::Left | JoinOp::Semi | JoinOp::Anti | JoinOp::AntiNullPad
        ) {
            l_need
        } else {
            Vec::new()
        };
        let eq_triples = eq_exprs
            .iter()
            .map(|(l, r)| (l.clone(), r.clone(), true))
            .collect();
        candidates.push(PhysicalPlan::MergeJoin {
            left: Box::new(l_child),
            right: Box::new(r_child),
            join_type: join_op,
            eq_keys: eq_triples,
            extra_preds: extra_preds.to_vec(),
            inner_unique: right_unique,
            est_rows,
            cost: Cost {
                startup: merge_startup,
                total: merge_total,
                rows: est_rows,
            },
            pathkeys: out_pathkeys,
        });
    }

    // 3. NestedLoopJoin (always supported fallback, plus Cartesian / explicit LOOP hint)
    if allow_loop || eq_exprs.is_empty() {
        let mut all_preds = extra_preds.to_vec();
        for (l, r) in eq_exprs {
            all_preds.push(Expr::BinaryOp {
                op: BinaryOp::Eq,
                left: Box::new(l.clone()),
                right: Box::new(r.clone()),
            });
        }
        // Index-backed loop approximation vs full quadratic scan (PG 19 inner_unique short-circuit discount)
        let inner_probe_cost = if matches!(right, PhysicalPlan::IndexSeek { .. }) && l_rows <= 5000.0
        {
            l_rows * (r_rows.log2().max(1.0) * RANDOM_PAGE_COST * 0.25 + CPU_TUPLE_COST)
        } else {
            let factor = if right_unique || matches!(join_op, JoinOp::Semi | JoinOp::Anti | JoinOp::AntiNullPad) {
                0.55
            } else {
                1.0
            };
            l_rows * (r_rows * CPU_OPERATOR_COST * factor + rc.total * 0.1)
        };
        let total = lc.total + rc.startup + inner_probe_cost + est_rows * CPU_TUPLE_COST;
        candidates.push(PhysicalPlan::NestedLoopJoin {
            left: Box::new(left.clone()),
            right: Box::new(right.clone()),
            join_type: join_op,
            extra_preds: all_preds.clone(),
            inner_unique: right_unique,
            est_rows,
            cost: Cost {
                startup: lc.startup + rc.startup,
                total,
                rows: est_rows,
            },
        });

        // PG 19 `Memoize` LRU cache node under NestedLoopJoin (`nodeMemoize.c`, incl. ANTI)
        if allow_loop
            && matches!(
                join_op,
                JoinOp::Inner | JoinOp::Left | JoinOp::Semi | JoinOp::Anti | JoinOp::AntiNullPad
            )
            && !eq_pairs.is_empty()
            && l_rows >= 32.0
            && let PhysicalPlan::SeqScan { rel: r_rel, .. }
            | PhysicalPlan::IndexSeek { rel: r_rel, .. } = right
            && right_cols.len() == eq_pairs.len()
        {
            let inner_has_idx = r_rel.indexes.iter().any(|idx| {
                !idx.columns.is_empty()
                    && right_cols.len() <= idx.columns.len()
                    && right_cols
                        .iter()
                        .zip(idx.columns.iter())
                        .all(|(rc_c, ic)| rc_c.eq_ignore_ascii_case(ic))
            });
            let (l_rel_idx, l_col_low, _, _) = &eq_pairs[0];
            let l_catalog_ndv = rels
                .get(*l_rel_idx)
                .filter(|lr| lr.stats.from_catalog)
                .and_then(|_| find_col_stats(rels, *l_rel_idx, l_col_low))
                .map(|cs| (cs.ndv as f64).max(1.0));
            if inner_has_idx && let Some(ndistinct) = l_catalog_ndv {
                let est_hit_ratio = (1.0 - (ndistinct / l_rows)).clamp(0.0, 0.99);
                if est_hit_ratio >= 0.25 {
                    let max_entries = (cfg.effective_work_mem_bytes() / 256).clamp(64, 65_536);
                    let miss_lookup = r_rows.log2().max(1.0) * RANDOM_PAGE_COST * 0.25 + CPU_TUPLE_COST;
                    let memo_probe_cost = (1.0 - est_hit_ratio) * l_rows * miss_lookup
                        + est_hit_ratio * l_rows * CPU_OPERATOR_COST * 1.5;
                    let memo_total = lc.total + memo_probe_cost + est_rows * CPU_TUPLE_COST;
                    let memo_child = PhysicalPlan::Memoize {
                        child: Box::new(right.clone()),
                        cache_keys: eq_exprs.iter().map(|(l, _)| l.clone()).collect(),
                        inner_keys: right_cols.clone(),
                        max_entries,
                        est_hit_ratio,
                        est_rows: rc.rows,
                        cost: Cost {
                            startup: 0.0,
                            total: memo_probe_cost,
                            rows: rc.rows,
                        },
                    };
                    candidates.push(PhysicalPlan::NestedLoopJoin {
                        left: Box::new(left.clone()),
                        right: Box::new(memo_child),
                        join_type: join_op,
                        extra_preds: all_preds,
                        inner_unique: right_unique,
                        est_rows,
                        cost: Cost {
                            startup: lc.startup,
                            total: memo_total,
                            rows: est_rows,
                        },
                    });
                }
            }
        }
    }

    candidates
}

/// PG 19 `geqo_main.c` #14: Deterministic greedy + seeded genetic left-deep join search for `n > 10`.
pub(super) fn geqo_join_search(
    base_paths: &[Vec<PhysicalPlan>],
    special_joins: &[SpecialJoinInfo],
    all_inner_eq_pairs: &[(usize, String, usize, String)],
    global_hint: Option<JoinHint>,
    rels: &[RelScanSpec],
    cfg: &PlannerConfig,
) -> Option<Vec<PhysicalPlan>> {
    let n = base_paths.len();
    if n < 2 {
        return base_paths.first().cloned();
    }

    let eval_perm = |perm: &[usize]| -> Option<Vec<PhysicalPlan>> {
        let first = perm[0];
        let mut remaining: Vec<usize> = perm[1..].to_vec();
        let mut cur_mask = 1usize << first;
        let mut current = base_paths[first].clone();

        while !remaining.is_empty() {
            let mut chosen_pos: Option<(usize, JoinOp, Option<usize>)> = None;
            for (pos, &r) in remaining.iter().enumerate() {
                if let Some((jop, sj_opt)) =
                    join_is_legal_for_dp(cur_mask, 1usize << r, special_joins)
                {
                    let is_connected = if sj_opt.is_some() {
                        true
                    } else {
                        let (_, pr) = mask_eq_keys(cur_mask, 1usize << r, all_inner_eq_pairs, rels);
                        !pr.is_empty()
                    };
                    if is_connected {
                        chosen_pos = Some((pos, jop, sj_opt));
                        break;
                    }
                    if chosen_pos.is_none() {
                        chosen_pos = Some((pos, jop, sj_opt));
                    }
                }
            }
            let (pos, legal_op, sj_opt) = chosen_pos?;
            let r_idx = remaining.remove(pos);
            let r_mask = 1usize << r_idx;
            let (eq_exprs, eq_pairs, extra_p, eff_op, eff_hint) = match sj_opt {
                Some(sji) => {
                    let sj = &special_joins[sji];
                    let (ex, pr) = mask_eq_keys(cur_mask, r_mask, &sj.eq_pairs, rels);
                    (ex, pr, sj.extra_preds.as_slice(), legal_op, sj.hint.or(global_hint))
                }
                None => {
                    let (ex, pr) = mask_eq_keys(cur_mask, r_mask, all_inner_eq_pairs, rels);
                    let jop = if pr.is_empty() { JoinOp::Cross } else { JoinOp::Inner };
                    (ex, pr, [].as_slice(), jop, global_hint)
                }
            };
            let mut next_paths = Vec::new();
            for lp in &current {
                for rp in &base_paths[r_idx] {
                    let est_rows =
                        estimate_join_pair_rows(lp.est_rows(), rp.est_rows(), eff_op, &eq_pairs, rels);
                    for cand in generate_join_candidates(
                        lp,
                        rp,
                        eff_op,
                        eff_hint,
                        &eq_exprs,
                        &eq_pairs,
                        extra_p,
                        est_rows,
                        rels,
                        cfg,
                    ) {
                        add_path(&mut next_paths, cand);
                    }
                }
            }
            if next_paths.is_empty() {
                return None;
            }
            cur_mask |= r_mask;
            current = next_paths;
        }
        Some(current)
    };

    let min_cost = |plans: &[PhysicalPlan]| -> f64 {
        plans
            .iter()
            .map(|p| p.cost().total)
            .fold(f64::INFINITY, f64::min)
    };

    let mut greedy_order = Vec::with_capacity(n);
    let mut used = vec![false; n];
    let mut start_rel = (0..n)
        .min_by(|&a, &b| base_paths[a][0].cost().rows.total_cmp(&base_paths[b][0].cost().rows))
        .unwrap_or(0);
    if let Some((ra, _, _, _)) = all_inner_eq_pairs.first()
        && base_paths[*ra][0].cost().rows < base_paths[start_rel][0].cost().rows * 2.0
    {
        start_rel = *ra;
    }
    greedy_order.push(start_rel);
    used[start_rel] = true;
    let mut g_mask = 1usize << start_rel;
    let mut g_plans = base_paths[start_rel].clone();
    while greedy_order.len() < n {
        let mut best_step: Option<(usize, f64, Vec<PhysicalPlan>)> = None;
        for (cand_r, r_used) in used.iter().enumerate() {
            if *r_used {
                continue;
            }
            let r_mask = 1usize << cand_r;
            let Some((legal_op, sj_opt)) = join_is_legal_for_dp(g_mask, r_mask, special_joins)
            else {
                continue;
            };
            let (eq_exprs, eq_pairs, extra_p, eff_op, eff_hint) = match sj_opt {
                Some(sji) => {
                    let sj = &special_joins[sji];
                    let (ex, pr) = mask_eq_keys(g_mask, r_mask, &sj.eq_pairs, rels);
                    (ex, pr, sj.extra_preds.as_slice(), legal_op, sj.hint.or(global_hint))
                }
                None => {
                    let (ex, pr) = mask_eq_keys(g_mask, r_mask, all_inner_eq_pairs, rels);
                    let jop = if pr.is_empty() { JoinOp::Cross } else { JoinOp::Inner };
                    (ex, pr, [].as_slice(), jop, global_hint)
                }
            };
            let mut next_paths = Vec::new();
            for lp in &g_plans {
                for rp in &base_paths[cand_r] {
                    let est_rows =
                        estimate_join_pair_rows(lp.est_rows(), rp.est_rows(), eff_op, &eq_pairs, rels);
                    for c in generate_join_candidates(
                        lp, rp, eff_op, eff_hint, &eq_exprs, &eq_pairs, extra_p, est_rows, rels, cfg,
                    ) {
                        add_path(&mut next_paths, c);
                    }
                }
            }
            if !next_paths.is_empty() {
                let c = min_cost(&next_paths)
                    + if eq_pairs.is_empty() && sj_opt.is_none() {
                        1e9
                    } else {
                        0.0
                    };
                if best_step.as_ref().is_none_or(|(_, bc, _)| c < *bc) {
                    best_step = Some((cand_r, c, next_paths));
                }
            }
        }
        let (pick, _, np) = best_step?;
        used[pick] = true;
        g_mask |= 1usize << pick;
        g_plans = np;
        greedy_order.push(pick);
    }

    let mut best_cost = min_cost(&g_plans);
    let mut best_plans = g_plans;
    let mut pop: Vec<(Vec<usize>, f64)> = vec![(greedy_order, best_cost)];

    let mut rng_state: u64 = 0x5EED_6E00_1900_0039;
    let mut next_rand = || -> usize {
        rng_state ^= rng_state << 13;
        rng_state ^= rng_state >> 7;
        rng_state ^= rng_state << 17;
        rng_state as usize
    };

    for seed_idx in 1..10 {
        let mut p: Vec<usize> = (0..n).collect();
        if seed_idx == 1 {
            p.reverse();
        } else {
            for k in (1..n).rev() {
                let swap_idx = next_rand() % (k + 1);
                p.swap(k, swap_idx);
            }
        }
        if let Some(plans) = eval_perm(&p) {
            let c = min_cost(&plans);
            if c < best_cost {
                best_cost = c;
                best_plans = plans;
            }
            pop.push((p, c));
        }
    }

    for _gen in 0..4 {
        pop.sort_by(|a, b| a.1.total_cmp(&b.1));
        pop.truncate(6);
        let snap_len = pop.len();
        if snap_len == 0 {
            break;
        }
        for i in 0..snap_len {
            let mut child = pop[i].0.clone();
            if snap_len >= 2 && (next_rand() & 1) == 0 {
                let p2 = &pop[next_rand() % snap_len.min(3)].0;
                let a = next_rand() % n;
                let b = (a + 1 + next_rand() % (n / 2).max(1)).min(n);
                let slice: Vec<usize> = child[a..b].to_vec();
                let mut rest = Vec::with_capacity(n);
                for &x in p2 {
                    if !slice.contains(&x) {
                        rest.push(x);
                    }
                }
                let mut merged = Vec::with_capacity(n);
                merged.extend_from_slice(&rest[..a.min(rest.len())]);
                merged.extend_from_slice(&slice);
                merged.extend_from_slice(&rest[a.min(rest.len())..]);
                child = merged;
            } else if n >= 2 {
                let x = next_rand() % n;
                let y = next_rand() % n;
                child.swap(x, y);
            }
            if let Some(plans) = eval_perm(&child) {
                let c = min_cost(&plans);
                if c < best_cost {
                    best_cost = c;
                    best_plans = plans;
                }
                pop.push((child, c));
            }
        }
    }

    Some(best_plans)
}

pub(super) fn agg_expr_single_rel(expr: &Expr, rels: &[RelScanSpec]) -> Option<Option<usize>> {
    let mut ref_sets = vec![HashSet::new(); rels.len()];
    collect_all_expr_refs(expr, rels, &mut ref_sets);
    let touched: Vec<usize> = ref_sets
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.is_empty())
        .map(|(i, _)| i)
        .collect();
    if touched.is_empty() {
        Some(None)
    } else if touched.len() == 1 {
        Some(Some(touched[0]))
    } else {
        None
    }
}

/// PG 19 `agg_pushdown` (`8e1185910`) #10: Eager partial aggregation before unique dimension joins.
#[allow(clippy::too_many_arguments)]
pub(super) fn try_build_eager_agg_plan(
    cheapest_base: &[PhysicalPlan],
    rels: &[RelScanSpec],
    all_inner_eq_pairs: &[(usize, String, usize, String)],
    gb_pairs: &[(Expr, RowColMeta)],
    aggs: &[AggSpec],
    having: Option<&Expr>,
    global_hint: Option<JoinHint>,
    cfg: &PlannerConfig,
) -> Option<PhysicalPlan> {
    if rels.len() < 2 || gb_pairs.is_empty() || aggs.is_empty() {
        return None;
    }
    let mut fact_idx_opt: Option<usize> = None;
    for agg in aggs {
        let e_opt = match &agg.kind {
            AggFuncKind::CountStar => None,
            AggFuncKind::CountExpr(e)
            | AggFuncKind::Sum(e)
            | AggFuncKind::Avg(e)
            | AggFuncKind::Min(e)
            | AggFuncKind::Max(e) => Some(e),
            AggFuncKind::CountDistinct(_) | AggFuncKind::CombineAvg { .. } => return None,
        };
        if let Some(e) = e_opt
            && let Some(ri) = agg_expr_single_rel(e, rels)?
        {
            match fact_idx_opt {
                None => fact_idx_opt = Some(ri),
                Some(prev) if prev != ri => return None,
                _ => {}
            }
        }
    }
    let fact_idx = fact_idx_opt?;
    let fact_rel = &rels[fact_idx];

    type EagerDimStep = (usize, Vec<(Expr, Expr)>, Vec<(usize, String, usize, String)>);
    let mut dim_order: Vec<EagerDimStep> = Vec::with_capacity(rels.len() - 1);
    let mut cur_mask = 1usize << fact_idx;
    let mut joined = vec![false; rels.len()];
    joined[fact_idx] = true;
    while dim_order.len() + 1 < rels.len() {
        let mut next_dim = None;
        for (d_idx, d_rel) in rels.iter().enumerate() {
            if joined[d_idx] {
                continue;
            }
            let (eq_exprs, eq_pairs) =
                mask_eq_keys(cur_mask, 1usize << d_idx, all_inner_eq_pairs, rels);
            if eq_pairs.is_empty() {
                continue;
            }
            let dim_cols: Vec<String> = eq_pairs.iter().map(|(_, _, _, dc)| dc.clone()).collect();
            if !rel_is_unique_on_cols(d_rel, &dim_cols) {
                return None;
            }
            next_dim = Some((d_idx, eq_exprs, eq_pairs));
            break;
        }
        let (d_idx, eq_exprs, eq_pairs) = next_dim?;
        joined[d_idx] = true;
        cur_mask |= 1usize << d_idx;
        dim_order.push((d_idx, eq_exprs, eq_pairs));
    }

    let fact_schema = fact_rel.row_schema();
    let mut partial_gb: Vec<(Expr, RowColMeta)> = Vec::new();
    let mut seen_fact_cols: HashSet<String> = HashSet::new();
    let push_fact_gb_col = |col_low: &str,
                            out: &mut Vec<(Expr, RowColMeta)>,
                            seen: &mut HashSet<String>|
     -> Option<()> {
        if !seen.insert(col_low.to_string()) {
            return Some(());
        }
        let meta = fact_schema
            .iter()
            .find(|m| m.col_lower == col_low)?
            .clone();
        out.push((
            Expr::CompoundIdent(vec![fact_rel.alias_lower.clone(), col_low.to_string()]),
            meta,
        ));
        Some(())
    };

    for (_, _, eq_pairs) in &dim_order {
        for (la, lc, _, _) in eq_pairs {
            if *la == fact_idx {
                push_fact_gb_col(lc, &mut partial_gb, &mut seen_fact_cols)?;
            }
        }
    }
    for (gb_e, _) in gb_pairs {
        let mut ref_sets = vec![HashSet::new(); rels.len()];
        collect_all_expr_refs(gb_e, rels, &mut ref_sets);
        if !ref_sets[fact_idx].is_empty() {
            if let Some((_, c)) = extract_col_ref(gb_e) {
                push_fact_gb_col(&c.to_ascii_lowercase(), &mut partial_gb, &mut seen_fact_cols)?;
            } else {
                return None;
            }
        }
    }
    if partial_gb.is_empty() {
        return None;
    }

    let fact_base = cheapest_base.get(fact_idx)?.clone();
    let fact_rows = fact_base.est_rows().max(1.0);
    let mut est_partial_ndv = 1.0_f64;
    for col in &seen_fact_cols {
        let col_ndv = fact_rel
            .stats
            .column(col)
            .map(|cs| (cs.ndv as f64).max(1.0))
            .unwrap_or(fact_rows * 0.1);
        est_partial_ndv *= col_ndv.clamp(1.0, fact_rows);
    }
    let est_partial_groups = est_partial_ndv.clamp(1.0, fact_rows);
    if est_partial_groups >= fact_rows * 0.5 {
        return None;
    }

    let mut partial_aggs: Vec<AggSpec> = Vec::with_capacity(aggs.len() + 2);
    let mut final_aggs: Vec<AggSpec> = Vec::with_capacity(aggs.len());
    for (i, agg) in aggs.iter().enumerate() {
        match &agg.kind {
            AggFuncKind::CountStar => {
                let pkey = format!("__ea_{i}");
                partial_aggs.push(AggSpec {
                    key: pkey.clone(),
                    kind: AggFuncKind::CountStar,
                    sql_type: SqlType::BigInt,
                    nullable: false,
                });
                final_aggs.push(AggSpec {
                    key: agg.key.clone(),
                    kind: AggFuncKind::Sum(Expr::Ident(pkey)),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
            }
            AggFuncKind::CountExpr(e) => {
                let pkey = format!("__ea_{i}");
                partial_aggs.push(AggSpec {
                    key: pkey.clone(),
                    kind: AggFuncKind::CountExpr(e.clone()),
                    sql_type: SqlType::BigInt,
                    nullable: false,
                });
                final_aggs.push(AggSpec {
                    key: agg.key.clone(),
                    kind: AggFuncKind::Sum(Expr::Ident(pkey)),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
            }
            AggFuncKind::Sum(e) => {
                let pkey = format!("__ea_{i}");
                partial_aggs.push(AggSpec {
                    key: pkey.clone(),
                    kind: AggFuncKind::Sum(e.clone()),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
                final_aggs.push(AggSpec {
                    key: agg.key.clone(),
                    kind: AggFuncKind::Sum(Expr::Ident(pkey)),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
            }
            AggFuncKind::Min(e) => {
                let pkey = format!("__ea_{i}");
                partial_aggs.push(AggSpec {
                    key: pkey.clone(),
                    kind: AggFuncKind::Min(e.clone()),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
                final_aggs.push(AggSpec {
                    key: agg.key.clone(),
                    kind: AggFuncKind::Min(Expr::Ident(pkey)),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
            }
            AggFuncKind::Max(e) => {
                let pkey = format!("__ea_{i}");
                partial_aggs.push(AggSpec {
                    key: pkey.clone(),
                    kind: AggFuncKind::Max(e.clone()),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
                final_aggs.push(AggSpec {
                    key: agg.key.clone(),
                    kind: AggFuncKind::Max(Expr::Ident(pkey)),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
            }
            AggFuncKind::Avg(e) => {
                let skey = format!("__ea_{i}_sum");
                let ckey = format!("__ea_{i}_cnt");
                let sum_ty = if agg.sql_type.is_integer() {
                    SqlType::BigInt
                } else {
                    SqlType::Float
                };
                partial_aggs.push(AggSpec {
                    key: skey.clone(),
                    kind: AggFuncKind::Sum(e.clone()),
                    sql_type: sum_ty,
                    nullable: true,
                });
                partial_aggs.push(AggSpec {
                    key: ckey.clone(),
                    kind: AggFuncKind::CountExpr(e.clone()),
                    sql_type: SqlType::BigInt,
                    nullable: false,
                });
                final_aggs.push(AggSpec {
                    key: agg.key.clone(),
                    kind: AggFuncKind::CombineAvg {
                        sum_expr: Expr::Ident(skey),
                        count_expr: Expr::Ident(ckey),
                    },
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
            }
            AggFuncKind::CountDistinct(_) | AggFuncKind::CombineAvg { .. } => return None,
        }
    }

    let workers = cfg.effective_workers();
    let p_workers = if workers > 1 && fact_rows >= 2048.0 && cfg.maxdop != 1 {
        workers
    } else {
        1
    };
    let fc = fact_base.cost();
    let p_startup = fc.total + fact_rows * CPU_OPERATOR_COST * 2.0 / (p_workers as f64);
    let mut plan = PhysicalPlan::ParallelHashAggregate {
        child: Box::new(fact_base),
        stage: AggStage::EagerPartial,
        group_by: partial_gb,
        aggs: partial_aggs,
        having: None,
        workers: p_workers,
        est_rows: est_partial_groups,
        cost: Cost {
            startup: p_startup,
            total: p_startup + est_partial_groups * CPU_TUPLE_COST,
            rows: est_partial_groups,
        },
    };

    for (d_idx, eq_exprs, _eq_pairs) in dim_order {
        let dim_plan = cheapest_base.get(d_idx)?.clone();
        let lc = plan.cost();
        let rc = dim_plan.cost();
        let est_j = plan.est_rows();
        let allow_hash = global_hint.is_none() || global_hint == Some(JoinHint::Hash);
        if allow_hash {
            let startup = rc.total + rc.rows * CPU_OPERATOR_COST * 2.0;
            let total = startup + lc.total + lc.rows * CPU_TUPLE_COST + est_j * CPU_TUPLE_COST;
            plan = PhysicalPlan::HashJoin {
                left: Box::new(plan),
                right: Box::new(dim_plan),
                join_type: JoinOp::Inner,
                eq_keys: eq_exprs,
                extra_preds: Vec::new(),
                build_right: true,
                inner_unique: true,
                parallel: false,
                workers: 1,
                push_minmax: false,
                probe_mcv: Vec::new(),
                est_rows: est_j,
                cost: Cost {
                    startup,
                    total,
                    rows: est_j,
                },
            };
        } else {
            let mut preds = Vec::with_capacity(eq_exprs.len());
            for (le, re) in eq_exprs {
                preds.push(Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left: Box::new(le),
                    right: Box::new(re),
                });
            }
            let total = lc.total + rc.total + lc.rows * rc.rows * CPU_OPERATOR_COST * 0.55;
            plan = PhysicalPlan::NestedLoopJoin {
                left: Box::new(plan),
                right: Box::new(dim_plan),
                join_type: JoinOp::Inner,
                extra_preds: preds,
                inner_unique: true,
                est_rows: est_j,
                cost: Cost {
                    startup: lc.startup + rc.startup,
                    total,
                    rows: est_j,
                },
            };
        }
    }

    let final_in = plan.est_rows().max(1.0);
    let final_groups = (final_in * 0.5).clamp(1.0, final_in);
    let jc = plan.cost();
    let f_startup = jc.total + final_in * CPU_OPERATOR_COST * 2.0;
    Some(PhysicalPlan::ParallelHashAggregate {
        child: Box::new(plan),
        stage: AggStage::FinalCombine,
        group_by: gb_pairs.to_vec(),
        aggs: final_aggs,
        having: having.cloned(),
        workers: 1,
        est_rows: final_groups,
        cost: Cost {
            startup: f_startup,
            total: f_startup + final_groups * CPU_TUPLE_COST,
            rows: final_groups,
        },
    })
}

