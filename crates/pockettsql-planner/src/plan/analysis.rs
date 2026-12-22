use super::expr_resolve::*;
use super::*;

pub(super) fn expand_select_items(
    projection: &[SelectItem],
    rels: &[RelScanSpec],
    orig_rel_count: usize,
    has_agg_or_gb: bool,
    group_by_exprs: &[Expr],
    aggs: &mut Vec<AggSpec>,
    referenced_cols: &mut [HashSet<String>],
) -> Option<Vec<(Expr, ColumnMeta)>> {
    let mut items = Vec::new();
    let visible_rels = &rels[..orig_rel_count.min(rels.len())];
    for item in projection {
        match item {
            SelectItem::Wildcard => {
                if has_agg_or_gb {
                    return None;
                }
                for (i, r) in visible_rels.iter().enumerate() {
                    for c in r.table_meta.columns.iter().filter(|c| !c.hidden) {
                        if !r.col_alias_map.is_empty() {
                            return None;
                        }
                        let col_low = c.name.to_ascii_lowercase();
                        referenced_cols[i].insert(col_low.clone());
                        let expr = Expr::CompoundIdent(vec![r.alias_lower.clone(), col_low]);
                        items.push((
                            expr,
                            ColumnMeta::new(c.name.clone(), c.sql_type.clone(), r.null_extended || c.nullable, c.is_identity),
                        ));
                    }
                }
            }
            SelectItem::QualifiedWildcard(obj) => {
                if has_agg_or_gb {
                    return None;
                }
                let q = obj.table_name().to_ascii_lowercase();
                let (i, r) = visible_rels
                    .iter()
                    .enumerate()
                    .find(|(_, r)| r.alias_lower == q)?;
                for c in r.table_meta.columns.iter().filter(|c| !c.hidden) {
                    if !r.col_alias_map.is_empty() {
                        return None;
                    }
                    let col_low = c.name.to_ascii_lowercase();
                    referenced_cols[i].insert(col_low.clone());
                    let expr = Expr::CompoundIdent(vec![r.alias_lower.clone(), col_low]);
                    items.push((
                        expr,
                        ColumnMeta::new(c.name.clone(), c.sql_type.clone(), r.null_extended || c.nullable, c.is_identity),
                    ));
                }
            }
            SelectItem::Expr { expr, alias } => {
                let can_expr = resolve_and_canonicalize_expr(expr, rels, referenced_cols)?;
                let (ty, nullable, identity) = match projection_origin(&can_expr, rels) {
                    Some((r, c)) => (c.sql_type.clone(), r.null_extended || c.nullable, c.is_identity),
                    None => {
                        let (ty, nullable) = infer_expr_type(&can_expr, rels);
                        (ty, nullable, false)
                    }
                };
                let out_name = alias.clone().unwrap_or_else(|| match expr {
                    Expr::Ident(c) => c.clone(),
                    Expr::CompoundIdent(p) => p.last().cloned().unwrap_or_default(),
                    _ => String::new(),
                });
                let eval_expr = if has_agg_or_gb {
                    rewrite_expr_with_aggs(&can_expr, rels, group_by_exprs, aggs)
                } else {
                    can_expr
                };
                items.push((eval_expr, ColumnMeta::new(out_name, ty, nullable, identity)));
            }
        }
    }
    Some(items)
}

#[derive(Debug, Clone)]
pub(super) struct RawJoinInput {
    pub(super) syn_lhs: usize,
    pub(super) right_rel: usize,
    pub(super) join_op: JoinOp,
    pub(super) hint: Option<JoinHint>,
    pub(super) on_expr: Option<Expr>,
}

