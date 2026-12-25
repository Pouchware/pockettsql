use std::collections::HashMap;

use pockettsql_parser::{BinaryOp, Expr, JoinType, QuerySpec, SelectItem, SelectStmt, SetExpr, TableFactor};

/// Splits an expression into top-level `AND` conjuncts.
pub fn split_conjuncts(expr: &Expr, out: &mut Vec<Expr>) {
    match expr {
        Expr::BinaryOp {
            op: BinaryOp::And,
            left,
            right,
        } => {
            split_conjuncts(left, out);
            split_conjuncts(right, out);
        }
        other => out.push(other.clone()),
    }
}

/// Joins conjuncts with `AND`.
pub fn combine_conjuncts(mut exprs: Vec<Expr>) -> Option<Expr> {
    if exprs.is_empty() {
        return None;
    }
    let mut acc = exprs.remove(0);
    for e in exprs {
        acc = Expr::BinaryOp {
            op: BinaryOp::And,
            left: Box::new(acc),
            right: Box::new(e),
        };
    }
    Some(acc)
}

fn eval_trivial_bool(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::Bool(b) => Some(*b),
        Expr::BinaryOp {
            op: BinaryOp::Eq,
            left,
            right,
        } => {
            if let (Expr::Int(a), Expr::Int(b)) = (left.as_ref(), right.as_ref()) {
                return Some(a == b);
            }
            if let (
                Expr::String { value: a, is_unicode: false },
                Expr::String { value: b, is_unicode: false },
            ) = (left.as_ref(), right.as_ref())
            {
                return Some(same_text(a, b));
            }
            None
        }
        Expr::BinaryOp {
            op: BinaryOp::Neq,
            left,
            right,
        } => {
            if let (Expr::Int(a), Expr::Int(b)) = (left.as_ref(), right.as_ref()) {
                return Some(a != b);
            }
            pockettsql_binder::binder::truth(expr)
        }
        _ => pockettsql_binder::binder::truth(expr),
    }
}

/// One side decides, but the other one has names, which must still be checked. The side that
/// decides comes first, so that the other one never runs.
fn decided(l: &Expr, r: &Expr, op: BinaryOp, value: bool) -> Option<Expr> {
    let (first, last) = if eval_trivial_bool(l) == Some(value) {
        (l, r)
    } else if eval_trivial_bool(r) == Some(value) {
        (r, l)
    } else {
        return None;
    };
    (!pockettsql_binder::binder::is_settled(last))
        .then(|| Expr::BinaryOp { op, left: Box::new(first.clone()), right: Box::new(last.clone()) })
}

/// PostgreSQL `prepjointree.c`-inspired trivial boolean simplification
/// (`1 = 1 AND P -> P`, `1 = 0 OR P -> P`).
pub fn simplify_bool_expr(expr: &Expr, changed: &mut bool) -> Expr {
    match expr {
        Expr::BinaryOp {
            op: BinaryOp::And,
            left,
            right,
        } => {
            let l = simplify_bool_expr(left, changed);
            let r = simplify_bool_expr(right, changed);
            if eval_trivial_bool(&l) == Some(true) {
                *changed = true;
                return r;
            }
            if eval_trivial_bool(&r) == Some(true) {
                *changed = true;
                return l;
            }
            if let Some(kept) = decided(&l, &r, BinaryOp::And, false) {
                *changed |= kept != *expr;
                return kept;
            }
            if eval_trivial_bool(&l) == Some(false) || eval_trivial_bool(&r) == Some(false) {
                *changed = true;
                return Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left: Box::new(Expr::Int("1".into())),
                    right: Box::new(Expr::Int("0".into())),
                };
            }
            Expr::BinaryOp {
                op: BinaryOp::And,
                left: Box::new(l),
                right: Box::new(r),
            }
        }
        Expr::BinaryOp {
            op: BinaryOp::Or,
            left,
            right,
        } => {
            let l = simplify_bool_expr(left, changed);
            let r = simplify_bool_expr(right, changed);
            if eval_trivial_bool(&l) == Some(false) {
                *changed = true;
                return r;
            }
            if eval_trivial_bool(&r) == Some(false) {
                *changed = true;
                return l;
            }
            if let Some(kept) = decided(&l, &r, BinaryOp::Or, true) {
                *changed |= kept != *expr;
                return kept;
            }
            if eval_trivial_bool(&l) == Some(true) || eval_trivial_bool(&r) == Some(true) {
                *changed = true;
                return Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left: Box::new(Expr::Int("1".into())),
                    right: Box::new(Expr::Int("1".into())),
                };
            }
            Expr::BinaryOp {
                op: BinaryOp::Or,
                left: Box::new(l),
                right: Box::new(r),
            }
        }
        other => other.clone(),
    }
}

