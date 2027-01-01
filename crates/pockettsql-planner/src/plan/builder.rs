use super::analysis::*;
use super::expr_resolve::*;
use super::join_search::*;
use super::*;

/// Whether SQLite can look up the rows of every join in an index. It does that
/// on its own pages, and this executor takes the rows of both sides out first,
/// which is many times slower for tables of any size.
fn has_index_for_every_join(sublinks: &[Expr], joins: &[RawJoinInput], rels: &[RelScanSpec]) -> bool {
    const SMALL: i64 = 10_000;
    if joins.is_empty() && sublinks.is_empty() || rels.iter().map(|r| r.stats.row_count).sum::<i64>() < SMALL {
        return false;
    }
    // The relation whose index starts with the column, if there is one.
    let sought = |e: &Expr| {
        let (Some(alias), column) = extract_col_ref(e)? else { return None };
        let rel = rels.iter().find(|r| r.alias_lower.eq_ignore_ascii_case(&alias))?;
        let column = rel.visible_column(&column)?;
        rel.indexes.iter().any(|ix| ix.columns.first().is_some_and(|c| c.eq_ignore_ascii_case(column))).then_some(rel.rel_idx)
    };
    joins.iter().all(|join| {
        let mut on = Vec::new();
        join.on_expr.iter().for_each(|e| split_conjuncts(e, &mut on));
        // The table on the left of an outer join always comes first.
        let either = match join.join_op {
            JoinOp::Inner => true,
            JoinOp::Left => false,
            _ => return false,
        };
        on.iter().any(|e| matches!(e, Expr::BinaryOp { op: BinaryOp::Eq, left, right }
            if extract_col_ref(left).is_some() && extract_col_ref(right).is_some()
                && [sought(left), sought(right)].into_iter().flatten().any(|rel| either || rel == join.right_rel)))
    }) && sublinks.iter().all(|e| matches!(e, Expr::InSubquery { expr, negated: false, .. }
        if sought(expr).is_some() || rels.len() == 1 && extract_col_ref(expr).is_some_and(|(_, column)|
            rels[0].indexes.iter().any(|ix| ix.columns.first().is_some_and(|c| c.eq_ignore_ascii_case(&column))))))
}