pub(super) fn expr_touches_alias_lower(expr: &Expr, alias_lower: &str) -> bool {
    match expr {
        Expr::CompoundIdent(parts) if parts.len() == 2 => parts[0].eq_ignore_ascii_case(alias_lower),
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Convert { expr, .. } => expr_touches_alias_lower(expr, alias_lower),
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            expr_touches_alias_lower(left, alias_lower)
                || expr_touches_alias_lower(right, alias_lower)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_touches_alias_lower(expr, alias_lower)
                || expr_touches_alias_lower(low, alias_lower)
                || expr_touches_alias_lower(high, alias_lower)
        }
        Expr::InList { expr, list, .. } => {
            expr_touches_alias_lower(expr, alias_lower)
                || list.iter().any(|x| expr_touches_alias_lower(x, alias_lower))
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_touches_alias_lower(expr, alias_lower)
                || expr_touches_alias_lower(pattern, alias_lower)
                || escape
                    .as_deref()
                    .is_some_and(|e| expr_touches_alias_lower(e, alias_lower))
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand
                .as_deref()
                .is_some_and(|o| expr_touches_alias_lower(o, alias_lower))
                || when_clauses.iter().any(|(w, t)| {
                    expr_touches_alias_lower(w, alias_lower)
                        || expr_touches_alias_lower(t, alias_lower)
                })
                || else_clause
                    .as_deref()
                    .is_some_and(|e| expr_touches_alias_lower(e, alias_lower))
        }
        Expr::FunctionCall { args, .. } => args.iter().any(|a| match a {
            FunctionArg::Star => false,
            FunctionArg::Expr(e) => expr_touches_alias_lower(e, alias_lower),
        }),
        _ => false,
    }
}

pub(super) fn rebind_alias_lower_in_expr(expr: &Expr, from_alias: &str, to_alias: &str) -> Expr {
    match expr {
        Expr::CompoundIdent(parts) if parts.len() == 2 && parts[0].eq_ignore_ascii_case(from_alias) => {
            Expr::CompoundIdent(vec![to_alias.to_string(), parts[1].clone()])
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(rebind_alias_lower_in_expr(expr, from_alias, to_alias)),
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(rebind_alias_lower_in_expr(expr, from_alias, to_alias)),
            negated: *negated,
        },
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Expr::IsDistinctFrom {
            left: Box::new(rebind_alias_lower_in_expr(left, from_alias, to_alias)),
            right: Box::new(rebind_alias_lower_in_expr(right, from_alias, to_alias)),
            negated: *negated,
        },
        Expr::BinaryOp { op, left, right } => Expr::BinaryOp {
            op: *op,
            left: Box::new(rebind_alias_lower_in_expr(left, from_alias, to_alias)),
            right: Box::new(rebind_alias_lower_in_expr(right, from_alias, to_alias)),
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(rebind_alias_lower_in_expr(expr, from_alias, to_alias)),
            low: Box::new(rebind_alias_lower_in_expr(low, from_alias, to_alias)),
            high: Box::new(rebind_alias_lower_in_expr(high, from_alias, to_alias)),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(rebind_alias_lower_in_expr(expr, from_alias, to_alias)),
            list: list
                .iter()
                .map(|x| rebind_alias_lower_in_expr(x, from_alias, to_alias))
                .collect(),
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            escape,
            negated,
        } => Expr::Like {
            expr: Box::new(rebind_alias_lower_in_expr(expr, from_alias, to_alias)),
            pattern: Box::new(rebind_alias_lower_in_expr(pattern, from_alias, to_alias)),
            escape: escape
                .as_ref()
                .map(|e| Box::new(rebind_alias_lower_in_expr(e, from_alias, to_alias))),
            negated: *negated,
        },
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        } => Expr::Cast {
            expr: Box::new(rebind_alias_lower_in_expr(expr, from_alias, to_alias)),
            sql_type: sql_type.clone(),
            is_try: *is_try,
        },
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(rebind_alias_lower_in_expr(o, from_alias, to_alias))),
            when_clauses: when_clauses
                .iter()
                .map(|(w, t)| {
                    (
                        rebind_alias_lower_in_expr(w, from_alias, to_alias),
                        rebind_alias_lower_in_expr(t, from_alias, to_alias),
                    )
                })
                .collect(),
            else_clause: else_clause
                .as_ref()
                .map(|e| Box::new(rebind_alias_lower_in_expr(e, from_alias, to_alias))),
        },
        Expr::FunctionCall {
            name,
            distinct,
            args,
            within_group,
            over,
            ignore_nulls,
        } => Expr::FunctionCall {
            name: name.clone(),
            distinct: *distinct,
            args: args
                .iter()
                .map(|a| match a {
                    FunctionArg::Star => FunctionArg::Star,
                    FunctionArg::Expr(e) => {
                        FunctionArg::Expr(rebind_alias_lower_in_expr(e, from_alias, to_alias))
                    }
                })
                .collect(),
            within_group: within_group.clone(),
            over: over.clone(),
            ignore_nulls: *ignore_nulls,
        },
        other => other.clone(),
    }
}

