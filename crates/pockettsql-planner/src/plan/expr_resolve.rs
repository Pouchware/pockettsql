use pockettsql_binder::expr::text_source;
use super::*;

pub fn expr_is_supported(expr: &Expr) -> bool {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::Money(_)
        | Expr::String { .. }
        | Expr::Binary(_)
        | Expr::Var(_)
        | Expr::SysVar(_)
        | Expr::Ident(_)
        | Expr::QuotedIdent(_) => true,
        Expr::CompoundIdent(parts) => parts.len() <= 3,
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. } => expr_is_supported(expr),
        Expr::Convert { style, .. } if style.is_some() => false,
        Expr::Convert { expr, .. } => expr_is_supported(expr),
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            expr_is_supported(left) && expr_is_supported(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => expr_is_supported(expr) && expr_is_supported(low) && expr_is_supported(high),
        Expr::InList { expr, list, .. } => {
            expr_is_supported(expr) && list.iter().all(expr_is_supported)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            // Trailing blanks depend on the declared type of each operand.
            let typed = |e: &Expr| matches!(e, Expr::Ident(_) | Expr::CompoundIdent(_) | Expr::QuotedIdent(_)
                | Expr::String { .. } | Expr::Var(_));
            typed(expr) && typed(pattern)
                && expr_is_supported(expr)
                && expr_is_supported(pattern)
                && escape.as_deref().is_none_or(expr_is_supported)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand.as_deref().is_none_or(expr_is_supported)
                && when_clauses
                    .iter()
                    .all(|(w, t)| expr_is_supported(w) && expr_is_supported(t))
                && else_clause.as_deref().is_none_or(expr_is_supported)
        }
        Expr::FunctionCall {
            name,
            args,
            within_group,
            over,
            ..
        } => {
            if over.is_some() || within_group.is_some() || name.parts.len() > 1 {
                return false;
            }
            let up = name.table_name().to_ascii_uppercase();
            // The native evaluator needs a known search domain and declared
            // source width. Let the binder resolve computed and mixed inputs.
            if up == "CHARINDEX" && !matches!(args.as_slice(),
                [FunctionArg::Expr(Expr::String { .. }), FunctionArg::Expr(Expr::CompoundIdent(_) | Expr::Ident(_))]
                | [FunctionArg::Expr(Expr::String { .. }), FunctionArg::Expr(Expr::CompoundIdent(_) | Expr::Ident(_)), FunctionArg::Expr(Expr::Int(_))]
            ) {
                return false;
            }
            if matches!(up.as_str(), "LEN" | "DATALENGTH") && !matches!(args.as_slice(),
                [FunctionArg::Expr(Expr::CompoundIdent(_) | Expr::Ident(_))]
            ) {
                return false;
            }
            if up == "REPLACE" && !matches!(args.as_slice(), [
                FunctionArg::Expr(Expr::CompoundIdent(_) | Expr::Ident(_)),
                FunctionArg::Expr(Expr::String { .. }),
                FunctionArg::Expr(Expr::String { .. }),
            ]) {
                return false;
            }
            // Slicing needs compatibility-level arity, collation and typed
            // binary slicing. Bind it before lowering to the storage function.
            // Numeric functions require bound precision, promotion and session
            // error policy. A generic f64 evaluation is not equivalent.
            let supported = matches!(
                up.as_str(),
                "COUNT"
                    | "COUNT_BIG"
                    | "SUM"
                    | "AVG"
                    | "MIN"
                    | "MAX"
                    | "COALESCE"
                    | "ISNULL"
                    | "NULLIF"
                    | "IIF"
                    | "LEN"
                    | "DATALENGTH"
                    | "UPPER"
                    | "LOWER"
                    | "TRIM"
                    | "LTRIM"
                    | "RTRIM"
                    | "REPLACE"
                    | "CHARINDEX"
                    | "YEAR"
                    | "MONTH"
                    | "DAY"
            );
            supported
                && args.iter().all(|a| match a {
                    FunctionArg::Star => up == "COUNT" || up == "COUNT_BIG",
                    FunctionArg::Expr(e) => expr_is_supported(e),
                })
        }
        _ => false,
    }
}