fn contains_subquery_or_volatile(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } | Expr::QuantifiedCompare { .. } | Expr::NextValueFor { .. } => true,
        Expr::FunctionCall { name, over, .. } => {
            if over.is_some() {
                return true;
            }
            let fn_low = name.table_name().to_ascii_lowercase();
            matches!(fn_low.as_str(), "rand" | "newid" | "newsequentialid" | "getdate" | "sysdatetime" | "sysutcdatetime")
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } | Expr::Convert { expr, .. } | Expr::Collate { expr, .. } => {
            contains_subquery_or_volatile(expr)
        }
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } | Expr::AtTimeZone { expr: left, tz: right } => {
            contains_subquery_or_volatile(left) || contains_subquery_or_volatile(right)
        }
        Expr::Between { expr, low, high, .. } => {
            contains_subquery_or_volatile(expr)
                || contains_subquery_or_volatile(low)
                || contains_subquery_or_volatile(high)
        }
        Expr::InList { expr, list, .. } => {
            contains_subquery_or_volatile(expr) || list.iter().any(contains_subquery_or_volatile)
        }
        Expr::Like { expr, pattern, escape, .. } => {
            contains_subquery_or_volatile(expr)
                || contains_subquery_or_volatile(pattern)
                || escape.as_deref().is_some_and(contains_subquery_or_volatile)
        }
        Expr::Case { operand, when_clauses, else_clause } => {
            operand.as_deref().is_some_and(contains_subquery_or_volatile)
                || when_clauses.iter().any(|(w, t)| contains_subquery_or_volatile(w) || contains_subquery_or_volatile(t))
                || else_clause.as_deref().is_some_and(contains_subquery_or_volatile)
        }
        _ => false,
    }
}

fn derived_is_pushdown_safe(sub: &SelectStmt) -> bool {
    if !sub.ctes.is_empty() || sub.offset.is_some() || sub.fetch.is_some() {
        return false;
    }
    let SetExpr::Query(q) = &sub.body else {
        return false;
    };
    if q.top.is_some()
        || q.distinct
        || !q.group_by.is_empty()
        || q.group_by_sets.is_some()
        || q.having.is_some()
        || !q.window_defs.is_empty()
        || q.from.is_empty()
    {
        return false;
    }
    // Only substitute direct references. Substituting an arbitrary
    // expression may duplicate volatile evaluation or cross a window.
    // A star over a join cannot be rebound as an unqualified identifier.
    q.projection.iter().all(|item| match item {
        SelectItem::Expr { expr, .. } => matches!(
            expr, Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_)
        ),
        SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
            q.from.len() == 1 && q.from[0].joins.is_empty() && q.projection.len() == 1
        }
    })
}

/// Builds output-column mapping `lower_col_name -> inner_expr` for a pushdown-safe derived query.
/// Returns `(has_wildcard, map)`.
fn derived_output_map(q: &QuerySpec) -> (bool, HashMap<String, Expr>) {
    let mut has_wildcard = false;
    let mut map = HashMap::new();
    for item in &q.projection {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                has_wildcard = true;
            }
            SelectItem::Expr { expr, alias } => {
                if let Some(a) = alias {
                    map.insert(a.to_ascii_lowercase(), expr.clone());
                } else if let Expr::Ident(col) = expr {
                    map.insert(col.to_ascii_lowercase(), expr.clone());
                } else if let Expr::CompoundIdent(parts) = expr
                    && let Some(last) = parts.last()
                {
                    map.insert(last.to_ascii_lowercase(), expr.clone());
                }
            }
        }
    }
    (has_wildcard, map)
}