pub(super) fn expr_is_strict_for_rel(expr: &Expr, rel_idx: usize, rels: &[RelScanSpec]) -> bool {
    let mut touched = HashSet::new();
    collect_expr_rel_indices(expr, rels, &mut touched);
    if !touched.contains(&rel_idx) {
        return false;
    }
    match expr {
        Expr::BinaryOp { op, left, right } => match op {
            BinaryOp::And => {
                expr_is_strict_for_rel(left, rel_idx, rels)
                    || expr_is_strict_for_rel(right, rel_idx, rels)
            }
            BinaryOp::Or => {
                expr_is_strict_for_rel(left, rel_idx, rels)
                    && expr_is_strict_for_rel(right, rel_idx, rels)
            }
            BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge => true,
            _ => false,
        },
        Expr::IsNull { negated, .. } => *negated,
        Expr::Between { .. } | Expr::InList { .. } | Expr::Like { .. } => true,
        _ => false,
    }
}

pub(super) fn expr_is_anti_null_check(expr: &Expr, rel_idx: usize, rels: &[RelScanSpec]) -> bool {
    let Expr::IsNull { expr, negated: false } = expr else {
        return false;
    };
    let Some((Some(alias), col)) = extract_col_ref(expr) else {
        return false;
    };
    let r = &rels[rel_idx];
    if !r.alias_lower.eq_ignore_ascii_case(&alias) {
        return false;
    }
    r.table_meta
        .columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(&col))
        .is_some_and(|c| !c.nullable || c.is_primary_key)
}

pub(super) fn can_expr_be_null(expr: &Expr, rels: &[RelScanSpec], extra_conjs: &[Expr]) -> bool {
    match expr {
        Expr::Null => true,
        Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::Money(_) | Expr::String { .. } | Expr::Binary(_) => false,
        Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_) => {
            let Some((qual, col)) = extract_col_ref(expr) else {
                return true;
            };
            let rel_opt = match qual {
                Some(ref q) => rels.iter().find(|r| {
                    r.alias_lower.eq_ignore_ascii_case(q)
                        || r.table_meta.table_name.eq_ignore_ascii_case(q)
                }),
                None => {
                    let matching: Vec<_> = rels
                        .iter()
                        .filter(|r| {
                            r.table_meta
                                .columns
                                .iter()
                                .any(|c| c.name.eq_ignore_ascii_case(&col))
                        })
                        .collect();
                    if matching.len() == 1 {
                        matching.into_iter().next()
                    } else {
                        None
                    }
                }
            };
            let Some(r) = rel_opt else {
                return true;
            };
            let phys = r
                .col_alias_map
                .get(&col.to_ascii_lowercase())
                .map(|s| s.as_str())
                .unwrap_or(col.as_str());
            let cat_not_null = r
                .table_meta
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(phys))
                .is_some_and(|c| !c.nullable || c.is_primary_key);
            if cat_not_null {
                return false;
            }
            let has_not_null_filter = extra_conjs.iter().chain(r.base_filters.iter()).any(|f| {
                matches!(
                    f,
                    Expr::IsNull { expr: inner, negated: true }
                    if extract_col_ref(inner).is_some_and(|(iq, ic)| {
                        ic.eq_ignore_ascii_case(&col)
                            && iq.as_deref().is_none_or(|a| {
                                a.eq_ignore_ascii_case(&r.alias_lower)
                                    || a.eq_ignore_ascii_case(&r.table_meta.table_name)
                            })
                    })
                )
            });
            !has_not_null_filter
        }
        Expr::Cast { expr, is_try: false, .. } | Expr::Unary { expr, .. } => {
            can_expr_be_null(expr, rels, extra_conjs)
        }
        _ => true,
    }
}