pub(super) fn expr_contains_agg(expr: &Expr) -> bool {
    match expr {
        Expr::FunctionCall { name, args, .. } => {
            let up = name.table_name().to_ascii_uppercase();
            if matches!(
                up.as_str(),
                "COUNT" | "COUNT_BIG" | "SUM" | "AVG" | "MIN" | "MAX"
            ) {
                return true;
            }
            args.iter().any(|a| match a {
                FunctionArg::Expr(e) => expr_contains_agg(e),
                FunctionArg::Star => false,
            })
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Convert { expr, .. } => expr_contains_agg(expr),
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            expr_contains_agg(left) || expr_contains_agg(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => expr_contains_agg(expr) || expr_contains_agg(low) || expr_contains_agg(high),
        Expr::InList { expr, list, .. } => {
            expr_contains_agg(expr) || list.iter().any(expr_contains_agg)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand.as_deref().is_some_and(expr_contains_agg)
                || when_clauses
                    .iter()
                    .any(|(w, t)| expr_contains_agg(w) || expr_contains_agg(t))
                || else_clause.as_deref().is_some_and(expr_contains_agg)
        }
        _ => false,
    }
}

/// Checks if a table factor is an eligible plain base table or a flatten-able simple
/// single-table derived subquery.
pub(super) struct ExtractedRel {
    pub(super) table_meta: TableMeta,
    pub(super) alias: String,
    pub(super) col_alias_map: HashMap<String, String>,
    pub(super) derived_where: Option<Expr>,
}

pub(super) fn extract_rel_from_factor(
    factor: &TableFactor,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Option<ExtractedRel> {
    match factor {
        TableFactor::Table {
            name,
            system_time,
            tablesample,
            alias,
            ..
        } => {
            if system_time.is_some() || tablesample.is_some() || name.parts.len() > 2 {
                return None;
            }
            let tbl_name = name.table_name();
            if tbl_name.starts_with('#') || tbl_name.starts_with('@') {
                return None;
            }
            let schema = name.schema_name().unwrap_or("dbo");
            let meta = match vars.cached_find_table(schema, tbl_name) {
                Some(opt) => opt?,
                None => pockettsql_catalog::find_table(conn, schema, tbl_name).ok()??,
            };
            let has_rls = match vars.cached_rls_policies(meta.object_id) {
                Some(v) => !v.is_empty(),
                None => !pockettsql_catalog::find_active_rls_policies(conn, meta.object_id)
                    .unwrap_or_default()
                    .is_empty(),
            };
            let has_crypto = match vars.cached_table_crypto_map(meta.object_id) {
                Some(m) => !m.is_empty(),
                None => !pockettsql_catalog::tde::load_table_column_crypto_map(conn, 0, meta.object_id)
                    .unwrap_or_default()
                    .is_empty(),
            };
            if has_rls || has_crypto || meta.columns.iter().any(|c| c.is_computed) {
                return None;
            }
            if !vars.has_unmask() && meta.columns.iter().any(|c| c.masking_function.is_some()) {
                return None;
            }
            if meta.columns.iter().any(|c| {
                matches!(
                    c.sql_type,
                    // Native hash and sort keys flatten variant base types.
                    // Keep variant relations on the binder's family-aware path.
                    SqlType::SqlVariant | SqlType::Xml | SqlType::HierarchyId | SqlType::Geography | SqlType::Geometry
                )
            }) {
                return None;
            }
            Some(ExtractedRel {
                alias: alias.clone().unwrap_or_else(|| meta.table_name.clone()),
                table_meta: meta,
                col_alias_map: HashMap::new(),
                derived_where: None,
            })
        }
        TableFactor::Derived {
            query,
            alias,
            columns,
        } => {
            if !columns.is_empty()
                || !query.ctes.is_empty()
                || !query.order_by.is_empty()
                || query.offset.is_some()
                || query.fetch.is_some()
                || query.for_xml.is_some()
                || query.for_json.is_some()
            {
                return None;
            }
            let SetExpr::Query(inner_q) = &query.body else {
                return None;
            };
            if inner_q.distinct
                || inner_q.top.is_some()
                || !inner_q.group_by.is_empty()
                || inner_q.group_by_sets.is_some()
                || inner_q.having.is_some()
                || !inner_q.window_defs.is_empty()
                || inner_q.from.len() != 1
                || !inner_q.from[0].joins.is_empty()
            {
                return None;
            }
            if let Some(w) = &inner_q.where_clause
                && !expr_is_supported(w)
            {
                return None;
            }
            // A single flattened scan cannot represent another projection
            // boundary or compose two independent inner filters.
            if !matches!(inner_q.from[0].factor, TableFactor::Table { .. }) {
                return None;
            }
            let inner_ext = extract_rel_from_factor(&inner_q.from[0].factor, conn, vars)?;
            let mut col_alias_map = HashMap::new();
            for item in &inner_q.projection {
                match item {
                    // The outer query cannot name a column that the star leaves out.
                    SelectItem::Wildcard if inner_q.projection.len() == 1
                        && !inner_ext.table_meta.columns.iter().any(|c| c.hidden) => {}
                    SelectItem::Expr { expr, alias: out_a } => {
                        let (qual, orig_col) = extract_col_ref(expr)?;
                        if qual.is_some_and(|q| !q.eq_ignore_ascii_case(&inner_ext.alias))
                            || !inner_ext.table_meta.columns.iter().any(|c| c.name.eq_ignore_ascii_case(&orig_col))
                        {
                            return None;
                        }
                        let target_col = orig_col.to_ascii_lowercase();
                        let out_name = out_a.as_deref().unwrap_or(&orig_col).to_ascii_lowercase();
                        if col_alias_map.insert(out_name, target_col).is_some() {
                            return None;
                        }
                    }
                    _ => return None,
                }
            }
            let inner_alias_lower = inner_ext.alias.to_ascii_lowercase();
            let rewritten_where = inner_q
                .where_clause
                .as_ref()
                .map(|w| qualify_unqualified_or_rebind_alias(w, &inner_alias_lower, alias, &HashMap::new()));
            Some(ExtractedRel {
                table_meta: inner_ext.table_meta,
                alias: alias.clone(),
                col_alias_map,
                derived_where: rewritten_where,
            })
        }
        _ => None,
    }
}

pub(super) fn qualify_unqualified_or_rebind_alias(
    expr: &Expr,
    old_alias_lower: &str,
    new_alias: &str,
    col_map: &HashMap<String, String>,
) -> Expr {
    match expr {
        Expr::Ident(col) | Expr::QuotedIdent(col) => {
            let mapped = col_map
                .get(&col.to_ascii_lowercase())
                .cloned()
                .unwrap_or_else(|| col.clone());
            Expr::CompoundIdent(vec![new_alias.to_string(), mapped])
        }
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            let col = &parts[1];
            let mapped = col_map
                .get(&col.to_ascii_lowercase())
                .cloned()
                .unwrap_or_else(|| col.clone());
            if parts[0].eq_ignore_ascii_case(old_alias_lower) {
                Expr::CompoundIdent(vec![new_alias.to_string(), mapped])
            } else {
                Expr::CompoundIdent(vec![parts[0].clone(), mapped])
            }
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(qualify_unqualified_or_rebind_alias(
                expr,
                old_alias_lower,
                new_alias,
                col_map,
            )),
        },
        Expr::BinaryOp { op, left, right } => Expr::BinaryOp {
            op: *op,
            left: Box::new(qualify_unqualified_or_rebind_alias(
                left,
                old_alias_lower,
                new_alias,
                col_map,
            )),
            right: Box::new(qualify_unqualified_or_rebind_alias(
                right,
                old_alias_lower,
                new_alias,
                col_map,
            )),
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(qualify_unqualified_or_rebind_alias(
                expr,
                old_alias_lower,
                new_alias,
                col_map,
            )),
            negated: *negated,
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(qualify_unqualified_or_rebind_alias(
                expr,
                old_alias_lower,
                new_alias,
                col_map,
            )),
            low: Box::new(qualify_unqualified_or_rebind_alias(
                low,
                old_alias_lower,
                new_alias,
                col_map,
            )),
            high: Box::new(qualify_unqualified_or_rebind_alias(
                high,
                old_alias_lower,
                new_alias,
                col_map,
            )),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(qualify_unqualified_or_rebind_alias(
                expr,
                old_alias_lower,
                new_alias,
                col_map,
            )),
            list: list
                .iter()
                .map(|x| qualify_unqualified_or_rebind_alias(x, old_alias_lower, new_alias, col_map))
                .collect(),
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            escape,
            negated,
        } => Expr::Like {
            expr: Box::new(qualify_unqualified_or_rebind_alias(
                expr,
                old_alias_lower,
                new_alias,
                col_map,
            )),
            pattern: Box::new(qualify_unqualified_or_rebind_alias(
                pattern,
                old_alias_lower,
                new_alias,
                col_map,
            )),
            escape: escape.as_ref().map(|e| {
                Box::new(qualify_unqualified_or_rebind_alias(
                    e,
                    old_alias_lower,
                    new_alias,
                    col_map,
                ))
            }),
            negated: *negated,
        },
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        } => Expr::Cast {
            expr: Box::new(qualify_unqualified_or_rebind_alias(
                expr,
                old_alias_lower,
                new_alias,
                col_map,
            )),
            sql_type: sql_type.clone(),
            is_try: *is_try,
        },
        other => other.clone(),
    }
}

/// Canonicalizes column references in `expr` to `CompoundIdent([canonical_alias_lower, physical_col_lower])`
/// and verifies every column reference resolves unambiguously across `rels`.
pub(super) fn resolve_and_canonicalize_expr(
    expr: &Expr,
    rels: &[RelScanSpec],
    referenced_cols: &mut [HashSet<String>],
) -> Option<Expr> {
    let resolved = resolve_expr_node(expr, rels, referenced_cols)?;
    // Native comparisons and join keys use storage values directly. Route
    // conversions through the binder before forming equivalence classes,
    // including synthetic join predicates produced by IN decorrelation.
    let compatible = |a: &Expr, b: &Expr| {
        // A binary value is padded, or read as the type of the other side.
        if matches!(a, Expr::Binary(_)) || matches!(b, Expr::Binary(_)) { return false }
        let l = infer_expr_type(a, rels).0;
        let r = infer_expr_type(b, rels).0;
        // The rules of nvarchar apply when one side has that type. A native
        // comparison takes the rules of the column.
        if l.is_string() && r.is_string() && l.is_ansi() != r.is_ansi() {
            let (national, other) = if r.is_ansi() { (a, b) } else { (b, a) };
            return matches!(national, Expr::CompoundIdent(_)) && matches!(other, Expr::String { .. } | Expr::Var(_));
        }
        if l.is_string() && r.is_string()
            && let (Some((_, left)), Some((_, right))) = (projection_origin(text_source(a), rels), projection_origin(text_source(b), rels))
        {
            // Distinct column collations need binder precedence checks.
            let name = |c: &pockettsql_catalog::ColumnCatalogMeta|
                pockettsql_types::canonical_collation_name(c.collation_name.as_deref().unwrap_or("DATABASE_DEFAULT"));
            return name(left) == name(right);
        }
        // All exact numeric keys share SqlDecimal ordering and normalize
        // integral decimal coefficients to the same hash as integers.
        let exact = |t: &SqlType| t.is_integer() || t.is_decimal();
        l == r || (exact(&l) && exact(&r)) ||
            (l.is_string() && r.is_string()) || matches!(a, Expr::Null) || matches!(b, Expr::Null)
    };
    let supported = match &resolved {
        Expr::FunctionCall { name, args, distinct, .. }
            if name.table_name().eq_ignore_ascii_case("SUM") || name.table_name().eq_ignore_ascii_case("AVG") =>
        {
            // The native partial accumulator uses f64 for non-integers and
            // has no DISTINCT state for SUM/AVG. Delegate to typed aggregates.
            !distinct && matches!(args.as_slice(), [FunctionArg::Expr(e)] if {
                let input = infer_expr_type(e, rels).0;
                input.accepts_aggregate(name.table_name()) &&
                    (input.is_integer() || matches!(input, SqlType::Real | SqlType::Float))
            })
        }
        Expr::FunctionCall { name, args, .. }
            if name.table_name().eq_ignore_ascii_case("MIN") || name.table_name().eq_ignore_ascii_case("MAX") =>
        {
            matches!(args.as_slice(), [FunctionArg::Expr(e)] if
                infer_expr_type(e, rels).0.accepts_aggregate(name.table_name()))
        }
        // The native evaluator returns the chosen argument as it is, so all of
        // them need one type. The binder converts everything else.
        Expr::FunctionCall { name, args, .. }
            if ["COALESCE", "ISNULL", "IIF", "NULLIF"].iter().any(|f| name.table_name().eq_ignore_ascii_case(f)) =>
        {
            let skipped = usize::from(name.table_name().eq_ignore_ascii_case("IIF"));
            let mut types = args.iter().skip(skipped).map(|arg| match arg {
                FunctionArg::Expr(Expr::Null) | FunctionArg::Star => None,
                FunctionArg::Expr(e) => Some(infer_expr_type(e, rels).0),
            });
            types.next().flatten().is_some_and(|first| types.all(|ty| ty.as_ref() == Some(&first)))
        }
        Expr::FunctionCall { name, args, .. }
            if ["YEAR", "MONTH", "DAY"].iter().any(|f| name.table_name().eq_ignore_ascii_case(f)) =>
        {
            matches!(args.as_slice(), [FunctionArg::Expr(e)] if matches!(infer_expr_type(e, rels).0, SqlType::Date | SqlType::DateTime
                | SqlType::SmallDateTime | SqlType::DateTime2(_) | SqlType::DateTimeOffset(_)))
        }
        Expr::FunctionCall { name, args, .. }
            if ["UPPER", "LOWER", "TRIM", "LTRIM", "RTRIM", "LEN"].iter().any(|f| name.table_name().eq_ignore_ascii_case(f)) =>
        {
            matches!(args.as_slice(), [FunctionArg::Expr(e)] if infer_expr_type(e, rels).0.is_string())
        }
        Expr::FunctionCall { name, args, .. }
            if ["REPLACE", "CHARINDEX"].iter().any(|f| name.table_name().eq_ignore_ascii_case(f)) =>
        {
            args.iter().take(2).all(|arg| matches!(arg, FunctionArg::Expr(e) if infer_expr_type(e, rels).0.is_string()))
        }
        Expr::Int(n) | Expr::Float(n) => pockettsql_types::SqlValue::numeric_literal(n).is_ok(),
        Expr::Unary { op: UnaryOp::Minus | UnaryOp::BitNot, .. } => false,
        Expr::BinaryOp { op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div |
            BinaryOp::Mod | BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor, left, right } => {
            // Decimal precision and rescaling, mixed conversions and small
            // integer promotion require the binder's typed operators.
            let native = |e| matches!(infer_expr_type(e, rels).0, SqlType::Int | SqlType::BigInt);
            native(left) && native(right)
        }
        Expr::BinaryOp { op: BinaryOp::Eq | BinaryOp::Neq | BinaryOp::Lt | BinaryOp::Le |
            BinaryOp::Gt | BinaryOp::Ge, left, right }
        | Expr::IsDistinctFrom { left, right, .. } => compatible(left, right),
        Expr::InList { expr, list, .. } => list.iter().all(|v| compatible(expr, v)),
        Expr::Between { expr, low, high, .. } => compatible(expr, low) && compatible(expr, high),
        Expr::Case { operand: Some(key), when_clauses, .. } =>
            when_clauses.iter().all(|(test, _)| compatible(key, test)),
        _ => true,
    };
    supported.then_some(resolved)
}

fn resolve_expr_node(
    expr: &Expr,
    rels: &[RelScanSpec],
    referenced_cols: &mut [HashSet<String>],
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
            let mut found: Option<(usize, String)> = None;
            for (i, r) in rels.iter().enumerate() {
                let Some(phys_col) = r.visible_column(&col_low) else { continue };
                if r.table_meta
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(phys_col))
                {
                    if found.is_some() {
                        // Ambiguous unqualified column
                        return None;
                    }
                    found = Some((i, phys_col.to_string()));
                }
            }
            let (idx, phys_col) = found?;
            referenced_cols[idx].insert(phys_col.clone());
            Some(Expr::CompoundIdent(vec![
                rels[idx].alias_lower.clone(),
                phys_col,
            ]))
        }
        Expr::CompoundIdent(parts) if parts.len() == 2 || parts.len() == 3 => {
            let alias_part = if parts.len() == 2 {
                parts[0].to_ascii_lowercase()
            } else {
                parts[1].to_ascii_lowercase()
            };
            let col_part = parts.last()?.to_ascii_lowercase();
            let (idx, phys_col) = rels.iter().enumerate().find_map(|(i, r)| {
                if r.alias_lower == alias_part {
                    let phys = r.visible_column(&col_part)?;
                    if r.table_meta
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(phys))
                    {
                        return Some((i, phys.to_string()));
                    }
                }
                None
            })?;
            referenced_cols[idx].insert(phys_col.clone());
            Some(Expr::CompoundIdent(vec![
                rels[idx].alias_lower.clone(),
                phys_col,
            ]))
        }
        Expr::Unary { op, expr } => Some(Expr::Unary {
            op: *op,
            expr: Box::new(resolve_and_canonicalize_expr(expr, rels, referenced_cols)?),
        }),
        Expr::BinaryOp { op, left, right } => Some(Expr::BinaryOp {
            op: *op,
            left: Box::new(resolve_and_canonicalize_expr(left, rels, referenced_cols)?),
            right: Box::new(resolve_and_canonicalize_expr(right, rels, referenced_cols)?),
        }),
        Expr::IsNull { expr, negated } => Some(Expr::IsNull {
            expr: Box::new(resolve_and_canonicalize_expr(expr, rels, referenced_cols)?),
            negated: *negated,
        }),
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Some(Expr::IsDistinctFrom {
            left: Box::new(resolve_and_canonicalize_expr(left, rels, referenced_cols)?),
            right: Box::new(resolve_and_canonicalize_expr(right, rels, referenced_cols)?),
            negated: *negated,
        }),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Some(Expr::Between {
            expr: Box::new(resolve_and_canonicalize_expr(expr, rels, referenced_cols)?),
            low: Box::new(resolve_and_canonicalize_expr(low, rels, referenced_cols)?),
            high: Box::new(resolve_and_canonicalize_expr(high, rels, referenced_cols)?),
            negated: *negated,
        }),
        Expr::InList {
            expr,
            list,
            negated,
        } => Some(Expr::InList {
            expr: Box::new(resolve_and_canonicalize_expr(expr, rels, referenced_cols)?),
            list: list
                .iter()
                .map(|x| resolve_and_canonicalize_expr(x, rels, referenced_cols))
                .collect::<Option<Vec<_>>>()?,
            negated: *negated,
        }),
        Expr::Like {
            expr,
            pattern,
            escape,
            negated,
        } => Some(Expr::Like {
            expr: Box::new(resolve_and_canonicalize_expr(expr, rels, referenced_cols)?),
            pattern: Box::new(resolve_and_canonicalize_expr(pattern, rels, referenced_cols)?),
            escape: match escape {
                Some(e) => Some(Box::new(resolve_and_canonicalize_expr(
                    e,
                    rels,
                    referenced_cols,
                )?)),
                None => None,
            },
            negated: *negated,
        }),
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            let op = match operand {
                Some(o) => Some(Box::new(resolve_and_canonicalize_expr(
                    o,
                    rels,
                    referenced_cols,
                )?)),
                None => None,
            };
            let mut wc = Vec::with_capacity(when_clauses.len());
            for (w, t) in when_clauses {
                wc.push((
                    resolve_and_canonicalize_expr(w, rels, referenced_cols)?,
                    resolve_and_canonicalize_expr(t, rels, referenced_cols)?,
                ));
            }
            let el = match else_clause {
                Some(e) => Some(Box::new(resolve_and_canonicalize_expr(
                    e,
                    rels,
                    referenced_cols,
                )?)),
                None => None,
            };
            // The native evaluator returns the chosen arm directly. Only
            // use it when every arm already has the same representation.
            // The binder handles mixed-type conversions and typed NULLs.
            let mut arms = wc.iter().map(|(_, t)| t).chain(el.as_deref());
            let first = arms.next()?;
            let ty = infer_expr_type(first, rels).0;
            if matches!(first, Expr::Null) || arms.any(|arm| {
                matches!(arm, Expr::Null) || infer_expr_type(arm, rels).0 != ty
            }) {
                return None;
            }
            Some(Expr::Case {
                operand: op,
                when_clauses: wc,
                else_clause: el,
            })
        }
        Expr::Cast { expr, sql_type, is_try }
        | Expr::Convert { expr, sql_type, style: None, is_try } => {
            // A direct integer widening is total. All other conversions need
            // the binder's source domain, conversion style and error policy.
            let source = resolve_and_canonicalize_expr(expr, rels, referenced_cols)?;
            let (_, column) = projection_origin(&source, rels)?;
            if !column.sql_type.widens_integer_to(sql_type) { return None; }
            Some(Expr::Cast {
                expr: Box::new(source),
                sql_type: sql_type.clone(),
                is_try: *is_try,
            })
        }
        Expr::Convert { style: Some(_), .. } => None,
        Expr::FunctionCall {
            name,
            distinct,
            args,
            within_group,
            over,
            ignore_nulls,
        } => {
            let mut new_args = Vec::with_capacity(args.len());
            for a in args {
                match a {
                    FunctionArg::Star => new_args.push(FunctionArg::Star),
                    FunctionArg::Expr(e) => new_args.push(FunctionArg::Expr(
                        resolve_and_canonicalize_expr(e, rels, referenced_cols)?,
                    )),
                }
            }
            Some(Expr::FunctionCall {
                name: name.clone(),
                distinct: *distinct,
                args: new_args,
                within_group: within_group.clone(),
                over: over.clone(),
                ignore_nulls: *ignore_nulls,
            })
        }
        _ => None,
    }
}