/// Checks if `expr` references ONLY columns belonging to `target_alias` (if qualified) or
/// columns present unambiguously in `out_map` (if unqualified and `single_from_rel`), and
/// rewrites column references to inner expressions.
fn rewrite_expr_for_derived(
    expr: &Expr,
    target_alias_lower: &str,
    out_map: &HashMap<String, Expr>,
    has_wildcard: bool,
    allow_unqualified: bool,
) -> Option<Expr> {
    if contains_subquery_or_volatile(expr) {
        return None;
    }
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
            // Without bound provenance an unqualified reference may be
            // ambiguous across relations. Leave it for normal binding.
            if !allow_unqualified {
                return None;
            }
            let low = col.to_ascii_lowercase();
            if let Some(mapped) = out_map.get(&low) {
                Some(mapped.clone())
            } else if has_wildcard {
                Some(expr.clone())
            } else {
                None
            }
        }
        Expr::CompoundIdent(parts) => {
            if parts.len() == 2 && parts[0].eq_ignore_ascii_case(target_alias_lower) {
                let col_low = parts[1].to_ascii_lowercase();
                if let Some(mapped) = out_map.get(&col_low) {
                    Some(mapped.clone())
                } else if has_wildcard {
                    Some(Expr::Ident(parts[1].clone()))
                } else {
                    None
                }
            } else {
                None
            }
        }
        Expr::Unary { op, expr } => Some(Expr::Unary {
            op: *op,
            expr: Box::new(rewrite_expr_for_derived(
                expr,
                target_alias_lower,
                out_map,
                has_wildcard,
                allow_unqualified,
            )?),
        }),
        Expr::BinaryOp { op, left, right } => Some(Expr::BinaryOp {
            op: *op,
            left: Box::new(rewrite_expr_for_derived(
                left,
                target_alias_lower,
                out_map,
                has_wildcard,
                allow_unqualified,
            )?),
            right: Box::new(rewrite_expr_for_derived(
                right,
                target_alias_lower,
                out_map,
                has_wildcard,
                allow_unqualified,
            )?),
        }),
        Expr::IsNull { expr, negated } => Some(Expr::IsNull {
            expr: Box::new(rewrite_expr_for_derived(
                expr,
                target_alias_lower,
                out_map,
                has_wildcard,
                allow_unqualified,
            )?),
            negated: *negated,
        }),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Some(Expr::Between {
            expr: Box::new(rewrite_expr_for_derived(
                expr,
                target_alias_lower,
                out_map,
                has_wildcard,
                allow_unqualified,
            )?),
            low: Box::new(rewrite_expr_for_derived(
                low,
                target_alias_lower,
                out_map,
                has_wildcard,
                allow_unqualified,
            )?),
            high: Box::new(rewrite_expr_for_derived(
                high,
                target_alias_lower,
                out_map,
                has_wildcard,
                allow_unqualified,
            )?),
            negated: *negated,
        }),
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let re = rewrite_expr_for_derived(
                expr,
                target_alias_lower,
                out_map,
                has_wildcard,
                allow_unqualified,
            )?;
            let mut rlist = Vec::with_capacity(list.len());
            for item in list {
                rlist.push(rewrite_expr_for_derived(
                    item,
                    target_alias_lower,
                    out_map,
                    has_wildcard,
                    allow_unqualified,
                )?);
            }
            Some(Expr::InList {
                expr: Box::new(re),
                list: rlist,
                negated: *negated,
            })
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            negated,
        } => Some(Expr::Like {
            expr: Box::new(rewrite_expr_for_derived(
                expr,
                target_alias_lower,
                out_map,
                has_wildcard,
                allow_unqualified,
            )?),
            pattern: Box::new(rewrite_expr_for_derived(
                pattern,
                target_alias_lower,
                out_map,
                has_wildcard,
                allow_unqualified,
            )?),
            escape: match escape {
                Some(esc) => Some(Box::new(rewrite_expr_for_derived(
                    esc,
                    target_alias_lower,
                    out_map,
                    has_wildcard,
                    allow_unqualified,
                )?)),
                None => None,
            },
            negated: *negated,
        }),
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        } => Some(Expr::Cast {
            expr: Box::new(rewrite_expr_for_derived(
                expr,
                target_alias_lower,
                out_map,
                has_wildcard,
                allow_unqualified,
            )?),
            sql_type: sql_type.clone(),
            is_try: *is_try,
        }),
        _ => None,
    }
}