pub(super) fn col_type_is_sqlite_ordered(ty: &SqlType) -> bool {
    matches!(
        ty,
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
}

#[derive(Debug, Clone)]
pub(super) struct SpecialJoinInfo {
    pub(super) min_lhs: usize,
    pub(super) min_rhs: usize,
    pub(super) syn_lhs: usize,
    pub(super) syn_rhs: usize,
    pub(super) join_op: JoinOp,
    pub(super) hint: Option<JoinHint>,
    pub(super) eq_pairs: Vec<(usize, String, usize, String)>,
    pub(super) extra_preds: Vec<Expr>,
}

pub(super) fn join_is_legal_for_dp(
    lm: usize,
    rm: usize,
    special_joins: &[SpecialJoinInfo],
) -> Option<(JoinOp, Option<usize>)> {
    let mask = lm | rm;
    let mut matched_idx: Option<usize> = None;

    for (idx, sj) in special_joins.iter().enumerate() {
        let sj_all = sj.min_lhs | sj.min_rhs;
        if (lm & sj_all) == sj_all || (rm & sj_all) == sj_all {
            continue;
        }
        let rhs_touches_mask = (mask & sj.min_rhs) != 0;
        let lhs_touches_mask = (mask & sj.min_lhs) != 0;
        if !rhs_touches_mask && !lhs_touches_mask {
            continue;
        }

        if (lm & sj.min_rhs) != 0 && (rm & sj.min_rhs) != 0 {
            return None;
        }
        if matches!(sj.join_op, JoinOp::Full) {
            if lm == sj.syn_lhs && rm == sj.syn_rhs {
                if matched_idx.is_some() {
                    return None;
                }
                matched_idx = Some(idx);
                continue;
            }
            return None;
        }

        let whole_lhs_in = (lm & sj.min_lhs) == sj.min_lhs;
        let whole_rhs_in = (rm & sj.min_rhs) == sj.min_rhs;
        if whole_lhs_in && whole_rhs_in && (lm & sj.syn_rhs) == 0 && (rm & sj.syn_lhs) == 0 {
            if matched_idx.is_some() {
                return None;
            }
            matched_idx = Some(idx);
            continue;
        }

        if rhs_touches_mask {
            return None;
        }
    }

    match matched_idx {
        Some(idx) => Some((special_joins[idx].join_op, Some(idx))),
        None => Some((JoinOp::Inner, None)),
    }
}

pub(super) fn collect_all_expr_refs(
    expr: &Expr,
    rels: &[RelScanSpec],
    referenced: &mut [HashSet<String>],
) {
    match expr {
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            if let Some(i) = rels.iter().position(|r| r.alias_lower == parts[0]) {
                referenced[i].insert(parts[1].to_ascii_lowercase());
            }
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            collect_all_expr_refs(expr, rels, referenced);
        }
        Expr::Convert { expr, style, .. } => {
            collect_all_expr_refs(expr, rels, referenced);
            if let Some(s) = style {
                collect_all_expr_refs(s, rels, referenced);
            }
        }
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            collect_all_expr_refs(left, rels, referenced);
            collect_all_expr_refs(right, rels, referenced);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_all_expr_refs(expr, rels, referenced);
            collect_all_expr_refs(low, rels, referenced);
            collect_all_expr_refs(high, rels, referenced);
        }
        Expr::InList { expr, list, .. } => {
            collect_all_expr_refs(expr, rels, referenced);
            for x in list {
                collect_all_expr_refs(x, rels, referenced);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            collect_all_expr_refs(expr, rels, referenced);
            collect_all_expr_refs(pattern, rels, referenced);
            if let Some(e) = escape {
                collect_all_expr_refs(e, rels, referenced);
            }
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            if let Some(o) = operand {
                collect_all_expr_refs(o, rels, referenced);
            }
            for (w, t) in when_clauses {
                collect_all_expr_refs(w, rels, referenced);
                collect_all_expr_refs(t, rels, referenced);
            }
            if let Some(e) = else_clause {
                collect_all_expr_refs(e, rels, referenced);
            }
        }
        Expr::FunctionCall { args, .. } => {
            for a in args {
                if let FunctionArg::Expr(e) = a {
                    collect_all_expr_refs(e, rels, referenced);
                }
            }
        }
        _ => {}
    }
}