pub(super) fn build_plan_internal(
    sel: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
    cfg: &PlannerConfig,
) -> Option<(PhysicalPlan, Vec<RelScanSpec>)> {
    if !sel.ctes.is_empty() || sel.for_json.is_some() || sel.for_xml.is_some() {
        return None;
    }
    let SetExpr::Query(q) = &sel.body else {
        return None;
    };
    if q.into.is_some()
        || q.group_by_sets.is_some()
        || !q.window_defs.is_empty()
        || q.from.is_empty()
    {
        return None;
    }
    if let Some(top) = &q.top
        && (sel.offset.is_some() || top.percent || top.with_ties)
    {
        return None;
    }

    // Verify all expressions are supported before scanning catalog/stats.
    // Top-level WHERE IN/EXISTS/NOT EXISTS conjuncts are eligible for semi/anti-join decorrelation.
    for item in &q.projection {
        if let SelectItem::Expr { expr, .. } = item
            && !expr_is_supported(expr)
        {
            return None;
        }
    }
    let mut raw_where_plain: Vec<Expr> = Vec::new();
    let mut raw_where_sublinks: Vec<Expr> = Vec::new();
    if let Some(w) = &q.where_clause {
        let mut conjs = Vec::new();
        split_conjuncts(w, &mut conjs);
        for c in conjs {
            match &c {
                Expr::InSubquery { .. } | Expr::Exists { .. } => raw_where_sublinks.push(c),
                other => {
                    if !expr_is_supported(other) {
                        return None;
                    }
                    raw_where_plain.push(c);
                }
            }
        }
    }
    for gb in &q.group_by {
        if !expr_is_supported(gb) {
            return None;
        }
    }
    if let Some(h) = &q.having
        && !expr_is_supported(h)
    {
        return None;
    }
    for ob in &sel.order_by {
        if !expr_is_supported(&ob.expr) {
            return None;
        }
    }
    for tref in &q.from {
        for j in &tref.joins {
            if matches!(j.join_type, JoinType::CrossApply | JoinType::OuterApply) {
                return None;
            }
            if let Some(on) = &j.on
                && !expr_is_supported(on)
            {
                return None;
            }
        }
    }

    let has_joins = q.from.len() > 1 || q.from.iter().any(|t| !t.joins.is_empty());
    let has_sublinks = !raw_where_sublinks.is_empty();
    let has_derived = q.from.iter().any(|t| {
        matches!(t.factor, TableFactor::Derived { .. })
            || t.joins.iter().any(|j| matches!(j.right, TableFactor::Derived { .. }))
    });
    if has_derived && has_sublinks { return None; }
    let has_agg = !q.group_by.is_empty()
        || q.having.is_some()
        || q.projection.iter().any(|item| match item {
            SelectItem::Expr { expr, .. } => expr_contains_agg(expr),
            _ => false,
        });

    // A derived wrapper alone adds no join or aggregate to optimize.
    // Keep its projection boundary in the normal binder and let SQLite
    // flatten eligible single-source scans after name resolution.
    if !cfg.force_for_showplan
        && sel.query_hints.join_hint.is_none()
        && !has_joins
        && !has_sublinks
        && !has_agg
    {
        return None;
    }

    // Extract base relations and join sequence
    let mut rels: Vec<RelScanSpec> = Vec::new();
    let mut derived_wheres: Vec<(usize, Expr)> = Vec::new();
    let mut raw_joins: Vec<RawJoinInput> = Vec::new();
    let mut used_aliases = HashSet::new();

    for (tref_i, tref) in q.from.iter().enumerate() {
        let ext = extract_rel_from_factor(&tref.factor, conn, vars)?;
        let mut alias_low = ext.alias.to_ascii_lowercase();
        if !used_aliases.insert(alias_low.clone()) {
            alias_low = format!("{alias_low}__{}", rels.len());
        }
        let rel_idx = rels.len();
        if let Some(dw) = ext.derived_where {
            derived_wheres.push((rel_idx, dw));
        }
        let stats = load_or_estimate_table_stats(conn, &ext.table_meta).ok()?;
        let mut indexes = load_table_indexes(conn, ext.table_meta.object_id).unwrap_or_default();
        if !indexes.iter().any(|ix| ix.is_primary_key) {
            let pk_cols: Vec<String> = ext
                .table_meta
                .columns
                .iter()
                .filter(|c| c.is_primary_key)
                .map(|c| c.name.clone())
                .collect();
            if !pk_cols.is_empty() {
                indexes.push(IndexMeta {
                    object_id: ext.table_meta.object_id,
                    index_id: 1,
                    name: format!("PK_{}", ext.table_meta.table_name),
                    is_unique: true,
                    is_primary_key: true,
                    columns: pk_cols,
                });
            }
        }
        rels.push(RelScanSpec {
            null_extended: false,
            rel_idx,
            display_name: format!("{}.{}", ext.table_meta.schema_name, ext.table_meta.table_name),
            table_meta: ext.table_meta,
            alias: ext.alias,
            alias_lower: alias_low,
            stats,
            indexes,
            needed_cols: Vec::new(),
            col_alias_map: ext.col_alias_map,
            base_filters: Vec::new(),
            selectivity: 1.0,
        });

        if tref_i > 0 {
            raw_joins.push(RawJoinInput {
                syn_lhs: (0..rel_idx).fold(0usize, |m, k| m | (1 << k)),
                right_rel: rel_idx,
                join_op: JoinOp::Cross,
                hint: None,
                on_expr: None,
            });
        }

        for j in &tref.joins {
            let ext_r = extract_rel_from_factor(&j.right, conn, vars)?;
            let mut r_alias_low = ext_r.alias.to_ascii_lowercase();
            if !used_aliases.insert(r_alias_low.clone()) {
                r_alias_low = format!("{r_alias_low}__{}", rels.len());
            }
            let r_idx = rels.len();
            if let Some(dw) = ext_r.derived_where {
                derived_wheres.push((r_idx, dw));
            }
            let r_stats = load_or_estimate_table_stats(conn, &ext_r.table_meta).ok()?;
            let mut r_indexes = load_table_indexes(conn, ext_r.table_meta.object_id).unwrap_or_default();
            if !r_indexes.iter().any(|ix| ix.is_primary_key) {
                let pk_cols: Vec<String> = ext_r
                    .table_meta
                    .columns
                    .iter()
                    .filter(|c| c.is_primary_key)
                    .map(|c| c.name.clone())
                    .collect();
                if !pk_cols.is_empty() {
                    r_indexes.push(IndexMeta {
                        object_id: ext_r.table_meta.object_id,
                        index_id: 1,
                        name: format!("PK_{}", ext_r.table_meta.table_name),
                        is_unique: true,
                        is_primary_key: true,
                        columns: pk_cols,
                    });
                }
            }
            rels.push(RelScanSpec {
                null_extended: false,
                rel_idx: r_idx,
                display_name: format!(
                    "{}.{}",
                    ext_r.table_meta.schema_name, ext_r.table_meta.table_name
                ),
                table_meta: ext_r.table_meta,
                alias: ext_r.alias,
                alias_lower: r_alias_low,
                stats: r_stats,
                indexes: r_indexes,
                needed_cols: Vec::new(),
                col_alias_map: ext_r.col_alias_map,
                base_filters: Vec::new(),
                selectivity: 1.0,
            });
            let jop = match j.join_type {
                JoinType::Inner => JoinOp::Inner,
                JoinType::Left => JoinOp::Left,
                JoinType::Right => JoinOp::Right,
                JoinType::Full => JoinOp::Full,
                JoinType::Cross => JoinOp::Cross,
                JoinType::CrossApply | JoinType::OuterApply => return None,
            };
            raw_joins.push(RawJoinInput {
                syn_lhs: (0..r_idx).fold(0usize, |m, k| m | (1 << k)),
                right_rel: r_idx,
                join_op: jop,
                hint: j.hint,
                on_expr: j.on.clone(),
            });
        }
    }

    let orig_rel_count = rels.len();
    if sel.query_hints.join_hint.is_none() && has_index_for_every_join(&raw_where_sublinks, &raw_joins, &rels) {
        return None;
    }

    // PG 19 `subselect.c` Semi-Join & Anti-Join Decorrelation (`IN`, `NOT IN`, `EXISTS`, `NOT EXISTS`)
    for sublink in raw_where_sublinks {
        match sublink {
            Expr::InSubquery {
                expr: outer_expr,
                subquery,
                negated,
            } => {
                if !expr_is_supported(&outer_expr)
                    || !subquery.ctes.is_empty()
                    || !subquery.order_by.is_empty()
                    || subquery.offset.is_some()
                    || subquery.fetch.is_some()
                {
                    return None;
                }
                let SetExpr::Query(sq) = &subquery.body else {
                    return None;
                };
                if sq.distinct
                    || sq.top.is_some()
                    || !sq.group_by.is_empty()
                    || sq.group_by_sets.is_some()
                    || sq.having.is_some()
                    || !sq.window_defs.is_empty()
                    || sq.from.len() != 1
                    || !sq.from[0].joins.is_empty()
                    || sq.projection.len() != 1
                {
                    return None;
                }
                let SelectItem::Expr {
                    expr: inner_proj, ..
                } = &sq.projection[0]
                else {
                    return None;
                };
                if !expr_is_supported(inner_proj) || expr_contains_agg(inner_proj) {
                    return None;
                }
                if matches!(sq.from[0].factor, TableFactor::Derived { .. }) { return None; }
                let ext_sub = extract_rel_from_factor(&sq.from[0].factor, conn, vars)?;
                let orig_sub_alias = ext_sub.alias.to_ascii_lowercase();
                let sub_idx = rels.len();
                let sub_alias_low = format!("__sub_{sub_idx}");
                if !used_aliases.insert(sub_alias_low.clone()) { return None; }

                let sub_stats = load_or_estimate_table_stats(conn, &ext_sub.table_meta).ok()?;
                let mut sub_indexes =
                    load_table_indexes(conn, ext_sub.table_meta.object_id).unwrap_or_default();
                if !sub_indexes.iter().any(|ix| ix.is_primary_key) {
                    let pk_cols: Vec<String> = ext_sub
                        .table_meta
                        .columns
                        .iter()
                        .filter(|c| c.is_primary_key)
                        .map(|c| c.name.clone())
                        .collect();
                    if !pk_cols.is_empty() {
                        sub_indexes.push(IndexMeta {
                            object_id: ext_sub.table_meta.object_id,
                            index_id: 1,
                            name: format!("PK_{}", ext_sub.table_meta.table_name),
                            is_unique: true,
                            is_primary_key: true,
                            columns: pk_cols,
                        });
                    }
                }
                let mut sub_rel = RelScanSpec {
                    null_extended: false,
                    rel_idx: sub_idx,
                    display_name: format!(
                        "{}.{}",
                        ext_sub.table_meta.schema_name, ext_sub.table_meta.table_name
                    ),
                    table_meta: ext_sub.table_meta,
                    alias: sub_alias_low.clone(),
                    alias_lower: sub_alias_low,
                    stats: sub_stats,
                    indexes: sub_indexes,
                    needed_cols: Vec::new(),
                    col_alias_map: ext_sub.col_alias_map,
                    base_filters: Vec::new(),
                    selectivity: 1.0,
                };

                let mut sub_local_conjs = Vec::new();
                if let Some(dw) = ext_sub.derived_where {
                    if !expr_is_supported(&dw) {
                        return None;
                    }
                    let res = resolve_subquery_expr(&dw, &sub_rel, &orig_sub_alias, &[])?;
                    split_conjuncts(&res, &mut sub_local_conjs);
                }
                if let Some(sw) = &sq.where_clause {
                    if !expr_is_supported(sw) {
                        return None;
                    }
                    // Reject correlated predicates inside IN (let SQLite handle correlated IN)
                    let res = resolve_subquery_expr(sw, &sub_rel, &orig_sub_alias, &[])?;
                    split_conjuncts(&res, &mut sub_local_conjs);
                }

                let inner_can =
                    resolve_subquery_expr(inner_proj, &sub_rel, &orig_sub_alias, &[])?;

                // PG 19 commit 383eb21eb: only convert NOT IN to ANTI JOIN when BOTH sides proven NOT NULL!
                if negated {
                    let sub_slice = std::slice::from_ref(&sub_rel);
                    if can_expr_be_null(&outer_expr, &rels[..orig_rel_count], &raw_where_plain)
                        || can_expr_be_null(&inner_can, sub_slice, &sub_local_conjs)
                    {
                        return None;
                    }
                }

                sub_rel.base_filters.extend(sub_local_conjs);
                let mut touched_outer = HashSet::new();
                let mut tmp_ref = vec![HashSet::new(); orig_rel_count];
                let outer_can =
                    resolve_and_canonicalize_expr(&outer_expr, &rels[..orig_rel_count], &mut tmp_ref)?;
                collect_expr_rel_indices(&outer_can, &rels[..orig_rel_count], &mut touched_outer);
                // An outer join can fill a NOT NULL column with NULL.
                if negated && !compute_nullable_rels(&raw_joins, orig_rel_count).is_disjoint(&touched_outer) {
                    return None;
                }
                let syn_lhs = if touched_outer.is_empty() {
                    1usize
                } else {
                    touched_outer.iter().fold(0usize, |m, &ri| m | (1 << ri))
                };

                rels.push(sub_rel);
                raw_joins.push(RawJoinInput {
                    syn_lhs,
                    right_rel: sub_idx,
                    join_op: if negated { JoinOp::Anti } else { JoinOp::Semi },
                    hint: None,
                    on_expr: Some(Expr::BinaryOp {
                        op: BinaryOp::Eq,
                        left: Box::new(outer_can),
                        right: Box::new(inner_can),
                    }),
                });
            }
            Expr::Exists { subquery, negated } => {
                if !subquery.ctes.is_empty()
                    || !subquery.order_by.is_empty()
                    || subquery.offset.is_some()
                    || subquery.fetch.is_some()
                {
                    return None;
                }
                let SetExpr::Query(sq) = &subquery.body else {
                    return None;
                };
                if sq.distinct
                    || sq.top.is_some()
                    || !sq.group_by.is_empty()
                    || sq.group_by_sets.is_some()
                    || sq.having.is_some()
                    || !sq.window_defs.is_empty()
                    || sq.from.len() != 1
                    || !sq.from[0].joins.is_empty()
                {
                    return None;
                }
                if matches!(sq.from[0].factor, TableFactor::Derived { .. }) { return None; }
                let ext_sub = extract_rel_from_factor(&sq.from[0].factor, conn, vars)?;
                let orig_sub_alias = ext_sub.alias.to_ascii_lowercase();
                let sub_idx = rels.len();
                let sub_alias_low = format!("__sub_{sub_idx}");
                if !used_aliases.insert(sub_alias_low.clone()) { return None; }

                let sub_stats = load_or_estimate_table_stats(conn, &ext_sub.table_meta).ok()?;
                let mut sub_indexes =
                    load_table_indexes(conn, ext_sub.table_meta.object_id).unwrap_or_default();
                if !sub_indexes.iter().any(|ix| ix.is_primary_key) {
                    let pk_cols: Vec<String> = ext_sub
                        .table_meta
                        .columns
                        .iter()
                        .filter(|c| c.is_primary_key)
                        .map(|c| c.name.clone())
                        .collect();
                    if !pk_cols.is_empty() {
                        sub_indexes.push(IndexMeta {
                            object_id: ext_sub.table_meta.object_id,
                            index_id: 1,
                            name: format!("PK_{}", ext_sub.table_meta.table_name),
                            is_unique: true,
                            is_primary_key: true,
                            columns: pk_cols,
                        });
                    }
                }
                let mut sub_rel = RelScanSpec {
                    null_extended: false,
                    rel_idx: sub_idx,
                    display_name: format!(
                        "{}.{}",
                        ext_sub.table_meta.schema_name, ext_sub.table_meta.table_name
                    ),
                    table_meta: ext_sub.table_meta,
                    alias: sub_alias_low.clone(),
                    alias_lower: sub_alias_low.clone(),
                    stats: sub_stats,
                    indexes: sub_indexes,
                    needed_cols: Vec::new(),
                    col_alias_map: ext_sub.col_alias_map,
                    base_filters: Vec::new(),
                    selectivity: 1.0,
                };

                let mut corr_preds = Vec::new();
                let mut has_corr_eq = false;
                let mut touched_outer = HashSet::new();

                if let Some(dw) = ext_sub.derived_where {
                    if !expr_is_supported(&dw) {
                        return None;
                    }
                    let res = resolve_subquery_expr(&dw, &sub_rel, &orig_sub_alias, &[])?;
                    split_conjuncts(&res, &mut sub_rel.base_filters);
                }

                let sw = sq.where_clause.as_ref()?;
                if !expr_is_supported(sw) {
                    return None;
                }
                let mut sw_conjs = Vec::new();
                split_conjuncts(sw, &mut sw_conjs);
                for c in sw_conjs {
                    let res = resolve_subquery_expr(
                        &c,
                        &sub_rel,
                        &orig_sub_alias,
                        &rels[..orig_rel_count],
                    )?;
                    let touches_sub = expr_touches_alias_lower(&res, &sub_alias_low);
                    let mut outer_hits = HashSet::new();
                    collect_expr_rel_indices(&res, &rels[..orig_rel_count], &mut outer_hits);
                    if touches_sub && outer_hits.is_empty() {
                        sub_rel.base_filters.push(res);
                    } else if touches_sub && !outer_hits.is_empty() {
                        if let Expr::BinaryOp {
                            op: BinaryOp::Eq,
                            left,
                            right,
                        } = &res
                            && extract_col_ref(left).is_some()
                            && extract_col_ref(right).is_some()
                        {
                            has_corr_eq = true;
                        }
                        touched_outer.extend(outer_hits);
                        corr_preds.push(res);
                    } else {
                        // Outer-only correlated constant inside EXISTS -> fallback cleanly
                        return None;
                    }
                }
                if !has_corr_eq {
                    return None;
                }

                let on_expr = combine_conjuncts(corr_preds)?;
                let syn_lhs = touched_outer.iter().fold(0usize, |m, &ri| m | (1 << ri));
                rels.push(sub_rel);
                raw_joins.push(RawJoinInput {
                    syn_lhs,
                    right_rel: sub_idx,
                    join_op: if negated { JoinOp::Anti } else { JoinOp::Semi },
                    hint: None,
                    on_expr: Some(on_expr),
                });
            }
            _ => return None,
        }
    }

    // Threshold check for single-table aggregates without joins/sublinks/hints/showplan
    if !cfg.force_for_showplan
        && sel.query_hints.join_hint.is_none()
        && rels.len() == 1
        && has_agg
    {
        let est_n = rels[0].stats.row_count as f64;
        let min_rows = if cfg.maxdop > 1 { 512.0 } else { PARALLEL_SCAN_MIN_ROWS };
        if est_n < min_rows {
            return None;
        }
    }

    let mut referenced_cols: Vec<HashSet<String>> = vec![HashSet::new(); rels.len()];

    // Decorrelated subqueries can push local filters directly to the scan.
    // Check those expressions under the same type rules as JOIN and WHERE.
    for rel in &rels[orig_rel_count..] {
        for filter in &rel.base_filters {
            resolve_and_canonicalize_expr(filter, &rels, &mut referenced_cols)?;
        }
    }

    // Rebind derived inner WHERE clauses onto rel.base_filters
    for (rel_idx, dw) in derived_wheres {
        // WHERE binds to the input relation, before projection aliases exist.
        let projection = std::mem::take(&mut rels[rel_idx].col_alias_map);
        let can = resolve_and_canonicalize_expr(
            &dw,
            &rels[rel_idx..=rel_idx],
            &mut referenced_cols[rel_idx..=rel_idx],
        )?;
        rels[rel_idx].col_alias_map = projection;
        split_conjuncts(&can, &mut rels[rel_idx].base_filters);
    }

    for ri in compute_nullable_rels(&raw_joins, rels.len()) {
        rels[ri].null_extended = true;
    }

    // Resolve projection, group_by, having, order_by, WHERE, and JOIN ON
    let mut group_by_can = Vec::with_capacity(q.group_by.len());
    let mut group_by_metas = Vec::with_capacity(q.group_by.len());
    for (gi, gb) in q.group_by.iter().enumerate() {
        let can = resolve_and_canonicalize_expr(gb, &rels[..orig_rel_count], &mut referenced_cols)?;
        let (ty, nullable) = infer_expr_type(&can, &rels);
        let meta = match &can {
            Expr::CompoundIdent(parts) if parts.len() == 2 => RowColMeta {
                rel_idx: rels
                    .iter()
                    .position(|r| r.alias_lower == parts[0])
                    .unwrap_or(usize::MAX),
                alias_lower: parts[0].clone(),
                col_name: parts[1].clone(),
                col_lower: parts[1].clone(),
                sql_type: ty,
                nullable,
                collation: projection_origin(&can, &rels).map(|(_, c)| column_collation(c)).unwrap_or_default(),
            },
            _ => RowColMeta {
                rel_idx: usize::MAX,
                alias_lower: String::new(),
                col_name: format!("__gb_{gi}"),
                col_lower: format!("__gb_{gi}"),
                sql_type: ty,
                nullable,
                collation: RowSchema::from_vec(rels.iter().flat_map(RelScanSpec::every_column).collect()).col_collation(&can),
            },
        };
        group_by_can.push(can);
        group_by_metas.push(meta);
    }

    let mut aggs: Vec<AggSpec> = Vec::new();
    let mut project_items = expand_select_items(
        &q.projection,
        &rels,
        orig_rel_count,
        has_agg,
        &group_by_can,
        &mut aggs,
        &mut referenced_cols,
    )?;

    let mut having_can = match &q.having {
        Some(h) => {
            let c = resolve_and_canonicalize_expr(h, &rels[..orig_rel_count], &mut referenced_cols)?;
            Some(rewrite_expr_with_aggs(&c, &rels, &group_by_can, &mut aggs))
        }
        None => None,
    };

    let proj_alias_map: HashMap<String, Expr> = q
        .projection
        .iter()
        .zip(project_items.iter())
        .filter_map(|(raw, (eval_e, cm))| {
            if let SelectItem::Expr {
                alias: Some(a), ..
            } = raw
            {
                Some((a.to_ascii_lowercase(), eval_e.clone()))
            } else if !cm.name.is_empty() {
                Some((cm.name.to_ascii_lowercase(), eval_e.clone()))
            } else {
                None
            }
        })
        .collect();

    let mut order_by_can = Vec::with_capacity(sel.order_by.len());
    for ob in &sel.order_by {
        let resolved = if let Expr::Int(s) = &ob.expr
            && let Ok(ord) = s.parse::<usize>()
            && ord >= 1
            && ord <= project_items.len()
        {
            project_items[ord - 1].0.clone()
        } else if let Expr::Ident(name) | Expr::QuotedIdent(name) = &ob.expr
            && let Some(mapped) = proj_alias_map.get(&name.to_ascii_lowercase())
        {
            mapped.clone()
        } else {
            let c = resolve_and_canonicalize_expr(
                &ob.expr,
                &rels[..orig_rel_count],
                &mut referenced_cols,
            )?;
            if has_agg {
                rewrite_expr_with_aggs(&c, &rels, &group_by_can, &mut aggs)
            } else {
                c
            }
        };
        order_by_can.push(OrderByExpr {
            expr: resolved,
            asc: ob.asc,
        });
    }

    // The binder refuses a column that is not grouped.
    if has_agg {
        let ungrouped = |parts: &[String]| !group_by_can.iter()
            .any(|key| matches!(key, Expr::CompoundIdent(k) if k == parts));
        if project_items.iter().map(|(e, _)| e).chain(&having_can).chain(order_by_can.iter().map(|o| &o.expr))
            .any(|e| any_column(e, &ungrouped))
        {
            return None;
        }
    }

    // Resolve all plain WHERE conjuncts
    let mut where_conjs: Vec<Expr> = Vec::with_capacity(raw_where_plain.len());
    for wc in &raw_where_plain {
        let w_can = resolve_and_canonicalize_expr(wc, &rels[..orig_rel_count], &mut referenced_cols)?;
        split_conjuncts(&w_can, &mut where_conjs);
    }

    // Resolve all JOIN ON clauses into canonical expressions
    let mut raw_join_ons: Vec<Vec<Expr>> = Vec::with_capacity(raw_joins.len());
    for rj in &raw_joins {
        let mut on_conjs = Vec::new();
        if let Some(on) = &rj.on_expr {
            let on_can = resolve_and_canonicalize_expr(on, &rels, &mut referenced_cols)?;
            split_conjuncts(&on_can, &mut on_conjs);
        }
        raw_join_ons.push(on_conjs);
    }

    reduce_outer_joins(&mut raw_joins, &raw_join_ons, &mut where_conjs, &rels);

    let mut nullable_rels = compute_nullable_rels(&raw_joins, rels.len());

    // PG 19 `clauses.c` #5: `NOT NULL` constant folding (`IS DISTINCT FROM`, `IS NULL`, `COALESCE`)
    let non_null_checker = |e: &Expr| -> bool {
        match e {
            Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::Money(_) | Expr::String { .. } | Expr::Binary(_) => true,
            Expr::CompoundIdent(parts) if parts.len() == 2 => rels
                .iter()
                .position(|r| r.alias_lower == parts[0])
                .is_some_and(|ri| {
                    !nullable_rels.contains(&ri) && !can_expr_be_null(e, &rels[ri..=ri], &[])
                }),
            _ => false,
        }
    };
    let mut simplified_where = Vec::with_capacity(where_conjs.len());
    for wc in where_conjs {
        let sw = simplify_expr_with_nullability(&wc, &non_null_checker);
        if matches!(sw, Expr::Bool(true)) {
            continue;
        }
        split_conjuncts(&sw, &mut simplified_where);
    }
    where_conjs = simplified_where;
    for conjs in &mut raw_join_ons {
        for c in conjs.iter_mut() {
            *c = simplify_expr_with_nullability(c, &non_null_checker);
        }
    }
    for (pe, _) in &mut project_items {
        *pe = simplify_expr_with_nullability(pe, &non_null_checker);
    }
    if let Some(h) = having_can {
        having_can = Some(simplify_expr_with_nullability(&h, &non_null_checker));
    }

    // PG 19 `analyzejoins.c` #6: Useless Outer Join Elimination & Self-Join Elimination (SJE)
    let mut active = vec![true; rels.len()];
    let mut active_edge = vec![true; raw_joins.len()];

    loop {
        let mut eliminated = false;
        for ji in 0..raw_joins.len() {
            if !active_edge[ji] || !matches!(raw_joins[ji].join_op, JoinOp::Left) {
                continue;
            }
            let r_idx = raw_joins[ji].right_rel;
            let r_alias = &rels[r_idx].alias_lower;
            // Must not be referenced in any output, filter, or other join
            let used_elsewhere = project_items.iter().any(|(e, _)| expr_touches_alias_lower(e, r_alias))
                || where_conjs.iter().any(|e| expr_touches_alias_lower(e, r_alias))
                || group_by_can.iter().any(|e| expr_touches_alias_lower(e, r_alias))
                || having_can.as_ref().is_some_and(|e| expr_touches_alias_lower(e, r_alias))
                || order_by_can.iter().any(|o| expr_touches_alias_lower(&o.expr, r_alias))
                || aggs.iter().any(|a| match &a.kind {
                    AggFuncKind::CountStar => false,
                    AggFuncKind::CountExpr(e) | AggFuncKind::CountDistinct(e) | AggFuncKind::Sum(e)
                    | AggFuncKind::Avg(e) | AggFuncKind::Min(e) | AggFuncKind::Max(e) => expr_touches_alias_lower(e, r_alias),
                    AggFuncKind::CombineAvg { .. } => true,
                })
                || raw_join_ons.iter().enumerate().any(|(oji, conjs)| {
                    oji != ji
                        && active_edge[oji]
                        && conjs.iter().any(|e| expr_touches_alias_lower(e, r_alias))
                })
                || raw_joins.iter().enumerate().any(|(oji, rj)| {
                    oji != ji && active_edge[oji] && (rj.syn_lhs & (1 << r_idx)) != 0
                });
            if used_elsewhere {
                continue;
            }
            // Collect RHS equality columns from this LEFT JOIN's ON clause
            let mut rhs_eq_cols = Vec::new();
            for c in &raw_join_ons[ji] {
                if let Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left,
                    right,
                } = c
                    && let (Some((Some(la), lc)), Some((Some(ra), rc))) =
                        (extract_col_ref(left), extract_col_ref(right))
                    && !la.eq_ignore_ascii_case(&ra)
                {
                    if la.eq_ignore_ascii_case(r_alias) {
                        rhs_eq_cols.push(lc.to_ascii_lowercase());
                    } else if ra.eq_ignore_ascii_case(r_alias) {
                        rhs_eq_cols.push(rc.to_ascii_lowercase());
                    }
                }
            }
            if rel_is_unique_on_cols(&rels[r_idx], &rhs_eq_cols) {
                active_edge[ji] = false;
                active[r_idx] = false;
                eliminated = true;
            }
        }
        if !eliminated {
            break;
        }
    }

    // Self-Join Elimination (SJE): remove redundant self-joins on matching PK/UNIQUE NOT NULL columns
    let all_surviving_inner = raw_joins
        .iter()
        .enumerate()
        .filter(|(ji, _)| active_edge[*ji])
        .all(|(_, rj)| matches!(rj.join_op, JoinOp::Inner | JoinOp::Cross));
    if all_surviving_inner {
        loop {
            let mut merged_one = false;
            for ji in 0..raw_joins.len() {
                if !active_edge[ji] || raw_joins[ji].join_op != JoinOp::Inner {
                    continue;
                }
                let r_idx = raw_joins[ji].right_rel;
                if !active[r_idx] {
                    continue;
                }
                let r_alias = rels[r_idx].alias_lower.clone();

                // Check if ON equates r_idx with a single active left rel `l_idx` of the SAME table on PK/UNIQUE NOT NULL
                let mut paired_l: Option<usize> = None;
                let mut same_col_pairs: Vec<String> = Vec::new();
                let mut simple_eqs_only = !raw_join_ons[ji].is_empty();
                for c in &raw_join_ons[ji] {
                    if let Expr::BinaryOp {
                        op: BinaryOp::Eq,
                        left,
                        right,
                    } = c
                        && let (Some((Some(la), lc)), Some((Some(ra), rc))) =
                            (extract_col_ref(left), extract_col_ref(right))
                        && lc.eq_ignore_ascii_case(&rc)
                    {
                        let other_alias = if la.eq_ignore_ascii_case(&r_alias) {
                            ra.to_ascii_lowercase()
                        } else if ra.eq_ignore_ascii_case(&r_alias) {
                            la.to_ascii_lowercase()
                        } else {
                            simple_eqs_only = false;
                            break;
                        };
                        if let Some(li) = rels
                            .iter()
                            .position(|r| r.alias_lower == other_alias && active[r.rel_idx])
                            && li != r_idx
                        {
                            if paired_l.is_none_or(|p| p == li) {
                                paired_l = Some(li);
                                same_col_pairs.push(lc.to_ascii_lowercase());
                            } else {
                                simple_eqs_only = false;
                                break;
                            }
                        } else {
                            simple_eqs_only = false;
                            break;
                        }
                    } else {
                        simple_eqs_only = false;
                        break;
                    }
                }
                if let Some(l_idx) = paired_l
                    && simple_eqs_only
                    && rels[l_idx].table_meta.object_id == rels[r_idx].table_meta.object_id
                    && rels[l_idx].table_meta.schema_name == rels[r_idx].table_meta.schema_name
                    // `a.k = b.k` also removes the rows with a NULL.
                    && same_col_pairs.iter().all(|sc| rels[r_idx].table_meta.columns.iter()
                        .find(|c| c.name.eq_ignore_ascii_case(sc)).is_some_and(|c| !c.nullable || c.is_primary_key))
                    && rels[r_idx].indexes.iter().any(|ix| {
                        (ix.is_primary_key || ix.is_unique)
                            && !ix.columns.is_empty()
                            && ix.columns.iter().all(|ic| {
                                same_col_pairs.iter().any(|sc| sc.eq_ignore_ascii_case(ic))
                                    && rels[r_idx]
                                        .table_meta
                                        .columns
                                        .iter()
                                        .find(|c| c.name.eq_ignore_ascii_case(ic))
                                        .is_some_and(|c| !c.nullable || c.is_primary_key)
                            })
                    })
                {
                    let l_alias = rels[l_idx].alias_lower.clone();
                    for (pe, _) in &mut project_items {
                        *pe = rebind_alias_lower_in_expr(pe, &r_alias, &l_alias);
                    }
                    for w in &mut where_conjs {
                        *w = rebind_alias_lower_in_expr(w, &r_alias, &l_alias);
                    }
                    for gb in &mut group_by_can {
                        *gb = rebind_alias_lower_in_expr(gb, &r_alias, &l_alias);
                    }
                    for gm in &mut group_by_metas {
                        if gm.rel_idx == r_idx {
                            gm.rel_idx = l_idx;
                            gm.alias_lower = l_alias.clone();
                        }
                    }
                    if let Some(h) = &mut having_can {
                        *h = rebind_alias_lower_in_expr(h, &r_alias, &l_alias);
                    }
                    for ob in &mut order_by_can {
                        ob.expr = rebind_alias_lower_in_expr(&ob.expr, &r_alias, &l_alias);
                    }
                    for agg in &mut aggs {
                        match &mut agg.kind {
                            AggFuncKind::CountExpr(e)
                            | AggFuncKind::CountDistinct(e)
                            | AggFuncKind::Sum(e)
                            | AggFuncKind::Avg(e)
                            | AggFuncKind::Min(e)
                            | AggFuncKind::Max(e) => {
                                *e = rebind_alias_lower_in_expr(e, &r_alias, &l_alias);
                            }
                            AggFuncKind::CountStar | AggFuncKind::CombineAvg { .. } => {}
                        }
                    }
                    for (oji, conjs) in raw_join_ons.iter_mut().enumerate() {
                        if oji != ji && active_edge[oji] {
                            for c in conjs.iter_mut() {
                                *c = rebind_alias_lower_in_expr(c, &r_alias, &l_alias);
                            }
                        }
                    }
                    let extra_filters: Vec<Expr> = rels[r_idx]
                        .base_filters
                        .iter()
                        .map(|f| rebind_alias_lower_in_expr(f, &r_alias, &l_alias))
                        .collect();
                    for f in extra_filters {
                        if !rels[l_idx].base_filters.contains(&f) {
                            rels[l_idx].base_filters.push(f);
                        }
                    }
                    active_edge[ji] = false;
                    active[r_idx] = false;
                    merged_one = true;
                }
            }
            if !merged_one {
                break;
            }
        }
    }

    // Compact surviving active relations to contiguous indices 0..m
    let mut old_to_new: Vec<Option<usize>> = vec![None; rels.len()];
    let mut new_rels: Vec<RelScanSpec> = Vec::new();
    for (old_i, mut r) in rels.into_iter().enumerate() {
        if active[old_i] {
            let new_i = new_rels.len();
            old_to_new[old_i] = Some(new_i);
            r.rel_idx = new_i;
            new_rels.push(r);
        }
    }
    rels = new_rels;
    for gm in &mut group_by_metas {
        if gm.rel_idx != usize::MAX {
            gm.rel_idx = old_to_new.get(gm.rel_idx).and_then(|x| *x).unwrap_or(usize::MAX);
        }
    }

    // Remap surviving raw_joins into compacted indices
    let mut compacted_joins: Vec<(RawJoinInput, Vec<Expr>)> = Vec::new();
    for (ji, mut rj) in raw_joins.into_iter().enumerate() {
        if !active_edge[ji] {
            continue;
        }
        let Some(new_r) = old_to_new[rj.right_rel] else {
            continue;
        };
        let mut new_lhs = 0usize;
        for (old_k, mapped) in old_to_new.iter().enumerate() {
            if let Some(nk) = mapped
                && (rj.syn_lhs & (1 << old_k)) != 0
            {
                new_lhs |= 1 << nk;
            }
        }
        rj.right_rel = new_r;
        rj.syn_lhs = new_lhs;
        compacted_joins.push((rj, std::mem::take(&mut raw_join_ons[ji])));
    }

    // Recompute referenced_cols cleanly from surviving expressions
    referenced_cols = vec![HashSet::new(); rels.len()];
    for (e, _) in &project_items {
        collect_all_expr_refs(e, &rels, &mut referenced_cols);
    }
    for gb in &group_by_can {
        collect_all_expr_refs(gb, &rels, &mut referenced_cols);
    }
    if let Some(h) = &having_can {
        collect_all_expr_refs(h, &rels, &mut referenced_cols);
    }
    for ob in &order_by_can {
        collect_all_expr_refs(&ob.expr, &rels, &mut referenced_cols);
    }
    for w in &where_conjs {
        collect_all_expr_refs(w, &rels, &mut referenced_cols);
    }
    for r in &rels {
        for f in &r.base_filters {
            collect_all_expr_refs(f, &rels, &mut referenced_cols);
        }
    }
    for (_, on_conjs) in &compacted_joins {
        for c in on_conjs {
            collect_all_expr_refs(c, &rels, &mut referenced_cols);
        }
    }
    for agg in &aggs {
        match &agg.kind {
            AggFuncKind::CountExpr(e)
            | AggFuncKind::CountDistinct(e)
            | AggFuncKind::Sum(e)
            | AggFuncKind::Avg(e)
            | AggFuncKind::Min(e)
            | AggFuncKind::Max(e) => collect_all_expr_refs(e, &rels, &mut referenced_cols),
            AggFuncKind::CountStar | AggFuncKind::CombineAvg { .. } => {}
        }
    }

    // Recompute nullable_rels over compacted joins
    nullable_rels = compute_nullable_rels(compacted_joins.iter().map(|(join, _)| join), rels.len());

    // Build EquivalenceSet and partition WHERE / JOIN ON conjuncts
    let mut equiv = EquivalenceSet::new();
    let mut residual_where_multi: Vec<Expr> = Vec::new();
    let all_inner = compacted_joins
        .iter()
        .all(|(j, _)| matches!(j.join_op, JoinOp::Inner | JoinOp::Cross));

    for c in where_conjs {
        let mut touched = HashSet::new();
        collect_expr_rel_indices(&c, &rels, &mut touched);
        if touched.len() == 1 {
            let r_idx = *touched.iter().next().unwrap();
            if nullable_rels.contains(&r_idx) {
                residual_where_multi.push(c);
                continue;
            }
            if let Expr::BinaryOp {
                op: BinaryOp::Eq,
                left,
                right,
            } = &c
            {
                if let (Some((_, col)), true) = (extract_col_ref(left), is_const_literal(right)) {
                    equiv.add_const_equality(
                        EquivMember {
                            rel_idx: r_idx,
                            rel_alias: rels[r_idx].alias_lower.clone(),
                            col_name: col.to_ascii_lowercase(),
                        },
                        right.as_ref().clone(),
                    );
                } else if let (true, Some((_, col))) =
                    (is_const_literal(left), extract_col_ref(right))
                {
                    equiv.add_const_equality(
                        EquivMember {
                            rel_idx: r_idx,
                            rel_alias: rels[r_idx].alias_lower.clone(),
                            col_name: col.to_ascii_lowercase(),
                        },
                        left.as_ref().clone(),
                    );
                }
            }
            rels[r_idx].base_filters.push(c);
        } else if touched.len() == 2
            && let Expr::BinaryOp {
                op: BinaryOp::Eq,
                left,
                right,
            } = &c
            && let (Some((Some(la), lc)), Some((Some(ra), rc))) =
                (extract_col_ref(left), extract_col_ref(right))
            && let (Some(ri), Some(rj)) = (
                rels.iter().position(|r| r.alias_lower == la.to_ascii_lowercase()),
                rels.iter().position(|r| r.alias_lower == ra.to_ascii_lowercase()),
            )
            && !nullable_rels.contains(&ri)
            && !nullable_rels.contains(&rj)
        {
            equiv.add_equality(
                EquivMember {
                    rel_idx: ri,
                    rel_alias: rels[ri].alias_lower.clone(),
                    col_name: lc.to_ascii_lowercase(),
                },
                EquivMember {
                    rel_idx: rj,
                    rel_alias: rels[rj].alias_lower.clone(),
                    col_name: rc.to_ascii_lowercase(),
                },
            );
            residual_where_multi.push(c);
        } else {
            residual_where_multi.push(c);
        }
    }

    let mut join_edges: Vec<JoinEdge> = Vec::with_capacity(compacted_joins.len());
    let mut special_joins: Vec<SpecialJoinInfo> = Vec::new();
    let mut all_inner_eq_pairs: Vec<(usize, String, usize, String)> = Vec::new();
    let mut all_inner_extra_preds: Vec<Expr> = Vec::new();

    for (rj, on_conjs) in compacted_joins {
        let mut eq_keys = Vec::new();
        let mut extra_preds = Vec::new();
        for c in on_conjs {
            if let Expr::BinaryOp {
                op: BinaryOp::Eq,
                left,
                right,
            } = &c
                && let (Some((Some(la), lc)), Some((Some(ra), rc))) =
                    (extract_col_ref(left), extract_col_ref(right))
                && let (Some(ri), Some(rj_idx)) = (
                    rels.iter().position(|r| r.alias_lower == la.to_ascii_lowercase()),
                    rels.iter().position(|r| r.alias_lower == ra.to_ascii_lowercase()),
                )
                && ri != rj_idx
                // Only a pair across an outer join is a key of it.
                && (matches!(rj.join_op, JoinOp::Inner) || ri == rj.right_rel || rj_idx == rj.right_rel)
            {
                let pair = (ri, lc.to_ascii_lowercase(), rj_idx, rc.to_ascii_lowercase());
                eq_keys.push(pair.clone());
                if matches!(rj.join_op, JoinOp::Inner) {
                    equiv.add_equality(
                        EquivMember {
                            rel_idx: ri,
                            rel_alias: rels[ri].alias_lower.clone(),
                            col_name: pair.1.clone(),
                        },
                        EquivMember {
                            rel_idx: rj_idx,
                            rel_alias: rels[rj_idx].alias_lower.clone(),
                            col_name: pair.3.clone(),
                        },
                    );
                    all_inner_eq_pairs.push(pair);
                    // An outer join may already have joined the two relations.
                    if nullable_rels.contains(&ri) || nullable_rels.contains(&rj_idx) {
                        all_inner_extra_preds.push(c);
                    }
                }
            } else if matches!(rj.join_op, JoinOp::Inner | JoinOp::Cross) {
                let mut touched = HashSet::new();
                collect_expr_rel_indices(&c, &rels, &mut touched);
                if touched.len() == 1 {
                    let idx = *touched.iter().next().unwrap();
                    if !nullable_rels.contains(&idx) {
                        rels[idx].base_filters.push(c);
                    } else {
                        all_inner_extra_preds.push(c);
                    }
                } else {
                    all_inner_extra_preds.push(c);
                }
            } else {
                extra_preds.push(c);
            }
        }

        if !matches!(rj.join_op, JoinOp::Inner | JoinOp::Cross) {
            // Canonicalize JoinOp::Right into JoinOp::Left inside DP (swap syn_lhs/syn_rhs)
            let (canon_op, syn_lhs, syn_rhs) = if rj.join_op == JoinOp::Right {
                (JoinOp::Left, 1usize << rj.right_rel, rj.syn_lhs)
            } else {
                (rj.join_op, rj.syn_lhs, 1usize << rj.right_rel)
            };
            // Minimal LHS = relations actually referenced in this outer join's clauses (if subset of syn_lhs),
            // allowing Identity 1/2 reordering across INNER/LEFT joins!
            let mut needed_lhs = 0usize;
            for &(ri, _, rj_i, _) in &eq_keys {
                if (syn_lhs & (1 << ri)) != 0 {
                    needed_lhs |= 1 << ri;
                }
                if (syn_lhs & (1 << rj_i)) != 0 {
                    needed_lhs |= 1 << rj_i;
                }
            }
            for ep in &extra_preds {
                let mut t = HashSet::new();
                collect_expr_rel_indices(ep, &rels, &mut t);
                for ri in t {
                    if (syn_lhs & (1 << ri)) != 0 {
                        needed_lhs |= 1 << ri;
                    }
                }
            }
            let min_lhs = if needed_lhs != 0 && canon_op != JoinOp::Full {
                needed_lhs
            } else {
                syn_lhs
            };
            special_joins.push(SpecialJoinInfo {
                min_lhs,
                min_rhs: syn_rhs,
                syn_lhs,
                syn_rhs,
                join_op: canon_op,
                hint: rj.hint,
                eq_pairs: eq_keys.clone(),
                extra_preds: extra_preds.clone(),
            });
        }

        join_edges.push(JoinEdge {
            right_rel: rj.right_rel,
            join_op: rj.join_op,
            hint: rj.hint,
            eq_keys,
            extra_preds,
        });
    }

    // Propagate EquivalenceSet inferred constants + transitive join edges on non-nullable rels
    for (rel_idx, pred) in equiv.implied_const_filters() {
        if !nullable_rels.contains(&rel_idx) && !rels[rel_idx].base_filters.contains(&pred) {
            if let Expr::BinaryOp {
                op: BinaryOp::Eq,
                left,
                ..
            } = &pred
                && let Some((_, col)) = extract_col_ref(left)
            {
                referenced_cols[rel_idx].insert(col.to_ascii_lowercase());
            }
            rels[rel_idx].base_filters.push(pred);
        }
    }
    for (a, b) in equiv.implied_join_pairs() {
        if !nullable_rels.contains(&a.rel_idx) && !nullable_rels.contains(&b.rel_idx) {
            let pair = (a.rel_idx, a.col_name, b.rel_idx, b.col_name);
            let rev = (pair.2, pair.3.clone(), pair.0, pair.1.clone());
            if !all_inner_eq_pairs.contains(&pair) && !all_inner_eq_pairs.contains(&rev) {
                all_inner_eq_pairs.push(pair);
            }
        }
    }
    if all_inner {
        let mut remaining_multi = Vec::new();
        for c in residual_where_multi {
            if let Expr::BinaryOp {
                op: BinaryOp::Eq,
                left,
                right,
            } = &c
                && let (Some((Some(la), lc)), Some((Some(ra), rc))) =
                    (extract_col_ref(left), extract_col_ref(right))
                && let (Some(ri), Some(rj)) = (
                    rels.iter().position(|r| r.alias_lower == la.to_ascii_lowercase()),
                    rels.iter().position(|r| r.alias_lower == ra.to_ascii_lowercase()),
                )
                && ri != rj
            {
                let pair = (ri, lc.to_ascii_lowercase(), rj, rc.to_ascii_lowercase());
                let rev = (pair.2, pair.3.clone(), pair.0, pair.1.clone());
                if !all_inner_eq_pairs.contains(&pair) && !all_inner_eq_pairs.contains(&rev) {
                    all_inner_eq_pairs.push(pair);
                }
            } else {
                remaining_multi.push(c);
            }
        }
        residual_where_multi = remaining_multi;
    }

    // Finalize projection pruning (`needed_cols`) and single-table selectivity on every RelScanSpec
    for (i, r) in rels.iter_mut().enumerate() {
        if referenced_cols[i].is_empty()
            && let Some(first_col) = r
                .table_meta
                .columns
                .iter()
                .find(|c| c.is_primary_key && !c.is_computed)
                .or_else(|| r.table_meta.columns.iter().find(|c| !c.is_computed))
        {
            referenced_cols[i].insert(first_col.name.to_ascii_lowercase());
        }
        let mut needed = Vec::new();
        for c in &r.table_meta.columns {
            if referenced_cols[i].contains(&c.name.to_ascii_lowercase()) {
                needed.push((c.name.clone(), c.sql_type.clone(), c.nullable, column_collation(c)));
            }
        }
        r.needed_cols = needed;

        let mut alias_set = HashSet::new();
        alias_set.insert(r.alias_lower.clone());
        let mut sel_acc = 1.0;
        for f in &r.base_filters {
            sel_acc *= estimate_predicate_selectivity(f, &alias_set, &r.stats, vars);
        }
        r.selectivity = sel_acc.clamp(1e-6, 1.0);
    }

    // PG 19 `planagg.c` #9: Fast-path MIN/MAX index optimization for single-table scalar aggregates
    if rels.len() == 1
        && has_agg
        && group_by_can.is_empty()
        && having_can.is_none()
        && residual_where_multi.is_empty()
        && !q.distinct
        && order_by_can.is_empty()
        && let Some(minmax_plan) = try_build_minmax_index_agg(&rels[0], &aggs)
    {
        let c = minmax_plan.cost();
        let final_plan = PhysicalPlan::Project {
            child: Box::new(minmax_plan),
            items: project_items,
            est_rows: 1.0,
            cost: Cost {
                startup: c.startup,
                total: c.total + CPU_OPERATOR_COST,
                rows: 1.0,
            },
        };
        return Some((final_plan, rels));
    }

    // Build single-relation access paths
    let n = rels.len();
    let mut base_paths: Vec<Vec<PhysicalPlan>> = Vec::with_capacity(n);
    for r in &rels {
        base_paths.push(build_single_rel_paths(r, vars, cfg));
    }
    let cheapest_base: Vec<PhysicalPlan> = base_paths.iter().map(|v| v[0].clone()).collect();
    let global_hint = sel
        .query_hints
        .join_hint
        .or_else(|| join_edges.iter().find_map(|e| e.hint));

    let root_paths = search_join_order(
        base_paths,
        &rels,
        &join_edges,
        &all_inner_eq_pairs,
        &special_joins,
        global_hint,
        sel.query_hints.force_order,
        cfg,
    )?;

    // Determine desired ORDER BY pathkeys for sort elision
    let desired_pk: Vec<PathKey> = order_by_can
        .iter()
        .filter_map(|ob| match &ob.expr {
            Expr::CompoundIdent(parts) if parts.len() == 2 => rels
                .iter()
                .position(|r| r.alias_lower == parts[0])
                .map(|ri| (ri, parts[1].clone(), ob.asc)),
            _ => None,
        })
        .collect();
    let can_elide_with_pk =
        !has_agg && !q.distinct && desired_pk.len() == order_by_can.len() && !desired_pk.is_empty();

    // Pick best root plan accounting for final Sort cost if pathkeys don't satisfy ORDER BY
    let mut best_plan = root_paths
        .into_iter()
        .min_by(|a, b| {
            let extra_sort_cost = |p: &PhysicalPlan| -> f64 {
                if !can_elide_with_pk || pathkeys_satisfy(p.pathkeys(), &desired_pk) {
                    return 0.0;
                }
                let r = p.est_rows().max(1.0);
                let pref = pathkeys_prefix_len(p.pathkeys(), &desired_pk);
                if pref > 0 && pref < desired_pk.len() {
                    let grp_sz = (r / 16.0).max(2.0);
                    r * grp_sz.log2().max(1.0) * CPU_OPERATOR_COST * 1.5
                } else {
                    r * r.log2().max(1.0) * CPU_OPERATOR_COST * 2.0
                }
            };
            let ca = a.cost().total + extra_sort_cost(a);
            let cb = b.cost().total + extra_sort_cost(b);
            ca.total_cmp(&cb)
        })?;

    // Apply any residual cross-table filters (outside ON/equijoin)
    let mut all_residual = residual_where_multi;
    all_residual.extend(all_inner_extra_preds);
    let has_residual_preds = !all_residual.is_empty();
    if !all_residual.is_empty()
        && let Some(pred) = combine_conjuncts(all_residual)
    {
        let est = (best_plan.est_rows() * 0.25).max(1.0);
        let c = best_plan.cost();
        best_plan = PhysicalPlan::Filter {
            child: Box::new(best_plan),
            pred,
            est_rows: est,
            cost: Cost {
                startup: c.startup,
                total: c.total + c.rows * CPU_OPERATOR_COST,
                rows: est,
            },
        };
    }

    // Aggregate stage (2-phase ParallelHashAggregate, competing with Eager Aggregation for star joins)
    if has_agg {
        let gb_pairs: Vec<(Expr, RowColMeta)> =
            group_by_can.into_iter().zip(group_by_metas).collect();
        let in_rows = best_plan.est_rows().max(1.0);
        let est_groups = if gb_pairs.is_empty() {
            1.0
        } else {
            (in_rows * 0.1).clamp(1.0, in_rows)
        };
        let workers = cfg.effective_workers();
        let agg_workers = if workers > 1 && in_rows >= 2048.0 && cfg.maxdop != 1 {
            workers
        } else {
            1
        };
        let c = best_plan.cost();
        let startup = c.total + in_rows * CPU_OPERATOR_COST * 2.0 / (agg_workers as f64);
        let full_agg = PhysicalPlan::ParallelHashAggregate {
            child: Box::new(best_plan),
            stage: AggStage::Full,
            group_by: gb_pairs.clone(),
            aggs: aggs.clone(),
            having: having_can.clone(),
            workers: agg_workers,
            est_rows: est_groups,
            cost: Cost {
                startup,
                total: startup + est_groups * CPU_TUPLE_COST,
                rows: est_groups,
            },
        };
        let eager_opt = if !has_residual_preds
            && special_joins.is_empty()
            && rels.len() >= 2
            && !sel.query_hints.force_order
        {
            try_build_eager_agg_plan(
                &cheapest_base,
                &rels,
                &all_inner_eq_pairs,
                &gb_pairs,
                &aggs,
                having_can.as_ref(),
                global_hint,
                cfg,
            )
        } else {
            None
        };
        best_plan = match eager_opt {
            Some(ep) if ep.cost().total < full_agg.cost().total => ep,
            _ => full_agg,
        };
    }

    // Parse TOP / OFFSET / FETCH limits
    let top_limit = q
        .top
        .as_ref()
        .and_then(|t| eval_const_usize(&t.expr, vars));
    let offset_val = sel
        .offset
        .as_ref()
        .and_then(|o| eval_const_usize(o, vars))
        .unwrap_or(0);
    let fetch_val = sel.fetch.as_ref().and_then(|f| eval_const_usize(f, vars));
    if (q.top.is_some() && top_limit.is_none())
        || (sel.offset.is_some() && eval_const_usize(sel.offset.as_ref().unwrap(), vars).is_none())
        || (sel.fetch.is_some() && fetch_val.is_none_or(|n| n == 0))
    {
        return None;
    }
    let eff_limit = fetch_val.or(top_limit);

    let best_plan = apply_final_operators(
        best_plan,
        q.distinct,
        &project_items,
        order_by_can,
        &desired_pk,
        can_elide_with_pk,
        offset_val,
        eff_limit,
    );
    Some((best_plan, rels))
}