pub(super) fn collect_expr_rel_indices(expr: &Expr, rels: &[RelScanSpec], out: &mut HashSet<usize>) {
    match expr {
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            if let Some(idx) = rels.iter().position(|r| r.alias_lower == parts[0]) {
                out.insert(idx);
            }
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Convert { expr, .. } => collect_expr_rel_indices(expr, rels, out),
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            collect_expr_rel_indices(left, rels, out);
            collect_expr_rel_indices(right, rels, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_expr_rel_indices(expr, rels, out);
            collect_expr_rel_indices(low, rels, out);
            collect_expr_rel_indices(high, rels, out);
        }
        Expr::InList { expr, list, .. } => {
            collect_expr_rel_indices(expr, rels, out);
            for x in list {
                collect_expr_rel_indices(x, rels, out);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            collect_expr_rel_indices(expr, rels, out);
            collect_expr_rel_indices(pattern, rels, out);
            if let Some(e) = escape {
                collect_expr_rel_indices(e, rels, out);
            }
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            if let Some(o) = operand {
                collect_expr_rel_indices(o, rels, out);
            }
            for (w, t) in when_clauses {
                collect_expr_rel_indices(w, rels, out);
                collect_expr_rel_indices(t, rels, out);
            }
            if let Some(e) = else_clause {
                collect_expr_rel_indices(e, rels, out);
            }
        }
        Expr::FunctionCall { args, .. } => {
            for a in args {
                if let FunctionArg::Expr(e) = a {
                    collect_expr_rel_indices(e, rels, out);
                }
            }
        }
        _ => {}
    }
}

pub(super) fn is_const_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Null | Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::Money(_) | Expr::String { .. } | Expr::Var(_) => true,
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::Convert { expr, .. } => {
            is_const_literal(expr)
        }
        _ => false,
    }
}