fn rewrite_query_spec(q: &mut QuerySpec, changed: &mut bool) {
    // 1. Recurse into derived subqueries first
    for tref in &mut q.from {
        if let TableFactor::Derived { query, .. } = &mut tref.factor
            && let Some(rewritten) = rewrite_select(query)
        {
            **query = rewritten;
            *changed = true;
        }
        for join in &mut tref.joins {
            if let TableFactor::Derived { query, .. } = &mut join.right
                && let Some(rewritten) = rewrite_select(query)
            {
                **query = rewritten;
                *changed = true;
            }
        }
    }

    // A condition that is known before the first row does not evaluate the other side of an OR.
    for on in q.from.iter_mut().flat_map(|entry| &mut entry.joins).filter_map(|join| join.on.as_mut()) {
        let mut simpler = false;
        let simple = simplify_bool_expr(on, &mut simpler);
        if simpler {
            *on = simple;
            *changed = true;
        }
    }

    // 2. Simplify outer WHERE predicate
    if let Some(w) = &q.where_clause {
        let simp = simplify_bool_expr(w, changed);
        if eval_trivial_bool(&simp) == Some(true) && pockettsql_binder::binder::is_settled(&simp) {
            q.where_clause = None;
            *changed = true;
        } else {
            q.where_clause = Some(simp);
        }
    }

    // 3. Collect derived tables eligible for outer WHERE predicate pushdown
    // Only push into non-nullable derived sides (not RIGHT/FULL join base, not right side of LEFT/RIGHT/FULL).
    let Some(outer_where) = q.where_clause.take() else {
        return;
    };

    let mut conjuncts = Vec::new();
    split_conjuncts(&outer_where, &mut conjuncts);

    // Check which aliases exist on non-nullable positions
    let total_tables: usize = q.from.iter().map(|t| 1 + t.joins.len()).sum();
    let allow_unqualified = total_tables == 1;

    // Track alias positions: `true` if TableFactor::Derived at `(from_idx, None)` or `(from_idx, Some(join_idx))`
    let mut push_targets: Vec<(usize, Option<usize>, String)> = Vec::new();
    let has_right_or_full = q.from.iter().any(|t| {
        t.joins
            .iter()
            .any(|j| matches!(j.join_type, JoinType::Right | JoinType::Full))
    });
    if !has_right_or_full {
        for (fi, tref) in q.from.iter().enumerate() {
            if let TableFactor::Derived {
                query,
                alias,
                columns,
            } = &tref.factor
                && columns.is_empty()
                && derived_is_pushdown_safe(query)
            {
                push_targets.push((fi, None, alias.to_ascii_lowercase()));
            }
            for (ji, j) in tref.joins.iter().enumerate() {
                if matches!(j.join_type, JoinType::Inner | JoinType::Cross)
                    && let TableFactor::Derived {
                        query,
                        alias,
                        columns,
                    } = &j.right
                    && columns.is_empty()
                    && derived_is_pushdown_safe(query)
                {
                    push_targets.push((fi, Some(ji), alias.to_ascii_lowercase()));
                }
            }
        }
    }

    let mut remaining = Vec::new();
    for conj in conjuncts {
        let mut pushed = false;
        for (fi, ji_opt, alias_low) in &push_targets {
            let derived_stmt = match ji_opt {
                None => match &mut q.from[*fi].factor {
                    TableFactor::Derived { query, .. } => query,
                    _ => unreachable!(),
                },
                Some(ji) => match &mut q.from[*fi].joins[*ji].right {
                    TableFactor::Derived { query, .. } => query,
                    _ => unreachable!(),
                },
            };

            let SetExpr::Query(inner_q) = &mut derived_stmt.body else {
                continue;
            };
            let (has_wildcard, out_map) = derived_output_map(inner_q);
            if let Some(pushed_expr) = rewrite_expr_for_derived(
                &conj,
                alias_low,
                &out_map,
                has_wildcard,
                allow_unqualified,
            ) {
                inner_q.where_clause = Some(match inner_q.where_clause.take() {
                    Some(existing) => Expr::BinaryOp {
                        op: BinaryOp::And,
                        left: Box::new(existing),
                        right: Box::new(pushed_expr),
                    },
                    None => pushed_expr,
                });
                *changed = true;
                pushed = true;
                break;
            }
        }
        if !pushed {
            remaining.push(conj);
        }
    }

    q.where_clause = combine_conjuncts(remaining);
}