fn compute_nullable_rels<'a>(joins: impl IntoIterator<Item = &'a RawJoinInput>, n_rels: usize) -> HashSet<usize> {
    let mut nulls = HashSet::new();
    for j in joins {
        match j.join_op {
            JoinOp::Left | JoinOp::AntiNullPad => {
                nulls.insert(j.right_rel);
            }
            JoinOp::Right => {
                for li in 0..n_rels {
                    if (j.syn_lhs & (1 << li)) != 0 {
                        nulls.insert(li);
                    }
                }
            }
            JoinOp::Full => {
                nulls.insert(j.right_rel);
                for li in 0..n_rels {
                    if (j.syn_lhs & (1 << li)) != 0 {
                        nulls.insert(li);
                    }
                }
            }
            JoinOp::Inner | JoinOp::Cross | JoinOp::Semi | JoinOp::Anti => {}
        }
    }
    nulls
}

fn reduce_outer_joins(
    raw_joins: &mut [RawJoinInput],
    raw_join_ons: &[Vec<Expr>],
    where_conjs: &mut Vec<Expr>,
    rels: &[RelScanSpec],
) {
    // PG 19 `prepjointree.c` #3: Outer Join Strength Reduction
    // (`LEFT -> INNER`, `RIGHT -> INNER`, `FULL -> LEFT/RIGHT/INNER`, `LEFT -> AntiNullPad`)
    for _pass in 0..2 {
        let mut changed_oj = false;
        for (ji, rj) in raw_joins.iter_mut().enumerate() {
            let r_idx = rj.right_rel;
            let lhs_mask = rj.syn_lhs;
            match rj.join_op {
                JoinOp::Left => {
                    if where_conjs
                        .iter()
                        .any(|w| expr_is_strict_for_rel(w, r_idx, rels))
                    {
                        rj.join_op = JoinOp::Inner;
                        changed_oj = true;
                    } else if let Some(null_pos) = where_conjs.iter().position(|w| {
                        expr_is_anti_null_check(w, r_idx, rels)
                    }) {
                        let r_alias = &rels[r_idx].alias_lower;
                        let other_where = where_conjs
                            .iter()
                            .enumerate()
                            .any(|(idx, w)| idx != null_pos && expr_touches_alias_lower(w, r_alias));
                        let other_joins = raw_join_ons.iter().enumerate().any(|(o_ji, conjs)| {
                            o_ji != ji && conjs.iter().any(|c| expr_touches_alias_lower(c, r_alias))
                        });
                        if !other_where && !other_joins {
                            rj.join_op = JoinOp::AntiNullPad;
                            where_conjs.remove(null_pos);
                            changed_oj = true;
                        }
                    }
                }
                JoinOp::Right => {
                    let strict_lhs = (0..rels.len()).any(|li| {
                        (lhs_mask & (1 << li)) != 0
                            && where_conjs.iter().any(|w| expr_is_strict_for_rel(w, li, rels))
                    });
                    if strict_lhs {
                        rj.join_op = JoinOp::Inner;
                        changed_oj = true;
                    }
                }
                JoinOp::Full => {
                    let strict_lhs = (0..rels.len()).any(|li| {
                        (lhs_mask & (1 << li)) != 0
                            && where_conjs.iter().any(|w| expr_is_strict_for_rel(w, li, rels))
                    });
                    let strict_rhs = where_conjs
                        .iter()
                        .any(|w| expr_is_strict_for_rel(w, r_idx, rels));
                    match (strict_lhs, strict_rhs) {
                        (true, true) => {
                            rj.join_op = JoinOp::Inner;
                            changed_oj = true;
                        }
                        (false, true) => {
                            rj.join_op = JoinOp::Right;
                            changed_oj = true;
                        }
                        (true, false) => {
                            rj.join_op = JoinOp::Left;
                            changed_oj = true;
                        }
                        (false, false) => {}
                    }
                }
                _ => {}
            }
        }
        if !changed_oj {
            break;
        }
    }

}