/// Resolves an expression from inside a subquery (`sub_rel` first, fallback to `outer_rels`).
pub(super) fn resolve_subquery_expr(
    expr: &Expr,
    sub_rel: &RelScanSpec,
    sub_orig_alias: &str,
    outer_rels: &[RelScanSpec],
) -> Option<Expr> {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Money(_)
        | Expr::String { .. }
        | Expr::Binary(_)
        | Expr::Var(_)
        | Expr::SysVar(_) => Some(expr.clone()),
        Expr::Ident(col) | Expr::QuotedIdent(col) => {
            let col_low = col.to_ascii_lowercase();
            let phys = sub_rel
                .col_alias_map
                .get(&col_low)
                .map(|s| s.as_str())
                .unwrap_or(&col_low);
            if sub_rel
                .table_meta
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(phys))
            {
                return Some(Expr::CompoundIdent(vec![
                    sub_rel.alias_lower.clone(),
                    phys.to_string(),
                ]));
            }
            // Fallback to outer rels if unqualified
            let mut found = None;
            for r in outer_rels {
                let p = r
                    .col_alias_map
                    .get(&col_low)
                    .map(|s| s.as_str())
                    .unwrap_or(&col_low);
                if r.table_meta
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(p))
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((r.alias_lower.clone(), p.to_string()));
                }
            }
            found.map(|(a, c)| Expr::CompoundIdent(vec![a, c]))
        }
        Expr::CompoundIdent(parts) if parts.len() == 2 || parts.len() == 3 => {
            let alias_part = if parts.len() == 2 {
                parts[0].to_ascii_lowercase()
            } else {
                parts[1].to_ascii_lowercase()
            };
            let col_part = parts.last()?.to_ascii_lowercase();
            if alias_part == sub_orig_alias
                || alias_part == sub_rel.alias_lower
                || sub_rel.table_meta.table_name.eq_ignore_ascii_case(&alias_part)
            {
                let phys = sub_rel
                    .col_alias_map
                    .get(&col_part)
                    .map(|s| s.as_str())
                    .unwrap_or(&col_part);
                if sub_rel
                    .table_meta
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(phys))
                {
                    return Some(Expr::CompoundIdent(vec![
                        sub_rel.alias_lower.clone(),
                        phys.to_string(),
                    ]));
                }
            }
            outer_rels.iter().find_map(|r| {
                if r.alias_lower == alias_part || r.table_meta.table_name.eq_ignore_ascii_case(&alias_part)
                {
                    let phys = r
                        .col_alias_map
                        .get(&col_part)
                        .map(|s| s.as_str())
                        .unwrap_or(&col_part);
                    if r.table_meta
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(phys))
                    {
                        return Some(Expr::CompoundIdent(vec![
                            r.alias_lower.clone(),
                            phys.to_string(),
                        ]));
                    }
                }
                None
            })
        }
        Expr::Unary { op, expr } => Some(Expr::Unary {
            op: *op,
            expr: Box::new(resolve_subquery_expr(expr, sub_rel, sub_orig_alias, outer_rels)?),
        }),
        Expr::BinaryOp { op, left, right } => Some(Expr::BinaryOp {
            op: *op,
            left: Box::new(resolve_subquery_expr(left, sub_rel, sub_orig_alias, outer_rels)?),
            right: Box::new(resolve_subquery_expr(right, sub_rel, sub_orig_alias, outer_rels)?),
        }),
        Expr::IsNull { expr, negated } => Some(Expr::IsNull {
            expr: Box::new(resolve_subquery_expr(expr, sub_rel, sub_orig_alias, outer_rels)?),
            negated: *negated,
        }),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Some(Expr::Between {
            expr: Box::new(resolve_subquery_expr(expr, sub_rel, sub_orig_alias, outer_rels)?),
            low: Box::new(resolve_subquery_expr(low, sub_rel, sub_orig_alias, outer_rels)?),
            high: Box::new(resolve_subquery_expr(high, sub_rel, sub_orig_alias, outer_rels)?),
            negated: *negated,
        }),
        Expr::InList {
            expr,
            list,
            negated,
        } => Some(Expr::InList {
            expr: Box::new(resolve_subquery_expr(expr, sub_rel, sub_orig_alias, outer_rels)?),
            list: list
                .iter()
                .map(|x| resolve_subquery_expr(x, sub_rel, sub_orig_alias, outer_rels))
                .collect::<Option<Vec<_>>>()?,
            negated: *negated,
        }),
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        } => Some(Expr::Cast {
            expr: Box::new(resolve_subquery_expr(expr, sub_rel, sub_orig_alias, outer_rels)?),
            sql_type: sql_type.clone(),
            is_try: *is_try,
        }),
        _ => None,
    }
}