pub(super) fn projection_origin<'a>(
    expr: &Expr, rels: &'a [RelScanSpec],
) -> Option<(&'a RelScanSpec, &'a pockettsql_catalog::ColumnCatalogMeta)> {
    let Expr::CompoundIdent(parts) = expr else { return None };
    let [alias, name] = parts.as_slice() else { return None };
    let rel = rels.iter().find(|r| r.alias_lower == *alias)?;
    let col = rel.table_meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name))?;
    Some((rel, col))
}

pub(super) fn infer_expr_type(expr: &Expr, rels: &[RelScanSpec]) -> (SqlType, bool) {
    match expr {
        Expr::Null => (SqlType::Int, true),
        Expr::Bool(_) => (SqlType::Bit, false),
        Expr::Money(_) => (SqlType::Money, false),
        Expr::Int(s) | Expr::Float(s) => pockettsql_types::SqlValue::numeric_literal(s)
            .map(|(ty, _)| (ty, false)).unwrap_or((SqlType::Null, true)),
        Expr::String { is_unicode, .. } => (
            if *is_unicode {
                SqlType::NVarChar(None)
            } else {
                SqlType::VarChar(None)
            },
            false,
        ),
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            if let Some((r, c)) = projection_origin(expr, rels) {
                return (c.sql_type.clone(), r.null_extended || c.nullable);
            }
            (SqlType::NVarChar(None), true)
        }
        Expr::Unary { expr, op } => match op {
            UnaryOp::Not => (SqlType::Bit, true),
            _ => infer_expr_type(expr, rels),
        },
        Expr::BinaryOp { op, left, right } => match op {
            BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::And
            | BinaryOp::Or => (SqlType::Bit, true),
            BinaryOp::Concat => (SqlType::NVarChar(None), true),
            _ => {
                let (lt, ln) = infer_expr_type(left, rels);
                let (rt, rn) = infer_expr_type(right, rels);
                let nullable = ln || rn || matches!(op, BinaryOp::Div | BinaryOp::Mod);
                let ty = if matches!(lt, SqlType::Float | SqlType::Real)
                    || matches!(rt, SqlType::Float | SqlType::Real)
                {
                    SqlType::Float
                } else if lt.is_decimal() || rt.is_decimal() {
                    if lt.is_decimal() { lt } else { rt }
                } else if matches!(lt, SqlType::BigInt) || matches!(rt, SqlType::BigInt) {
                    SqlType::BigInt
                } else if lt.is_integer() && rt.is_integer() {
                    SqlType::Int
                } else {
                    lt
                };
                (ty, nullable)
            }
        },
        Expr::Cast { sql_type, .. } | Expr::Convert { sql_type, .. } => (sql_type.clone(), true),
        Expr::FunctionCall { name, args, .. } => {
            let up = name.table_name().to_ascii_uppercase();
            match up.as_str() {
                "COUNT" => (SqlType::Int, true),
                "COUNT_BIG" => (SqlType::BigInt, true),
                "SUM" | "AVG" | "MIN" | "MAX" => {
                    let input = match args.first() {
                        Some(FunctionArg::Expr(e)) => infer_expr_type(e, rels).0,
                        _ => SqlType::Int,
                    };
                    let ty = match up.as_str() {
                        "SUM" | "AVG" => input.sum_or_average_type(up == "AVG"),
                        _ => input,
                    };
                    (ty, true)
                }
                "CHARINDEX" => match args.get(1) {
                    Some(FunctionArg::Expr(e)) => (infer_expr_type(e, rels).0.length_result(), true),
                    _ => (SqlType::Int, true),
                },
                "LEN" | "DATALENGTH" => match args.first() {
                    Some(FunctionArg::Expr(e)) => (infer_expr_type(e, rels).0.length_result(), true),
                    _ => (SqlType::Int, true),
                },
                "YEAR" | "MONTH" | "DAY" => {
                    (SqlType::Int, true)
                }
                "UPPER" | "LOWER" | "TRIM" | "LTRIM" | "RTRIM" => {
                    let input = match args.as_slice() {
                        [FunctionArg::Expr(e)] => infer_expr_type(e, rels).0,
                        _ => SqlType::NVarChar(None),
                    };
                    let ty = match input {
                        SqlType::Char(n) if up.contains("TRIM") => SqlType::VarChar(Some(n)),
                        SqlType::NChar(n) if up.contains("TRIM") => SqlType::NVarChar(Some(n)),
                        SqlType::Char(_) | SqlType::NChar(_) | SqlType::VarChar(_) | SqlType::NVarChar(_) => input,
                        _ => SqlType::NVarChar(None),
                    };
                    (ty, true)
                }
                "REPLACE" => match args.as_slice() {
                    [FunctionArg::Expr(source), FunctionArg::Expr(pattern), FunctionArg::Expr(to)] => {
                        let ty = infer_expr_type(source, rels).0;
                        (ty.replace_result(&infer_expr_type(pattern, rels).0, &infer_expr_type(to, rels).0), true)
                    }
                    _ => (SqlType::Null, true),
                },
                "COALESCE" | "ISNULL" => {
                    if let Some(FunctionArg::Expr(e)) = args.first() {
                        infer_expr_type(e, rels)
                    } else {
                        (SqlType::NVarChar(None), true)
                    }
                }
                "IIF" => {
                    if let Some(FunctionArg::Expr(e)) = args.get(1) {
                        infer_expr_type(e, rels)
                    } else {
                        (SqlType::NVarChar(None), true)
                    }
                }
                _ => (SqlType::NVarChar(None), true),
            }
        }
        Expr::Case {
            when_clauses,
            else_clause,
            ..
        } => {
            let mut arms = when_clauses.iter().map(|(_, t)| t).chain(else_clause.as_deref())
                .map(|arm| infer_expr_type(arm, rels));
            let (ty, nullable) = arms.next().unwrap_or((SqlType::Int, true));
            (ty, else_clause.is_none() || nullable || arms.any(|(_, n)| n))
        }
        _ => (SqlType::NVarChar(None), true),
    }
}