#[allow(clippy::too_many_arguments)]
fn search_join_order(
    mut base_paths: Vec<Vec<PhysicalPlan>>,
    rels: &[RelScanSpec],
    join_edges: &[JoinEdge],
    all_inner_eq_pairs: &[(usize, String, usize, String)],
    special_joins: &[SpecialJoinInfo],
    global_hint: Option<JoinHint>,
    force_order: bool,
    cfg: &PlannerConfig,
) -> Option<Vec<PhysicalPlan>> {
    let n = rels.len();
    // PG 19 Join Search: unified bitmask DP for n <= 10, deterministic greedy + GEQO for n > 10
    let root_paths: Vec<PhysicalPlan> = if n == 1 {
        base_paths.remove(0)
    } else if !force_order && n <= 10 {
        let mut dp: HashMap<usize, Vec<PhysicalPlan>> = HashMap::new();
        for (i, p) in base_paths.into_iter().enumerate() {
            dp.insert(1usize << i, p);
        }

        for level in 2..=n {
            for mask in 1usize..(1usize << n) {
                if mask.count_ones() as usize != level {
                    continue;
                }
                let mut subset_paths: Vec<PhysicalPlan> = Vec::new();
                let mut connected_found = false;
                let mut sub = (mask - 1) & mask;
                let mut splits = Vec::new();
                while sub > 0 {
                    let other = mask ^ sub;
                    if other > 0
                        && let Some((legal_op, sj_opt)) =
                            join_is_legal_for_dp(sub, other, special_joins)
                    {
                        let (eq_exprs, eq_pairs, extra_p, eff_op, eff_hint) = match sj_opt {
                            Some(sji) => {
                                let sj = &special_joins[sji];
                                let (ex, pr) = mask_eq_keys(sub, other, &sj.eq_pairs, rels);
                                (ex, pr, sj.extra_preds.as_slice(), legal_op, sj.hint.or(global_hint))
                            }
                            None => {
                                let (ex, pr) =
                                    mask_eq_keys(sub, other, all_inner_eq_pairs, rels);
                                let jop = if pr.is_empty() { JoinOp::Cross } else { JoinOp::Inner };
                                (ex, pr, [].as_slice(), jop, global_hint)
                            }
                        };
                        if !eq_pairs.is_empty() || sj_opt.is_some() {
                            connected_found = true;
                        }
                        splits.push((sub, other, eq_exprs, eq_pairs, extra_p, eff_op, eff_hint, sj_opt.is_some()));
                    }
                    sub = (sub - 1) & mask;
                }

                for (lm, rm, eq_exprs, eq_pairs, extra_p, jop, eff_hint, is_special) in splits {
                    if connected_found && eq_pairs.is_empty() && !is_special {
                        continue;
                    }
                    let Some(l_list) = dp.get(&lm) else {
                        continue;
                    };
                    let Some(r_list) = dp.get(&rm) else {
                        continue;
                    };
                    for lp in l_list {
                        for rp in r_list {
                            let est_rows = estimate_join_pair_rows(
                                lp.est_rows(),
                                rp.est_rows(),
                                jop,
                                &eq_pairs,
                                rels,
                            );
                            for cand in generate_join_candidates(
                                lp,
                                rp,
                                jop,
                                eff_hint,
                                &eq_exprs,
                                &eq_pairs,
                                extra_p,
                                est_rows,
                                rels,
                                cfg,
                            ) {
                                add_path(&mut subset_paths, cand);
                            }
                        }
                    }
                }
                if !subset_paths.is_empty() {
                    dp.insert(mask, subset_paths);
                }
            }
        }
        dp.remove(&((1usize << n) - 1))?
    } else if !force_order {
        geqo_join_search(
            &base_paths,
            special_joins,
            all_inner_eq_pairs,
            global_hint,
            rels,
            cfg,
        )?
    } else {
        // Left-deep ordered plan preserving FORCE ORDER
        let mut current = base_paths[0].clone();
        let mut cur_mask = 1usize;
        for edge in join_edges {
            let r_mask = 1usize << edge.right_rel;
            let r_list = &base_paths[edge.right_rel];
            let (eq_exprs, eq_pairs) = if matches!(edge.join_op, JoinOp::Inner) {
                mask_eq_keys(cur_mask, r_mask, all_inner_eq_pairs, rels)
            } else {
                let exprs = edge
                    .eq_keys
                    .iter()
                    .map(|(ra, ca, rb, cb)| {
                        (
                            Expr::CompoundIdent(vec![rels[*ra].alias_lower.clone(), ca.clone()]),
                            Expr::CompoundIdent(vec![rels[*rb].alias_lower.clone(), cb.clone()]),
                        )
                    })
                    .collect();
                (exprs, edge.eq_keys.clone())
            };
            let eff_hint = edge.hint.or(global_hint);
            let mut next_paths = Vec::new();
            for lp in &current {
                for rp in r_list {
                    let est_rows = estimate_join_pair_rows(
                        lp.est_rows(),
                        rp.est_rows(),
                        edge.join_op,
                        &eq_pairs,
                        rels,
                    );
                    for cand in generate_join_candidates(
                        lp,
                        rp,
                        edge.join_op,
                        eff_hint,
                        &eq_exprs,
                        &eq_pairs,
                        &edge.extra_preds,
                        est_rows,
                        rels,
                        cfg,
                    ) {
                        add_path(&mut next_paths, cand);
                    }
                }
            }
            cur_mask |= r_mask;
            current = next_paths;
        }
        current
    };

    Some(root_paths)
}