pub(super) fn try_build_minmax_index_agg(
    rel: &RelScanSpec,
    aggs: &[AggSpec],
) -> Option<PhysicalPlan> {
    if aggs.is_empty() {
        return None;
    }
    let mut eq_map: HashMap<String, Expr> = HashMap::new();
    for f in &rel.base_filters {
        if let Expr::BinaryOp {
            op: BinaryOp::Eq,
            left,
            right,
        } = f
        {
            if let (Some((_, c)), true) = (extract_col_ref(left), is_const_literal(right)) {
                eq_map.insert(c.to_ascii_lowercase(), right.as_ref().clone());
            } else if let (true, Some((_, c))) = (is_const_literal(left), extract_col_ref(right)) {
                eq_map.insert(c.to_ascii_lowercase(), left.as_ref().clone());
            } else {
                return None;
            }
        } else {
            return None;
        }
    }

    let mut targets = Vec::with_capacity(aggs.len());
    for agg in aggs {
        let (target_expr, is_max) = match &agg.kind {
            AggFuncKind::Min(e) => (e, false),
            AggFuncKind::Max(e) => (e, true),
            _ => return None,
        };
        let (_, col_name) = extract_col_ref(target_expr)?;
        let col_low = col_name.to_ascii_lowercase();
        let col_meta = rel
            .table_meta
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(&col_low))?;
        if !col_type_is_sqlite_ordered(&col_meta.sql_type) {
            return None;
        }

        let mut chosen_idx: Option<&IndexMeta> = None;
        let mut used_eqs: Vec<(String, Expr)> = Vec::new();
        for idx in &rel.indexes {
            if idx.columns.is_empty() {
                continue;
            }
            if eq_map.is_empty() {
                if idx.columns[0].eq_ignore_ascii_case(&col_low) {
                    chosen_idx = Some(idx);
                    break;
                }
            } else {
                let mut idx_eqs = Vec::new();
                let mut matched_target = false;
                for ic in &idx.columns {
                    let ic_low = ic.to_ascii_lowercase();
                    if ic_low == col_low && idx_eqs.len() == eq_map.len() {
                        matched_target = true;
                        break;
                    }
                    if let Some(v) = eq_map.get(&ic_low) {
                        idx_eqs.push((ic_low, v.clone()));
                    } else {
                        break;
                    }
                }
                if matched_target {
                    chosen_idx = Some(idx);
                    used_eqs = idx_eqs;
                    break;
                }
            }
        }
        let idx = chosen_idx?;
        targets.push(MinMaxTarget {
            agg_key: agg.key.clone(),
            col_name: col_meta.name.clone(),
            index_name: idx.name.clone(),
            is_max,
            sql_type: agg.sql_type.clone(),
            eq_preds: used_eqs,
        });
    }

    Some(PhysicalPlan::MinMaxIndexAgg {
        rel: rel.clone(),
        cost: Cost {
            startup: 0.0,
            total: 1.0 * (targets.len() as f64),
            rows: 1.0,
        },
        targets,
    })
}