/// Replaces aggregate calls inside `expr` with `CompoundIdent([agg_key])` / `Ident(agg_key)`
/// while registering unique `AggSpec` descriptors.
pub(super) fn rewrite_expr_with_aggs(
    expr: &Expr,
    rels: &[RelScanSpec],
    group_by_exprs: &[Expr],
    aggs: &mut Vec<AggSpec>,
) -> Expr {
    // Direct GROUP BY expression match (e.g., expression in GROUP BY referenced cleanly)
    if let Some(g_idx) = group_by_exprs.iter().position(|g| g == expr)
        && !matches!(expr, Expr::CompoundIdent(_))
    {
        return Expr::Ident(format!("__gb_{g_idx}"));
    }

    match expr {
        Expr::FunctionCall {
            name,
            distinct,
            args,
            ..
        } => {
            let up = name.table_name().to_ascii_uppercase();
            let kind_opt = match up.as_str() {
                "COUNT" | "COUNT_BIG" => match args.first() {
                    Some(FunctionArg::Star) => Some(AggFuncKind::CountStar),
                    Some(FunctionArg::Expr(e)) if *distinct => {
                        Some(AggFuncKind::CountDistinct(e.clone()))
                    }
                    Some(FunctionArg::Expr(e)) => Some(AggFuncKind::CountExpr(e.clone())),
                    None => None,
                },
                "SUM" => match args.first() {
                    Some(FunctionArg::Expr(e)) => Some(AggFuncKind::Sum(e.clone())),
                    _ => None,
                },
                "AVG" => match args.first() {
                    Some(FunctionArg::Expr(e)) => Some(AggFuncKind::Avg(e.clone())),
                    _ => None,
                },
                "MIN" => match args.first() {
                    Some(FunctionArg::Expr(e)) => Some(AggFuncKind::Min(e.clone())),
                    _ => None,
                },
                "MAX" => match args.first() {
                    Some(FunctionArg::Expr(e)) => Some(AggFuncKind::Max(e.clone())),
                    _ => None,
                },
                _ => None,
            };

            if let Some(kind) = kind_opt {
                let (mut sql_type, nullable) = infer_expr_type(expr, rels);
                if up == "COUNT_BIG" {
                    sql_type = SqlType::BigInt;
                }
                if let Some(existing) = aggs
                    .iter()
                    .find(|a| a.kind == kind && a.sql_type == sql_type)
                {
                    return Expr::Ident(existing.key.clone());
                }
                let key = format!("__agg_{}", aggs.len());
                aggs.push(AggSpec {
                    key: key.clone(),
                    kind,
                    sql_type,
                    nullable,
                });
                return Expr::Ident(key);
            }

            let new_args = args
                .iter()
                .map(|a| match a {
                    FunctionArg::Star => FunctionArg::Star,
                    FunctionArg::Expr(e) => {
                        FunctionArg::Expr(rewrite_expr_with_aggs(e, rels, group_by_exprs, aggs))
                    }
                })
                .collect();
            Expr::FunctionCall {
                name: name.clone(),
                distinct: *distinct,
                args: new_args,
                within_group: None,
                over: None,
                ignore_nulls: false,
            }
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(rewrite_expr_with_aggs(expr, rels, group_by_exprs, aggs)),
        },
        Expr::BinaryOp { op, left, right } => Expr::BinaryOp {
            op: *op,
            left: Box::new(rewrite_expr_with_aggs(left, rels, group_by_exprs, aggs)),
            right: Box::new(rewrite_expr_with_aggs(right, rels, group_by_exprs, aggs)),
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(rewrite_expr_with_aggs(expr, rels, group_by_exprs, aggs)),
            negated: *negated,
        },
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        } => Expr::Cast {
            expr: Box::new(rewrite_expr_with_aggs(expr, rels, group_by_exprs, aggs)),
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
                .map(|o| Box::new(rewrite_expr_with_aggs(o, rels, group_by_exprs, aggs))),
            when_clauses: when_clauses
                .iter()
                .map(|(w, t)| {
                    (
                        rewrite_expr_with_aggs(w, rels, group_by_exprs, aggs),
                        rewrite_expr_with_aggs(t, rels, group_by_exprs, aggs),
                    )
                })
                .collect(),
            else_clause: else_clause
                .as_ref()
                .map(|e| Box::new(rewrite_expr_with_aggs(e, rels, group_by_exprs, aggs))),
        },
        other => other.clone(),
    }
}