#[allow(clippy::too_many_arguments)]
fn apply_final_operators(
    mut best_plan: PhysicalPlan,
    distinct: bool,
    project_items: &[(Expr, ColumnMeta)],
    order_by_can: Vec<OrderByExpr>,
    desired_pk: &[PathKey],
    can_elide_with_pk: bool,
    offset_val: usize,
    eff_limit: Option<usize>,
) -> PhysicalPlan {
    // Distinct before/after Project
    if distinct {
        let c = best_plan.cost();
        let proj_est = best_plan.est_rows();
        best_plan = PhysicalPlan::Project {
            child: Box::new(best_plan),
            items: project_items.to_vec(),
            est_rows: proj_est,
            cost: Cost {
                startup: c.startup,
                total: c.total + proj_est * CPU_OPERATOR_COST,
                rows: proj_est,
            },
        };
        let d_est = (proj_est * 0.5).max(1.0);
        let c2 = best_plan.cost();
        best_plan = PhysicalPlan::Distinct {
            child: Box::new(best_plan),
            est_rows: d_est,
            cost: Cost {
                startup: c2.total,
                total: c2.total + proj_est * CPU_OPERATOR_COST,
                rows: d_est,
            },
        };
        if !order_by_can.is_empty() {
            let ob_after: Vec<OrderByExpr> = order_by_can
                .into_iter()
                .map(|ob| {
                    if let Some((_, cm)) = project_items.iter().find(|(e, _)| *e == ob.expr)
                        && !cm.name.is_empty()
                    {
                        OrderByExpr {
                            expr: Expr::Ident(cm.name.clone()),
                            asc: ob.asc,
                        }
                    } else {
                        OrderByExpr {
                            expr: ob.expr,
                            asc: ob.asc,
                        }
                    }
                })
                .collect();
            let c3 = best_plan.cost();
            if let Some(lim) = eff_limit {
                let out_rows = (lim as f64).min(d_est);
                best_plan = PhysicalPlan::TopNHeapSort {
                    child: Box::new(best_plan),
                    order_by: ob_after,
                    limit: lim,
                    offset: offset_val,
                    est_rows: out_rows,
                    cost: Cost {
                        startup: c3.total + d_est * ((lim + offset_val).max(2) as f64).log2() * CPU_OPERATOR_COST,
                        total: c3.total + d_est * ((lim + offset_val).max(2) as f64).log2() * CPU_OPERATOR_COST,
                        rows: out_rows,
                    },
                };
            } else {
                best_plan = PhysicalPlan::Sort {
                    child: Box::new(best_plan),
                    order_by: ob_after,
                    est_rows: d_est,
                    cost: Cost {
                        startup: c3.total + d_est * d_est.log2().max(1.0) * CPU_OPERATOR_COST * 2.0,
                        total: c3.total + d_est * d_est.log2().max(1.0) * CPU_OPERATOR_COST * 2.0,
                        rows: d_est,
                    },
                };
            }
        } else if eff_limit.is_some() || offset_val > 0 {
            let c3 = best_plan.cost();
            let out_rows = eff_limit.map(|l| (l as f64).min(d_est)).unwrap_or(d_est);
            best_plan = PhysicalPlan::Limit {
                child: Box::new(best_plan),
                limit: eff_limit,
                offset: offset_val,
                est_rows: out_rows,
                cost: c3,
            };
        }
    } else {
        // Non-distinct: Sort / IncrementalSort / TopNHeapSort (or elide!) before Project
        let sort_already_satisfied = can_elide_with_pk && pathkeys_satisfy(best_plan.pathkeys(), desired_pk);
        let presorted_prefix = if can_elide_with_pk {
            pathkeys_prefix_len(best_plan.pathkeys(), desired_pk)
        } else {
            0
        };
        if !order_by_can.is_empty() && !sort_already_satisfied {
            let c = best_plan.cost();
            let r = best_plan.est_rows().max(1.0);
            if presorted_prefix > 0 && presorted_prefix < order_by_can.len() {
                let out_rows = eff_limit.map(|l| (l as f64).min(r)).unwrap_or(r);
                let grp_sz = (r / 16.0).max(2.0);
                let inc_c = r * grp_sz.log2().max(1.0) * CPU_OPERATOR_COST * 1.5;
                best_plan = PhysicalPlan::IncrementalSort {
                    child: Box::new(best_plan),
                    presorted_keys: presorted_prefix,
                    order_by: order_by_can,
                    limit: eff_limit,
                    offset: offset_val,
                    est_rows: out_rows,
                    cost: Cost {
                        startup: c.startup + grp_sz.log2().max(1.0) * CPU_OPERATOR_COST,
                        total: c.total + inc_c + out_rows * CPU_TUPLE_COST,
                        rows: out_rows,
                    },
                };
            } else if let Some(lim) = eff_limit {
                let k = (lim + offset_val).max(2) as f64;
                let out_rows = (lim as f64).min(r);
                let sort_c = r * k.log2() * CPU_OPERATOR_COST;
                best_plan = PhysicalPlan::TopNHeapSort {
                    child: Box::new(best_plan),
                    order_by: order_by_can,
                    limit: lim,
                    offset: offset_val,
                    est_rows: out_rows,
                    cost: Cost {
                        startup: c.total + sort_c,
                        total: c.total + sort_c + out_rows * CPU_TUPLE_COST,
                        rows: out_rows,
                    },
                };
            } else {
                let sort_c = r * r.log2().max(1.0) * CPU_OPERATOR_COST * 2.0;
                best_plan = PhysicalPlan::Sort {
                    child: Box::new(best_plan),
                    order_by: order_by_can,
                    est_rows: r,
                    cost: Cost {
                        startup: c.total + sort_c,
                        total: c.total + sort_c + r * CPU_TUPLE_COST,
                        rows: r,
                    },
                };
            }
        } else if eff_limit.is_some() || offset_val > 0 {
            let c = best_plan.cost();
            let prev_rows = best_plan.est_rows().max(1.0);
            let out_rows = eff_limit
                .map(|l| (l as f64).min(best_plan.est_rows()))
                .unwrap_or(best_plan.est_rows());
            best_plan = PhysicalPlan::Limit {
                child: Box::new(best_plan),
                limit: eff_limit,
                offset: offset_val,
                est_rows: out_rows,
                cost: Cost {
                    startup: c.startup,
                    total: c.startup + (c.total - c.startup) * (out_rows / prev_rows).min(1.0),
                    rows: out_rows,
                },
            };
        }

        let c = best_plan.cost();
        let proj_est = best_plan.est_rows();
        best_plan = PhysicalPlan::Project {
            child: Box::new(best_plan),
            items: project_items.to_vec(),
            est_rows: proj_est,
            cost: Cost {
                startup: c.startup,
                total: c.total + proj_est * CPU_OPERATOR_COST,
                rows: proj_est,
            },
        };
    }

    let _ = sqlite_ident;

    best_plan
}