fn rewrite_set_expr(set: &mut SetExpr, changed: &mut bool) {
    match set {
        SetExpr::Query(q) => rewrite_query_spec(q, changed),
        SetExpr::SetOp { left, right, .. } => {
            rewrite_set_expr(left, changed);
            rewrite_set_expr(right, changed);
        }
        SetExpr::Parenthesized(inner) => {
            if let Some(rw) = rewrite_select(inner) {
                **inner = rw;
                *changed = true;
            }
        }
    }
}

/// PostgreSQL `prepjointree.c`-inspired AST rewrite:
/// - Simplifies trivial `1 = 1 AND P` / `1 = 0 OR P` predicates.
/// - Pushes safe `WHERE` conjuncts into eligible `Derived` subqueries.
///
/// Returns `Some(new_stmt)` if any rewrite occurred, `None` if unchanged.
pub fn rewrite_select(sel: &SelectStmt) -> Option<SelectStmt> {
    let mut out = sel.clone();
    let mut changed = false;

    for cte in &mut out.ctes {
        if let Some(rw) = rewrite_select(&cte.query) {
            *cte.query = rw;
            changed = true;
        }
    }
    rewrite_set_expr(&mut out.body, &mut changed);

    if changed { Some(out) } else { None }
}

/// PostgreSQL 19 `clauses.c`-inspired nullability constant folding:
/// - `x IS DISTINCT FROM NULL` -> `x IS NOT NULL`
/// - `x IS NOT DISTINCT FROM NULL` -> `x IS NULL`
/// - `x IS [NOT] DISTINCT FROM y` (both non-null) -> `x <> y` / `x = y`
/// - `x IS [NOT] NULL` on proven non-null -> `Bool(false/true)`
/// - `COALESCE(a, b, ...)` truncating after first non-null arg
pub fn simplify_expr_with_nullability(expr: &Expr, is_non_nullable: &dyn Fn(&Expr) -> bool) -> Expr {
    match expr {
        Expr::IsNull { expr, negated } => {
            let inner = simplify_expr_with_nullability(expr, is_non_nullable);
            if is_non_nullable(&inner) {
                Expr::Bool(*negated)
            } else {
                Expr::IsNull {
                    expr: Box::new(inner),
                    negated: *negated,
                }
            }
        }
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => {
            let l = simplify_expr_with_nullability(left, is_non_nullable);
            let r = simplify_expr_with_nullability(right, is_non_nullable);
            if matches!(r, Expr::Null) {
                if is_non_nullable(&l) {
                    return Expr::Bool(!*negated);
                }
                return Expr::IsNull {
                    expr: Box::new(l),
                    negated: !*negated,
                };
            }
            if matches!(l, Expr::Null) {
                if is_non_nullable(&r) {
                    return Expr::Bool(!*negated);
                }
                return Expr::IsNull {
                    expr: Box::new(r),
                    negated: !*negated,
                };
            }
            if is_non_nullable(&l) && is_non_nullable(&r) {
                return Expr::BinaryOp {
                    op: if *negated { BinaryOp::Eq } else { BinaryOp::Neq },
                    left: Box::new(l),
                    right: Box::new(r),
                };
            }
            Expr::IsDistinctFrom {
                left: Box::new(l),
                right: Box::new(r),
                negated: *negated,
            }
        }
        Expr::FunctionCall {
            name,
            distinct,
            args,
            within_group,
            over,
            ignore_nulls,
        } => {
            let mut new_args = Vec::with_capacity(args.len());
            let is_coalesce = name.table_name().eq_ignore_ascii_case("COALESCE");
            for a in args {
                match a {
                    pockettsql_parser::FunctionArg::Star => new_args.push(pockettsql_parser::FunctionArg::Star),
                    pockettsql_parser::FunctionArg::Expr(e) => {
                        let se = simplify_expr_with_nullability(e, is_non_nullable);
                        let stop = is_coalesce && is_non_nullable(&se);
                        new_args.push(pockettsql_parser::FunctionArg::Expr(se));
                        if stop {
                            break;
                        }
                    }
                }
            }
            if is_coalesce
                && new_args.len() == 1
                && matches!(new_args.first(), Some(pockettsql_parser::FunctionArg::Expr(_)))
                && let Some(pockettsql_parser::FunctionArg::Expr(only)) = new_args.pop()
            {
                return only;
            }
            Expr::FunctionCall {
                name: name.clone(),
                distinct: *distinct,
                args: new_args,
                within_group: within_group.clone(),
                over: over.clone(),
                ignore_nulls: *ignore_nulls,
            }
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(simplify_expr_with_nullability(expr, is_non_nullable)),
        },
        Expr::BinaryOp { op, left, right } => {
            let l = simplify_expr_with_nullability(left, is_non_nullable);
            let r = simplify_expr_with_nullability(right, is_non_nullable);
            let combined = Expr::BinaryOp {
                op: *op,
                left: Box::new(l),
                right: Box::new(r),
            };
            let mut dummy = false;
            simplify_bool_expr(&combined, &mut dummy)
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(simplify_expr_with_nullability(expr, is_non_nullable)),
            low: Box::new(simplify_expr_with_nullability(low, is_non_nullable)),
            high: Box::new(simplify_expr_with_nullability(high, is_non_nullable)),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(simplify_expr_with_nullability(expr, is_non_nullable)),
            list: list
                .iter()
                .map(|x| simplify_expr_with_nullability(x, is_non_nullable))
                .collect(),
            negated: *negated,
        },
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(simplify_expr_with_nullability(o, is_non_nullable))),
            when_clauses: when_clauses
                .iter()
                .map(|(w, t)| {
                    (
                        simplify_expr_with_nullability(w, is_non_nullable),
                        simplify_expr_with_nullability(t, is_non_nullable),
                    )
                })
                .collect(),
            else_clause: else_clause
                .as_ref()
                .map(|e| Box::new(simplify_expr_with_nullability(e, is_non_nullable))),
        },
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        } => Expr::Cast {
            expr: Box::new(simplify_expr_with_nullability(expr, is_non_nullable)),
            sql_type: sql_type.clone(),
            is_try: *is_try,
        },
        other => other.clone(),
    }
}

/// Equality of two `varchar` constants in the default collation.
fn same_text(a: &str, b: &str) -> bool {
    let rules = pockettsql_types::Collation::of_database();
    let key = |s: &str| rules.fold(pockettsql_types::SqlType::VarChar(None).held_text(s).trim_end_matches(' '));
    key(a) == key(b)
}
