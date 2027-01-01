use pockettsql_types::type_pair;
use pockettsql_types::collation::Name;
use super::dml::set_expr_references_name;
use super::from::lower_table_ref;
use super::*;

pub fn bind_select(
    stmt: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<BoundQuery, SqlError> {
    bind_select_into(stmt, conn, vars).map(|(bound, _)| bound)
}

#[derive(Clone, Copy, Debug)]
pub struct CopiedIdentity {
    pub ordinal: usize,
    pub seed: i64,
    pub increment: i64,
    /// The IDENTITY function asked for it, so that the rows have no values yet.
    pub generated: bool,
}

/// The highest parameter in a statement. A column that nothing reads can have
/// taken a slot after it.
pub(super) fn last_slot(sql: &str) -> usize {
    let mut quote = None;
    let mut last = 0;
    let mut bytes = sql.bytes().peekable();
    while let Some(byte) = bytes.next() {
        match (quote, byte) {
            (Some(open), _) if byte == open => quote = None,
            (None, b'\'' | b'"') => quote = Some(byte),
            (None, b'?') => {
                let mut slot = 0;
                while let Some(digit) = bytes.next_if(u8::is_ascii_digit) {
                    slot = slot * 10 + usize::from(digit - b'0');
                }
                last = last.max(slot);
            }
            _ => {}
        }
    }
    last
}

/// `(SELECT ...)` as a whole statement is the query itself, so that its
/// columns without a name stay without one.
fn without_outer_parentheses(stmt: &SelectStmt) -> &SelectStmt {
    match &stmt.body {
        SetExpr::Parenthesized(inner)
            if stmt.ctes.is_empty() && stmt.xml_namespaces.is_empty() && stmt.order_by.is_empty()
                && stmt.offset.is_none() && stmt.for_json.is_none() && stmt.for_xml.is_none()
                && stmt.max_recursion.is_none() && stmt.query_hints == Default::default() =>
            without_outer_parentheses(inner),
        _ => stmt,
    }
}

pub fn bind_select_into(
    stmt: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<(BoundQuery, Option<CopiedIdentity>), SqlError> {
    let stmt = without_outer_parentheses(stmt);
    let mut ctx = BindContext::new(conn, vars);
    let mut bound = lower_select(stmt, &mut ctx, vars.rowcount_limit())?;
    bound.sql = super::unread::leave_out(bound.sql);
    ctx.drop_params(last_slot(&bound.sql));
    bound.params = std::mem::take(&mut ctx.params);
    bound.param_origins = std::mem::take(&mut ctx.param_origins);
    bound.has_volatile_sysvar = ctx.has_volatile_sysvar;
    bound.startup = ctx.startup.finish(&bound.params);
    if stmt.body.into_target().is_some() && bound.columns.iter().any(|column| column.name.is_empty()) {
        return Err(SqlError::empty_name(5));
    }
    let copied = match &stmt.body {
        SetExpr::Query(q) if q.into.is_some() => ctx.copied_identity,
        _ => None,
    };
    Ok((bound, copied))
}

// A table expression exposes a complete ordered namespace. An explicit
// column list replaces every inner label, including duplicate labels.
pub(super) fn validate_relation_names(
    relation: &str, names: &[String], width: usize,
) -> Result<(), SqlError> {
    check_column_list(relation, names, width, RelationKind::Derived)
}

pub fn validate_view_projection(view: &CreateViewStmt, source: &[ColumnMeta]) -> Result<(), SqlError> {
    let inferred;
    let names = if view.columns.is_empty() {
        inferred = source.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        &inferred
    } else {
        // An explicit list is a relation alias list. Only inferred names
        // are validated as stored view output names.
        return validate_relation_names(view.name.table_name(), &view.columns, source.len());
    };
    check_column_list(view.name.table_name(), names, source.len(), RelationKind::View)
}

/// Bind before touching the module catalog. Parameter types are available
/// but caller variables must not leak into the stored definition.
pub fn validate_inline_function(
    function: &pockettsql_parser::CreateFunctionStmt,
    query: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<Vec<ColumnMeta>, SqlError> {
    let mut ctx = BindContext::new(conn, vars);
    ctx.module_params = Some(&function.params);
    let source = lower_select(query, &mut ctx, 0)?;
    let names = source.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
    check_column_list(function.name.table_name(), &names, names.len(), RelationKind::Function)?;
    Ok(source.columns)
}

enum RelationKind { Derived, View, Function }

fn check_column_list(
    relation: &str, names: &[String], width: usize, kind: RelationKind,
) -> Result<(), SqlError> {
    let stored = !matches!(kind, RelationKind::Derived);
    if names.len() != width {
        let (number, comparison) = if width > names.len() { (8158, "more") } else { (8159, "fewer") };
        return Err(SqlError::new(number, 16, 1, format!(
            "'{relation}' has {comparison} columns than were specified in the column list."
        )));
    }
    if !stored {
        let unnamed = names.iter().enumerate().filter(|(_, name)| name.is_empty()).map(|(i, _)| SqlError::new(8155, 16, 2, format!(
            "No column name was specified for column {} of '{relation}'.", i + 1)));
        let mut seen = std::collections::HashSet::with_capacity(width);
        let repeated = names.iter().filter(|name| !name.is_empty() && !seen.insert(name.name_key())).take(1).map(|name| SqlError::new(8156, 16, 1, format!(
            "The column '{name}' was specified multiple times for '{relation}'.")));
        return unnamed.chain(repeated).reduce(SqlError::followed_by).map_or(Ok(()), Err);
    }
    let mut seen = std::collections::HashSet::with_capacity(width);
    for (i, name) in names.iter().enumerate() {
        if name.is_empty() {
            if matches!(kind, RelationKind::Function) {
                return Err(SqlError::new(4514, 16, 1, format!(
                    "CREATE FUNCTION failed because a column name is not specified for column {}.", i + 1
                )));
            }
            return Err(SqlError::new(4511, 16, 1, format!(
                "Create View or Function failed because no column name was specified for column {}.", i + 1
            )));
        }
        if !seen.insert(name.name_key()) {
            return Err(SqlError::new(4506, 16, 1, format!(
                "Column names in each view or function must be unique. Column name '{name}' in view or function '{relation}' is specified more than once."
            )));
        }
    }
    Ok(())
}

pub(super) fn relation_names(
    relation: &str, explicit: &[String], source: &[ColumnMeta],
) -> Result<Vec<String>, SqlError> {
    let names = if explicit.is_empty() {
        source.iter().map(|c| c.name.clone()).collect()
    } else {
        explicit.to_vec()
    };
    validate_relation_names(relation, &names, source.len())?;
    Ok(names)
}

/// The hidden column with the depth of a row of a recursive CTE.
const DEPTH: &str = "__pockettsql_depth";

/// Split a CTE into its anchor and the members of the UNION ALL that read the
/// CTE itself.
fn recursive_parts(cte: &Cte) -> Result<(&SetExpr, Vec<&SetExpr>), SqlError> {
    let mut anchor = &cte.query.body;
    let mut steps = Vec::new();
    let mut distinct = false;
    while let SetExpr::SetOp { op: SetOp::Union, all, left, right } = anchor
        && set_expr_references_name(right, &cte.name)
    {
        distinct |= !*all;
        steps.push(without_parentheses(right));
        anchor = left;
    }
    let name = &cte.name;
    let united = matches!(&cte.query.body, SetExpr::SetOp { op: SetOp::Union, all: true, .. });
    let recursive = steps.is_empty() && !united
        && cte.query.table_references().iter().any(|read| read.parts.len() == 1 && read.table_name().same_name(name));
    if !recursive && steps.is_empty() && !matches!(anchor, SetExpr::SetOp { op: SetOp::Union, .. }) {
        return Ok((anchor, steps));
    }
    if distinct || recursive {
        return Err(SqlError::new(252, 16, 1, format!(
            "Recursive common table expression '{name}' does not contain a top-level UNION ALL operator.")));
    }
    if set_expr_references_name(anchor, name) {
        let mut first = anchor;
        while let SetExpr::SetOp { left, .. } = first {
            first = left;
        }
        if set_expr_references_name(first, name) {
            return Err(SqlError::new(246, 16, 1, format!("No anchor member was specified for recursive query \"{name}\".")));
        }
        return Err(SqlError::new(247, 16, 1, format!(
            "An anchor member was found in the recursive part of recursive query \"{name}\".")));
    }
    if steps.iter().any(|step| recursion_sources(step, name).len() > 1) {
        return Err(SqlError::new(253, 16, 1, format!(
            "Recursive member of a common table expression '{name}' has multiple recursive references.")));
    }
    steps.reverse();
    Ok((anchor, steps))
}

fn without_parentheses(body: &SetExpr) -> &SetExpr {
    match body {
        SetExpr::Parenthesized(inner) if inner.ctes.is_empty() && inner.order_by.is_empty() && inner.offset.is_none() =>
            without_parentheses(&inner.body),
        _ => body,
    }
}

/// The names that a recursive member gives to the CTE.
fn recursion_sources<'a>(step: &'a SetExpr, cte: &str) -> Vec<&'a str> {
    let SetExpr::Query(query) = step else { return Vec::new() };
    query.from.iter().flat_map(TableRef::relations).filter_map(|relation| match relation {
        TableFactor::Table { name, alias, .. } if name.parts.len() == 1 && name.table_name().same_name(cte) =>
            Some(alias.as_deref().unwrap_or(name.table_name())),
        _ => None,
    }).collect()
}

/// A recursive member has exactly the types and collations of the anchor.
fn check_recursive_types(
    cte: &str, anchor: &[ScopeColumn], anchor_info: &[ProjectionSemantics],
    member: &[ColumnMeta], member_info: &[ProjectionSemantics],
) -> Result<(), SqlError> {
    if anchor.len() != member.len() {
        return Err(SqlError::new(205, 16, 1, "All queries combined using a UNION, INTERSECT or EXCEPT operator must have an equal number of expressions in their target lists."));
    }
    // An untyped NULL is an int.
    let typed = |ty: &SqlType| if *ty == SqlType::Null { SqlType::Int } else { ty.clone() };
    let collation = |info: Option<&ProjectionSemantics>| info.and_then(|info| info.collation)
        .unwrap_or_else(|| pockettsql_types::collation::database_collation().name);
    for (i, (a, b)) in anchor.iter().zip(member).enumerate() {
        // An untyped NULL also takes any type of the anchor.
        let same = b.sql_type == SqlType::Null || typed(&a.sql_type) == b.sql_type
            && (!b.sql_type.is_string() || collation(anchor_info.get(i)) == collation(member_info.get(i)));
        if !same {
            return Err(SqlError::new(240, 16, 1, format!(
                "Types don't match between the anchor and the recursive part in column \"{}\" of recursive query \"{cte}\".", a.display_name)));
        }
    }
    Ok(())
}

pub(super) fn lower_ctes_into_prefix(
    ctes: &[Cte],
    reader: Option<&SelectStmt>,
    ctx: &mut BindContext<'_>,
) -> Result<(String, bool), SqlError> {
    if ctes.is_empty() {
        return Ok((String::new(), false));
    }
    let mut cte_sqls = Vec::with_capacity(ctes.len());
    let mut any_recursive = false;
    for cte in ctes {
        ctx.table_expressions.push(cte.clone());
        let mut hidden_depth_col = false;
        let (anchor, steps) = recursive_parts(cte)?;
        let sub_sql = if !steps.is_empty() {
            any_recursive = true;
            let (mut lsql, lcols, _, _, left_info) = lower_set_expr(anchor, ctx, &[])?;
            let names = relation_names(&cte.name, &cte.columns, &lcols)?;
            let cols: Vec<ScopeColumn> = lcols
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let cname = names[i].clone();
                    ScopeColumn {
                        qualifier: None,
                        display_name: cname.clone(),
                        physical_name: cname,
                        sql_type: c.sql_type.clone(),
                        // Recursive CTE outputs are nullable even for literal anchors.
                        nullable: true,
                        is_identity: c.is_identity,
                        hidden: c.hidden,
                        rowguid: false,
                        computed_sql: None,
                    }
                })
                .collect();
            // Each row carries its depth in a hidden column. A step that reads
            // the CTE in a derived table cannot see it.
            let sources: Option<Vec<&str>> = steps.iter().map(|step| recursion_sources(step, &cte.name).first().copied()).collect();
            let limit = ctx.max_recursion.zip(sources);
            ctx.ctes.insert(cte.name.name_key(), cols.clone());
            ctx.cte_semantics.insert(cte.name.name_key(), left_info.clone());
            let mut arms = Vec::with_capacity(steps.len());
            if let Some((max, sources)) = limit {
                hidden_depth_col = true;
                let mut cols_with_depth = cols.clone();
                cols_with_depth.push(ScopeColumn {
                    qualifier: None,
                    display_name: DEPTH.into(),
                    physical_name: DEPTH.into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    is_identity: false,
                    hidden: true,
                    rowguid: false,
                    computed_sql: None,
                });
                ctx.ctes.insert(cte.name.name_key(), cols_with_depth);
                lsql = format!("SELECT __rec_anc.*, 0 AS \"{DEPTH}\" FROM ({lsql}) AS __rec_anc");
                for (step, source) in steps.iter().zip(sources) {
                    let SetExpr::Query(step) = step else { unreachable!("a member with a source is a query") };
                    let mut step = step.clone();
                    step.projection.push(SelectItem::Expr {
                        expr: Expr::FunctionCall {
                            name: ObjectName::from(vec!["tsql_maxrec_step".into()]),
                            distinct: false,
                            args: vec![
                                FunctionArg::Expr(Expr::CompoundIdent(vec![source.to_owned(), DEPTH.into()])),
                                FunctionArg::Expr(Expr::Int(max.to_string())),
                            ],
                            within_group: None,
                            over: None,
                            ignore_nulls: false,
                        },
                        alias: Some(DEPTH.into()),
                    });
                    let mut arm = lower_query_spec(&step, ctx, &[], false)?;
                    arm.1.pop();
                    check_recursive_types(&cte.name, &cols, &left_info, &arm.1, &arm.4)?;
                    arms.push(arm.0);
                }
                ctx.ctes.insert(cte.name.name_key(), cols);
            } else {
                for step in &steps {
                    let arm = lower_set_expr(step, ctx, &[])?;
                    check_recursive_types(&cte.name, &cols, &left_info, &arm.1, &arm.4)?;
                    arms.push(arm.0);
                }
            }
            arms.into_iter().fold(lsql, |sql, arm| format!("{sql} UNION ALL {arm}"))
        } else {
            ctx.natural_order = reader.is_some_and(|stmt| super::natural_order::passes_order(stmt, Some(&cte.name)));
            ctx.startup.unread = matches!(cte.query.body, SetExpr::Query(_));
            if matches!(&cte.query.body, SetExpr::Query(q) if !q.distinct) {
                ctx.unread_cols = Some((String::new(), cte.columns.clone()));
            }
            let sub = lower_select_with_ctx(&cte.query, ctx)?;
            let names = relation_names(&cte.name, &cte.columns, &sub.columns)?;
            let cols: Vec<ScopeColumn> = sub
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let cname = names[i].clone();
                    ScopeColumn {
                        qualifier: None,
                        display_name: cname.clone(),
                        physical_name: cname,
                        sql_type: c.sql_type.clone(),
                        nullable: c.nullable,
                        is_identity: c.is_identity,
                        hidden: c.hidden,
                        rowguid: false,
                        computed_sql: None,
                    }
                })
                .collect();
            ctx.ctes.insert(cte.name.name_key(), cols);
            ctx.cte_semantics.insert(cte.name.name_key(), sub.projection_semantics);
            sub.sql
        };
        let col_list = if cte.columns.is_empty() {
            String::new()
        } else {
            let mut quoted: Vec<String> = cte.columns.iter().map(|c| sqlite_ident(c)).collect();
            if hidden_depth_col {
                quoted.push(sqlite_ident(DEPTH));
            }
            format!(" ({})", quoted.join(", "))
        };
        cte_sqls.push(format!("{}{col_list} AS ({sub_sql})", sqlite_ident(&cte.name.name_key())));
    }
    let mut prefix = String::from(if any_recursive { "WITH RECURSIVE " } else { "WITH " });
    prefix.push_str(&cte_sqls.join(", "));
    prefix.push(' ');
    Ok((prefix, any_recursive))
}

pub fn lower_select_with_ctx(
    stmt: &SelectStmt,
    ctx: &mut BindContext<'_>,
) -> Result<BoundQuery, SqlError> {
    ctx.reads_relation = true;
    // A nested relation is not a statement result. Limiting it changes
    // aggregates, joins and the denominator of an outer TOP PERCENT.
    match ctx.clause {
        Clause::GroupBy => return Err(crate::expr::group_by_expression_error()),
        Clause::Aggregate if !ctx.aggregates_filter => return Err(crate::expr::nested_aggregate_error()),
        _ => {}
    }
    let running = ctx.running.take();
    let outer = (ctx.clause, ctx.in_projection);
    ctx.in_projection = matches!(outer.0, Clause::Select | Clause::Having) && !ctx.outer_scope.is_empty();
    ctx.clause = Clause::Select;
    let result = lower_select(stmt, ctx, 0);
    (ctx.clause, ctx.in_projection) = outer;
    ctx.running = running;
    result
}

fn lower_select(
    stmt: &SelectStmt,
    ctx: &mut BindContext<'_>,
    rc: i64,
) -> Result<BoundQuery, SqlError> {
    pockettsql_types::stack::check()?;
    let applied = ctx.applied.take();
    let mut known = std::mem::take(&mut ctx.known);
    if stmt.offset.is_some() || stmt.for_json.is_some() || stmt.for_xml.is_some() {
        known.clear();
    }
    let unread_cols = ctx.unread_cols.take();
    if stmt.offset.is_some() && matches!(&stmt.body, SetExpr::Query(q) if q.top.is_some()) {
        return Err(SqlError::new(10741, 15, 2, "A TOP can not be used in the same query or sub-query as a OFFSET."));
    }
    ctx.limit_recursion(stmt.max_recursion);
    // Before the binder gives an order to the aggregates that have none.
    grouping::check_text_aggregates(&stmt.body, &stmt.order_by)?;
    let grouped;
    let stmt = if let SetExpr::Query(q) = &stmt.body
        && q.group_all && let Some((query, order_by)) = grouping::with_empty_groups(q, &stmt.order_by, ctx)?
    {
        grouped = SelectStmt { body: SetExpr::Query(query), order_by, ..stmt.clone() };
        &grouped
    } else {
        stmt
    };
    let mut rewritten;
    // ORDER BY is owned by SelectStmt. Rewrite its window inputs along
    // with the projection before handing the body to the set binder.
    let stmt = if !stmt.order_by.is_empty()
        && let SetExpr::Query(q) = &stmt.body
        && let Some((query, order)) = group_windows::split(q, &stmt.order_by)
    {
        rewritten = stmt.clone();
        rewritten.body = SetExpr::Query(query);
        rewritten.order_by = order;
        &rewritten
    } else {
        stmt
    };
    let unnumbered = super::natural_order::without_number_order(stmt);
    let stmt = unnumbered.as_ref().unwrap_or(stmt);
    let matters = std::mem::replace(&mut ctx.natural_order, false);
    let force = std::mem::take(&mut ctx.force_column_aliases);
    let (cte_prefix, _) = lower_ctes_into_prefix(&stmt.ctes, matters.then_some(stmt), ctx)?;
    ctx.force_column_aliases = force;
    let numbered = super::natural_order::with_window_order(stmt, ctx)?;
    let stmt = numbered.as_ref().unwrap_or(stmt);
    let scanned = super::natural_order::with_scan_order(stmt, matters, ctx)?;
    let unscanned = stmt;
    let stmt = scanned.as_ref().unwrap_or(stmt);
    ctx.natural_order = matters && super::natural_order::passes_order(stmt, None);
    let is_distinct = |stmt: &SelectStmt| matches!(&stmt.body, SetExpr::Query(q) if q.distinct);
    ctx.unique_rows = is_distinct(unscanned) && !is_distinct(stmt);
    let gives_inputs = std::mem::take(&mut ctx.gives_inputs) && rc == 0 && stmt.offset.is_none()
        && stmt.for_json.is_none() && stmt.for_xml.is_none()
        && matches!(&stmt.body, SetExpr::Query(q)
            if q.top.as_ref().is_none_or(|t| !t.percent && !t.with_ties)
                && !q.distinct && q.group_by.is_empty() && q.group_by_sets.is_none() && !totals(q));
    ctx.takes_sorted = !unscanned.order_by.is_empty()
        && matches!(&stmt.body, SetExpr::Query(q) if !q.distinct && q.group_by.is_empty() && q.group_by_sets.is_none() && !totals(q));

    let prev_consumed = ctx.order_by_consumed;
    ctx.order_by_consumed = false;
    let rank_page = stmt.offset.is_some() && !ctx.outer_scope.is_empty()
        && matches!(stmt.body, SetExpr::Query(_));
    ctx.applied = applied;
    ctx.unread_cols = unread_cols;
    ctx.gives_inputs = gives_inputs;
    ctx.known = known;
    let (body_sql, mut columns, top_spec_opt, mut scope_for_order, mut projection_semantics) =
        match &stmt.body {
            SetExpr::Query(q) if rank_page => lower_query_spec(q, ctx, &stmt.order_by, true)?,
            _ => lower_set_expr(&stmt.body, ctx, &stmt.order_by)?,
        };
    for (column, info) in columns.iter_mut().zip(&projection_semantics) {
        *column = std::mem::replace(column, ColumnMeta::new("", SqlType::Null, true, false)).with_collation(info.collation);
        column.user_type = info.user_type;
    }
    ctx.natural_order = false;
    let mut late = ctx.computed_late.take();
    if gives_inputs {
        ctx.inputs = late.take();
    }
    let ob_consumed = ctx.order_by_consumed;
    ctx.order_by_consumed = prev_consumed;

    let set_order_error = || SqlError::new(104, 16, 1,
        "ORDER BY items must appear in the select list if the statement contains a UNION, INTERSECT or EXCEPT operator.");
    let is_set = matches!(stmt.body, SetExpr::SetOp { .. });
    if is_set {
        let mut seen = Vec::new();
        for (at, o) in stmt.order_by.iter().enumerate() {
            let named = |name: &str| columns.iter().position(|c| c.name.same_name(name));
            if let Expr::String { value, .. } = &o.expr && named(value).is_some() {
                continue;
            }
            grouping::check_order_item(&o.expr, at, columns.len()).map_err(|e| if e.number == 108 { e.followed_by(set_order_error()) } else { e })?;
            let position = match &o.expr {
                Expr::Int(n) => n.parse::<usize>().ok().map(|n| n - 1),
                Expr::Ident(name) | Expr::QuotedIdent(name) =>
                    match named(name).or_else(|| renamed_column(&stmt.body, name)) {
                        Some(at) => Some(at),
                        None => return Err(set_order_error()),
                    },
                Expr::CompoundIdent(_) => None,
                _ => return Err(set_order_error()),
            };
            if position.is_some() && seen.contains(&position) {
                return Err(grouping::repeated_order_error());
            }
            seen.push(position);
        }
    }

    if let Some(fj) = &stmt.for_json {
        // The first query names the columns, and FOR JSON takes its nvarchar as plain text.
        if is_set {
            for (info, column) in projection_semantics.iter_mut().zip(&ctx.set_marks) {
                info.json = if column.plain { JsonMark::None } else { column.mark };
            }
        }
        if fj.auto_mode && !has_named_relation(&stmt.body) {
            return Err(SqlError::new(13600, 16, 1,
                "FOR JSON AUTO requires at least one table for generating JSON objects. Use FOR JSON PATH or add a FROM clause with a table name."));
        }
        if fj.auto_mode && matches!(&stmt.body, SetExpr::Query(q) if q.projection.iter().zip(&columns).any(|(item, column)|
            column.name.is_empty() && q.projection.len() == columns.len() && matches!(item, SelectItem::Expr { alias: None, .. })))
        {
            return Err(pockettsql_catalog::functions::for_json::unnamed_column());
        }
        pockettsql_catalog::functions::for_json::validate_projection(&columns, fj.auto_mode)?;
    }

    let mut sql = cte_prefix;
    let wrap_setop = matches!(stmt.body, SetExpr::SetOp { .. })
        && ((!stmt.order_by.is_empty() && !ob_consumed) || stmt.offset.is_some());
    if wrap_setop {
        sql.push_str(&format!("SELECT * FROM ({body_sql}) AS __setop"));
    } else {
        sql.push_str(&body_sql);
    }

    let mut order_clause = String::new();
    if !stmt.order_by.is_empty() && !ob_consumed {
        let mut obs = Vec::new();
        let projected_order = |idx: usize, dir: &str| -> Result<String, SqlError> {
            let ordinal = idx + 1;
            let Some(column) = columns.get(idx) else {
                return Err(SqlError::internal("Invalid projected order key."));
            };
            crate::expr::check_sortable(&column.sql_type)?;
            let twice = |name: &str| columns.iter().enumerate().any(|(i, c)| i != idx && c.name.same_name(name));
            if matches!(column.sql_type, SqlType::VarBinary(_)) && !column.name.is_empty() && !twice(&column.name) {
                return Ok(format!("tsql_bin_key({}) {dir}", sqlite_ident(&column.name)));
            }
            if column.sql_type != SqlType::UniqueIdentifier {
                let name = projection_semantics.get(idx).and_then(|info| info.collation);
                let suffix = crate::expr::unicode_order_suffix(&column.sql_type, name);
                return Ok(format!("{ordinal}{suffix} {dir}"));
            }
            let name = if column.name.is_empty() {
                format!("column_{ordinal}")
            } else {
                column.name.clone()
            };
            if twice(&name) {
                return Err(SqlError::internal("Ambiguous GUID projection in ordinal ORDER BY."));
            }
            Ok(format!("tsql_guid_key({}) {dir}", sqlite_ident(&name)))
        };
        // A subquery can sort by a column of the query around it.
        scope_for_order.columns.extend_from_slice(&ctx.outer_scope);
        for o in &stmt.order_by {
            // The text of a constant names a column of the result.
            let named = match &o.expr {
                Expr::String { value, .. } => Some(value),
                Expr::QuotedIdent(name) if !ctx.vars.quoted_identifier() => Some(name),
                _ => None,
            }.and_then(|name| columns.iter().position(|c| c.name.same_name(name)));
            if let Some(at) = named {
                obs.push(projected_order(at, if o.asc { "ASC" } else { "DESC" })?);
                continue;
            }
            if let Expr::Int(n_str) = &o.expr
                && let Ok(ord) = n_str.parse::<usize>()
                && ord >= 1
                && ord <= columns.len()
            {
                let dir = if o.asc { "ASC" } else { "DESC" };
                obs.push(projected_order(ord - 1, dir)?);
                continue;
            }
            let dir = if o.asc { "ASC" } else { "DESC" };
            // A name means the output column before a column of the source.
            let computed = computed_output(&stmt.body, &o.expr, ctx.vars.quoted_identifier());
            if let Some((name, expr)) = computed {
                let mut named = columns.iter().enumerate().filter(|(_, c)| c.name.same_name(name));
                let at = named.next().map(|(i, _)| i);
                if named.next().is_some() {
                    return Err(SqlError::new(209, 16, 1, format!("Ambiguous column name '{name}'.")));
                }
                if let Some(at) = at && (columns[at].sql_type != SqlType::UniqueIdentifier || matches!(expr, Expr::Subquery(_))) {
                    obs.push(projected_order(at, dir)?);
                    continue;
                }
            }
            // The key of a GUID is an expression, in which SQLite reads the source column.
            let order_expr = computed.map_or(&o.expr, |(_, expr)| expr);
            std::mem::swap(&mut ctx.relation_semantics, &mut scope_for_order.relations);
            std::mem::swap(&mut ctx.table_aliases, &mut scope_for_order.aliases);
            let bound = lower_expr(order_expr, ctx, &scope_for_order.columns);
            let order_collation = crate::expr::projected_collation(order_expr, ctx);
            std::mem::swap(&mut ctx.table_aliases, &mut scope_for_order.aliases);
            std::mem::swap(&mut ctx.relation_semantics, &mut scope_for_order.relations);
            let be = match bound {
                Ok(be) => be,
                Err(err) => {
                    if is_set
                        && let Expr::Ident(name) | Expr::QuotedIdent(name) = &o.expr
                        && !columns.iter().any(|c| c.name.same_name(name))
                        && let Some(at) = renamed_column(&stmt.body, name)
                    {
                        obs.push(projected_order(at, dir)?);
                        continue;
                    }
                    if let Expr::Ident(col_name) = &o.expr {
                        let mut matches = columns
                            .iter()
                            .enumerate()
                            .filter(|(_, c)| c.name.same_name(col_name));
                        if let (Some((idx, _)), None) = (matches.next(), matches.next()) {
                            obs.push(projected_order(idx, dir)?);
                            continue;
                        }
                    } else if matches!(stmt.body, SetExpr::SetOp { .. })
                        && let Expr::CompoundIdent(parts) = &o.expr
                        && let Some(col_name) = parts.last()
                    {
                        let qual_opt = if parts.len() >= 2 {
                            Some(parts[parts.len() - 2].as_str())
                        } else {
                            None
                        };
                        let found_idx = if let Some(q) = qual_opt {
                            scope_for_order.columns.iter().position(|sc| {
                                sc.qualifier
                                    .as_deref()
                                    .is_some_and(|sq| sq.same_name(q))
                                    && sc.display_name.same_name(col_name)
                            })
                        } else {
                            let mut matches = columns
                                .iter()
                                .enumerate()
                                .filter(|(_, c)| c.name.same_name(col_name));
                            matches.next().map(|(i, _)| i)
                        };
                        if let Some(idx) = found_idx {
                            obs.push(projected_order(idx, dir)?);
                            continue;
                        }
                    }
                    return Err(err);
                }
            };
            if matches!(stmt.body, SetExpr::SetOp { .. })
                && let Expr::CompoundIdent(parts) = &o.expr
                && let Some(col_name) = parts.last()
                && parts.len() >= 2
            {
                let q = parts[parts.len() - 2].as_str();
                if let Some(idx) = scope_for_order.columns.iter().position(|sc| {
                    sc.qualifier
                        .as_deref()
                        .is_some_and(|sq| sq.same_name(q))
                        && sc.display_name.same_name(col_name)
                }) {
                    obs.push(projected_order(idx, dir)?);
                    continue;
                }
            }
            crate::expr::check_sortable(&be.sql_type)?;
            let word = crate::expr::unicode_order_suffix(&be.sql_type, order_collation);
            let coll = if !word.is_empty() {
                word.as_str()
            } else if be.sql_type.is_string() && !crate::expr::computes_text(order_expr) && !matches!(o.expr,
                Expr::Collate { .. } | Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_)
            ) {
                // Direct references already carry the source column's collation.
                // An explicit default here overrides even a binary sort key.
                " COLLATE SQL_Latin1_General_CP1_CI_AS"
            } else {
                ""
            };
            obs.push(format!("{}{coll} {dir}", be.into_order_sql()));
        }
        scope_for_order.columns.truncate(scope_for_order.columns.len() - ctx.outer_scope.len());
        order_clause = format!(" ORDER BY {}", obs.join(", "));
    }

    let ranked_columns = || columns.iter().enumerate().map(|(i, c)| {
        let name = if c.name.is_empty() { format!("column_{}", i + 1) } else { sqlite_ident(&c.name) };
        format!("__top.p{i} AS {name}")
    }).collect::<Vec<_>>();
    let top_columns = || late.as_ref().map_or_else(|| ranked_columns().join(", "), |late| late.list(|at| format!("__top.p{at}")));
    if let Some(TopSpec::Ranked { ref value, percent, ties }) = top_spec_opt
        && stmt.offset.is_none()
    {
        let key = if ties { "__pockettsql_top_rnk" } else { "__pockettsql_top_rn" };
        let limit = if percent {
            format!("tsql_top_limit({value}, __top.__pockettsql_top_tot)")
        } else {
            format!("tsql_top_limit({value})")
        };
        let filter_sql = format!("__top.{key} <= {limit} ORDER BY __top.{key} ASC");
        let rc_limit = if rc > 0 {
            format!(" LIMIT {rc}")
        } else {
            String::new()
        };
        let wrapped = format!(
            "SELECT {} FROM ({sql}) AS __top WHERE {filter_sql}{rc_limit}",
            top_columns()
        );
        return Ok(BoundQuery {
            sql: wrapped,
            params: Vec::new(),
            param_origins: Vec::new(),
            has_volatile_sysvar: false,
            columns,
            projection_semantics,
            startup: None,
        });
    }

    ctx.startup.add_order(&order_clause);
    sql.push_str(&order_clause);

    if let Some(off) = &stmt.offset {
        scope_for_order.columns.extend_from_slice(&ctx.outer_scope);
        // After a constant OFFSET 0 the server treats FETCH as TOP.
        let count = if crate::expr::known_int(off) == Some(0) { "tsql_top_limit" } else { "tsql_fetch" };
        let offset = lower_limit_expr(RowLimit::Offset, off, ctx, &scope_for_order.columns);
        // The type of FETCH is checked first.
        let fetch = stmt.fetch.as_ref().map(|fet| lower_limit_expr(RowLimit::Fetch, fet, ctx, &scope_for_order.columns)).transpose()?;
        let offset = offset?;
        if rank_page {
            let rn = "__top.__pockettsql_top_rn";
            let mut predicate = format!("{rn} > tsql_offset({offset})");
            if let Some(fetch) = fetch {
                predicate.push_str(&format!(" AND {rn} - tsql_offset({offset}) <= {count}({fetch})"));
            }
            sql = format!("SELECT {} FROM ({sql}) AS __top WHERE {predicate} ORDER BY {rn}", top_columns());
            if rc > 0 { sql.push_str(&format!(" LIMIT {rc}")); }
        } else {
            let limit = match (fetch, rc > 0) {
                (Some(value), true) => format!("MIN({count}({value}), {rc})"),
                (Some(value), false) => format!("{count}({value})"),
                (None, true) => rc.to_string(),
                (None, false) => "-1".to_string(),
            };
            sql.push_str(&format!(" LIMIT {limit} OFFSET tsql_offset({offset})"));
        }
    } else if let Some(TopSpec::Limit(top_sql)) = top_spec_opt {
        if rc > 0 {
            sql.push_str(&format!(" LIMIT MIN(CAST(({top_sql}) AS INTEGER), {rc})"));
        } else {
            sql.push_str(&format!(" LIMIT {top_sql}"));
        }
    } else if rc > 0 {
        sql.push_str(&format!(" LIMIT {rc}"));
    } else if late.is_some() {
        // The query around it has a limit too, which keeps the two apart.
        sql.push_str(" LIMIT -1");
    }
    if let Some(late) = late.filter(|_| !(rank_page && stmt.offset.is_some())) {
        sql = late.around(&sql);
    }

    Ok(BoundQuery {
        sql,
        params: Vec::new(),
        param_origins: Vec::new(),
        has_volatile_sysvar: false,
        columns,
        projection_semantics,
        startup: None,
    })
}

enum TopSpec {
    Limit(String),
    Ranked { value: String, percent: bool, ties: bool },
}

// SQLite LIMIT cannot reference an enclosing row. A ranked filter can.
fn needs_rank(top: &TopClause, ctx: &BindContext<'_>) -> bool {
    top.with_ties || top.percent ||
        (!ctx.outer_scope.is_empty() && !matches!(&*top.expr, Expr::Int(_)))
}
// ORDER BY binds after lowering FROM. Keep input comparison metadata
// available until each hidden order expression has been bound.
#[derive(Default)]
struct OrderScope {
    columns: Vec<ScopeColumn>,
    relations: RelationSemantics,
    aliases: Vec<(String, TableMeta)>,
}

impl From<Vec<ScopeColumn>> for OrderScope {
    fn from(columns: Vec<ScopeColumn>) -> Self {
        Self { columns, ..Self::default() }
    }
}

type LowerSetResult = (String, Vec<ColumnMeta>, Option<TopSpec>, OrderScope, Vec<ProjectionSemantics>);

// TOP belongs to the operand that owns it. Lower that operand as a complete
// SELECT so PERCENT, ties and a plain LIMIT share the standalone implementation.
/// How many operators run before the last one of a compound query.
fn set_operators(mut query: &SetExpr) -> usize {
    let mut count = 0;
    while let SetExpr::SetOp { left, .. } = query {
        count += 1;
        query = left;
    }
    count
}

fn lower_set_operand(expr: &SetExpr, ctx: &mut BindContext<'_>) -> Result<LowerSetResult, SqlError> {
    if matches!(expr, SetExpr::Query(q) if q.top.is_some()) {
        let select = SelectStmt {
            body: expr.clone(),
            ctes: Vec::new(),
            xml_namespaces: Vec::new(),
            order_by: Vec::new(),
            offset: None,
            fetch: None,
            for_json: None,
            for_xml: None,
            max_recursion: None,
            query_hints: Default::default(),
        };
        return lower_set_expr(&SetExpr::Parenthesized(Box::new(select)), ctx, &[]);
    }
    lower_set_expr(expr, ctx, &[])
}

// A positional CTE avoids relying on unique or even named input expressions.
// The outer projection restores the first operand's public column names.
fn normalize_set_operand(
    sql: String, source: &[ColumnMeta], output: &[ColumnMeta],
    input_info: &[ProjectionSemantics], output_info: &[ProjectionSemantics],
) -> String {
    // Computed values of these types have no declared collation to compare by.
    let needs_conversion = source.iter().zip(output).any(|(src, dst)| {
        matches!(dst.sql_type, SqlType::SqlVariant | SqlType::DateTimeOffset(_)) || src.sql_type != dst.sql_type && (
            matches!(dst.sql_type, SqlType::Xml | SqlType::UniqueIdentifier) || dst.sql_type.is_clr()
                || (matches!(dst.sql_type, SqlType::Char(_) | SqlType::NChar(_)) && src.sql_type.is_string())
                || dst.sql_type.common_temporal(&src.sql_type).is_some()
                || (dst.sql_type.is_datetime() && src.sql_type.is_numeric())
            || (crate::expr::is_binary_value(&src.sql_type) && !crate::expr::is_binary_value(&dst.sql_type))
            || (dst.sql_type.is_numeric()
                && (src.sql_type.is_string() || src.sql_type.is_numeric())
                && !(src.sql_type.is_integer() && dst.sql_type.is_integer()))
        )
    });
    let national = |c: &ColumnMeta| c.sql_type.is_string() && !c.sql_type.is_ansi();
    let needs_collation = input_info.iter().zip(output_info)
        .any(|(src, dst)| dst.collation.is_some() && src.collation != dst.collation)
        || source.iter().zip(output).any(|(src, dst)| dst.sql_type.is_string() && national(src) != national(dst));
    if !needs_conversion && !needs_collation {
        return sql;
    }
    let aliases = (0..source.len()).map(|i| format!("__c{i}")).collect::<Vec<_>>();
    let projection = source.iter().zip(output).zip(&aliases).zip(output_info).map(|(((src, dst), alias), info)| {
        let value = crate::expr::BoundExpr {
            sql: crate::expr::branch_sql(alias.clone(), &src.sql_type, &dst.sql_type),
            sql_type: dst.sql_type.clone(),
            nullable: src.nullable,
        }.with_key_collation();
        if dst.sql_type.is_string() {
            let name = info.collation.unwrap_or_else(|| pockettsql_types::collation::database_collation().name);
            format!("{} COLLATE {} AS {}", value.sql, pockettsql_types::collation::comparison_name(name, &dst.sql_type), sqlite_ident(&dst.name))
        } else {
            format!("{} AS {}", value.sql, sqlite_ident(&dst.name))
        }
    }).collect::<Vec<_>>();
    let name = private_cte_name("__pql_operand", &sql);
    format!("SELECT {} FROM (WITH {name}({}) AS ({sql}) SELECT * FROM {name})",
        projection.join(", "), aliases.join(", "))
}

/// SQLite finds equal rows by the bytes of a binary value. SQL Server also takes
/// values as equal that differ only in the zeros at the end.
fn has_binary(columns: &[ColumnMeta]) -> bool {
    columns.iter().any(|c| matches!(c.sql_type, SqlType::VarBinary(_)))
}

/// The columns of `sql` by position, each with the name that a query gives it.
fn over_slots(sql: &str, columns: &[ColumnMeta], function: &str, collation: &str) -> String {
    let source = private_cte_name("__pql_binary", sql);
    let slots = (0..columns.len()).map(|at| format!("__b{at}")).collect::<Vec<_>>();
    let list = columns.iter().zip(&slots).enumerate().map(|(at, (column, slot))| {
        let name = if column.name.is_empty() { format!("column_{}", at + 1) } else { column.name.clone() };
        match column.sql_type {
            SqlType::VarBinary(_) => format!("{function}({slot}){collation} AS {}", sqlite_ident(&name)),
            _ => format!("{slot} AS {}", sqlite_ident(&name)),
        }
    }).collect::<Vec<_>>();
    format!("SELECT {} FROM (WITH {source}({}) AS ({sql}) SELECT * FROM {source})", list.join(", "), slots.join(", "))
}

/// Text with a collation that finds the equal values.
fn binary_as_text(sql: &str, columns: &[ColumnMeta]) -> String {
    over_slots(sql, columns, "tsql_bin_text", " COLLATE TSQL_BINARY")
}

fn text_as_binary(sql: &str, columns: &[ColumnMeta]) -> String {
    over_slots(sql, columns, "tsql_text_bin", "")
}

fn distinct_rows(sql: &str, columns: &[ColumnMeta]) -> String {
    if has_binary(columns) {
        text_as_binary(&format!("SELECT DISTINCT * FROM ({})", binary_as_text(sql, columns)), columns)
    } else {
        format!("SELECT DISTINCT * FROM ({sql})")
    }
}

/// The expression that an operand of UNION, INTERSECT or EXCEPT returns.
fn set_item(operand: &SetExpr, at: usize) -> Option<&Expr> {
    let SetExpr::Query(q) = operand else { return None };
    if q.projection.iter().any(|item| !matches!(item, SelectItem::Expr { .. })) {
        return None;
    }
    match q.projection.get(at)? {
        SelectItem::Expr { expr, .. } => Some(expr),
        _ => None,
    }
}

fn lower_set_expr(
    set_expr: &SetExpr,
    ctx: &mut BindContext<'_>,
    outer_order_by: &[OrderByExpr],
) -> Result<LowerSetResult, SqlError> {
    pockettsql_types::stack::check()?;
    let applied = ctx.applied.take();
    let known = std::mem::take(&mut ctx.known);
    let unread_cols = ctx.unread_cols.take();
    match set_expr {
        SetExpr::Query(q) => {
            ctx.applied = applied;
            ctx.unread_cols = unread_cols;
            ctx.known = known;
            // Bare operands of a set operation do not pass through lower_select.
            if outer_order_by.is_empty() && let Some((outer, _)) = group_windows::split(q, &[]) {
                lower_query_spec(&outer, ctx, &[], false)
            } else {
                lower_query_spec(q, ctx, outer_order_by, false)
            }
        }
        SetExpr::Parenthesized(inner) => {
            ctx.applied = applied.filter(|_| outer_order_by.is_empty());
            ctx.unread_cols = unread_cols.filter(|_| outer_order_by.is_empty());
            ctx.known = known;
            let prev_force = ctx.force_column_aliases;
            ctx.force_column_aliases = true;
            let sub_res = lower_select_with_ctx(inner, ctx);
            ctx.force_column_aliases = prev_force;
            let sub = sub_res?;
            let scope: Vec<_> = sub
                .columns
                .iter()
                .map(|c| ScopeColumn {
                    qualifier: None,
                    display_name: c.name.clone(),
                    physical_name: c.name.clone(),
                    sql_type: c.sql_type.clone(),
                    nullable: c.nullable,
                    is_identity: c.is_identity,
                    hidden: c.hidden,
                    rowguid: false,
                    computed_sql: None,
                })
                .collect();
            Ok((
                format!("SELECT * FROM ({})", sub.sql),
                sub.columns,
                None,
                OrderScope::from(scope),
                sub.projection_semantics,
            ))
        }
        SetExpr::SetOp {
            op,
            all,
            left,
            right,
        } => {
            // The other operators compare the columns.
            let applied = applied.filter(|_| *op == SetOp::Union && *all && outer_order_by.is_empty());
            ctx.applied.clone_from(&applied);
            ctx.set_marks.clear();
            let known = if *op == SetOp::Union { known::by_place(known, left) } else { Vec::new() };
            ctx.known.clone_from(&known);
            let (lsql, left_cols, _, lscope, left_info) = lower_set_operand(left, ctx)?;
            let first = if matches!(left.as_ref(), SetExpr::SetOp { .. }) {
                std::mem::take(&mut ctx.set_marks)
            } else {
                left_cols.iter().zip(&left_info).map(|(c, info)| SetMark {
                    plain: matches!(c.sql_type, SqlType::NVarChar(Some(_))) && info.json == JsonMark::None,
                    mark: info.json,
                }).collect()
            };
            ctx.applied = applied;
            ctx.known = known;
            let (rsql, rcols, _, _, right_info) = lower_set_operand(right, ctx)?;
            if left_cols.len() != rcols.len() {
                return Err(SqlError::new(205, 16, 1, "All queries combined using a UNION, INTERSECT or EXCEPT operator must have an equal number of expressions in their target lists."));
            }
            if !(*op == SetOp::Union && *all)
                && let Some(ty) = left_cols.iter().zip(&rcols).flat_map(|(l, r)| [&l.sql_type, &r.sql_type]).find(|ty| !ty.is_comparable())
            {
                return Err(SqlError::new(5335, 16, 1, format!(
                    "The data type {} cannot be used as an operand to the UNION, INTERSECT or EXCEPT operators because it is not comparable.",
                    ty.sql_server_name())));
            }
            let mut lcols = left_cols.clone();
            let mut rcols = rcols;
            for (at, (lc, rc)) in lcols.iter_mut().zip(rcols.iter_mut()).enumerate() {
                type_pair::check(type_pair::Operation::Branch, &lc.sql_type, &rc.sql_type)?;
                let mut types = [lc.sql_type.clone(), rc.sql_type.clone()];
                if let (Some(l), Some(r)) = (set_item(left, at), set_item(right, at)) {
                    crate::expr::fit_integer_literals([l, r], &mut types);
                }
                if *op != SetOp::Union {
                    // The conversion of a constant, or of a decimal to float, can give NULL.
                    let approximate = |ty: &SqlType| matches!(ty, SqlType::Float | SqlType::Real);
                    let decimal = |ty: &SqlType| matches!(ty, SqlType::Decimal { .. } | SqlType::Numeric { .. });
                    lc.nullable |= decimal(&types[0]) && approximate(&types[1]) || *op == SetOp::Except && types[0] != lc.sql_type;
                    rc.nullable |= decimal(&types[1]) && approximate(&types[0]) || types[1] != rc.sql_type;
                }
                let [ty, other] = types;
                let ty = crate::expr::widen_set_type(ty, &other);
                if *op == SetOp::Intersect {
                    lc.nullable &= rc.nullable;
                }
                lc.sql_type = ty;
                if *op == SetOp::Union {
                    lc.is_identity = false;
                    lc.nullable |= rc.nullable;
                }
            }
            let operation = match op {
                SetOp::Union if *all => "UNION ALL",
                SetOp::Union => "UNION",
                SetOp::Intersect => "INTERSECT",
                SetOp::Except => "EXCEPT",
            };
            let output_info = left_info.iter().zip(&right_info).zip(&lcols)
                .map(|((&l, &r), col)| {
                    if col.sql_type.is_string() {
                        l.combine(r, operation).map(|both| {
                            // The rows come from the left side.
                            let left = matches!(op, SetOp::Except | SetOp::Intersect) && l.json == JsonMark::Long;
                            if left { ProjectionSemantics { json: l.json, ..both } } else { both }
                        }).map_err(|error| match (l.collation, r.collation) {
                            (Some(a), Some(b)) if operation == "UNION ALL" && col.sql_type.is_ansi() =>
                                crate::expr::unresolved_collation(a, b, &col.sql_type, operation),
                            _ => error,
                        })
                    } else {
                        Ok(ProjectionSemantics::default())
                    }
                }).collect::<Result<Vec<_>, SqlError>>()?;
            ctx.set_marks = first.into_iter().zip(&right_info).zip(&output_info).map(|((first, right), both)| SetMark {
                plain: first.plain,
                mark: if [first.mark, right.json].contains(&JsonMark::Short) { JsonMark::Short } else { both.json },
            }).collect();
            // A table expression loses the mark where a value stays as it is.
            let mut output_info = output_info;
            for (info, (left, right)) in output_info.iter_mut().zip(left_cols.iter().zip(&rcols)) {
                if info.json == JsonMark::Short && (matches!(left.sql_type, SqlType::NChar(_)) || matches!(right.sql_type, SqlType::NChar(_))) {
                    info.json = JsonMark::None;
                }
            }
            for (info, (left, column)) in output_info.iter_mut().zip(left_info.iter().zip(&left_cols)) {
                if info.json == JsonMark::Short && left.json == JsonMark::None && column.sql_type == SqlType::NVarChar(Some(4000)) {
                    info.json = JsonMark::None;
                }
            }
            let lsql = normalize_set_operand(lsql, &left_cols, &lcols, &left_info, &output_info);
            let rsql = normalize_set_operand(rsql, &rcols, &lcols, &right_info, &output_info);
            // SQLite takes 500 terms in one compound SELECT.
            let lsql = if set_operators(left) % 400 == 399 { format!("SELECT * FROM ({lsql})") } else { lsql };
            // SQLite evaluates compound operators left-to-right. Keep
            // right-hand compound expressions intact through translation.
            let rsql = if matches!(right.as_ref(), SetExpr::SetOp { .. }) {
                format!("SELECT * FROM ({rsql})")
            } else {
                rsql
            };
            let kw = match (op, *all) {
                (SetOp::Union, true) => "UNION ALL",
                (SetOp::Union, false) => "UNION",
                (SetOp::Intersect, false) => "INTERSECT",
                (SetOp::Except, false) => "EXCEPT",
                (_, true) => return Err(SqlError::invalid_syntax("Incorrect syntax near 'ALL'.")),
            };
            let joined = if !*all && has_binary(&lcols) {
                let sides = [lsql, rsql].map(|sql| binary_as_text(&sql, &lcols));
                text_as_binary(&sides.join(&format!(" {kw} ")), &lcols)
            } else {
                format!("{lsql} {kw} {rsql}")
            };
            let mut used = vec![false; lscope.columns.len()];
            let mut name_counts: HashMap<String, usize> = HashMap::new();
            for c in &lcols {
                if !c.name.is_empty() {
                    *name_counts.entry(c.name.name_key()).or_insert(0) += 1;
                }
            }
            let out_scope: Vec<ScopeColumn> = lcols
                .iter()
                .map(|c| {
                    let matched_qual = lscope.columns.iter().enumerate().find_map(|(si, sc)| {
                        if !used[si]
                            && sc.qualifier.is_some()
                            && (sc.display_name.same_name(&c.name)
                                || sc.physical_name.same_name(&c.name))
                        {
                            used[si] = true;
                            sc.qualifier.clone()
                        } else {
                            None
                        }
                    });
                    let computed_sql = if !c.name.is_empty()
                        && name_counts
                            .get(&c.name.name_key())
                            .copied()
                            .unwrap_or(0)
                            == 1
                    {
                        Some(format!("__setop.{}", sqlite_ident(&c.name)))
                    } else {
                        None
                    };
                    ScopeColumn {
                        qualifier: matched_qual,
                        display_name: c.name.clone(),
                        physical_name: c.name.clone(),
                        sql_type: c.sql_type.clone(),
                        nullable: c.nullable,
                        is_identity: c.is_identity,
                        hidden: c.hidden,
                        rowguid: false,
                        computed_sql,
                    }
                })
                .collect();
            Ok((joined, lcols, None, OrderScope::from(out_scope), output_info))
        }
    }
}

fn expr_has_grouping(e: &Expr) -> bool {
    match e {
        Expr::FunctionCall { name, args, .. } => {
            let up = name.table_name().to_ascii_uppercase();
            if up == "GROUPING" || up == "GROUPING_ID" {
                return true;
            }
            args.iter().any(|a| match a {
                FunctionArg::Expr(sub) => expr_has_grouping(sub),
                FunctionArg::Star => false,
            })
        }
        Expr::BinaryOp { left, right, .. } => expr_has_grouping(left) || expr_has_grouping(right),
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::Convert { expr, .. } | Expr::Collate { expr, .. } => expr_has_grouping(expr),
        Expr::Case { operand, when_clauses, else_clause } => {
            operand.as_deref().is_some_and(expr_has_grouping)
                || when_clauses.iter().any(|(w, t)| expr_has_grouping(w) || expr_has_grouping(t))
                || else_clause.as_deref().is_some_and(expr_has_grouping)
        }
        _ => false,
    }
}

/// A grouping branch has two domains. Row predicates and aggregate inputs
/// see source values. Projection and HAVING see NULL for omitted keys.
///
/// A key that other keys compute is not read from the group: `a + 1` is NULL
/// where `a` is left out, and has its value where only `a` is a key.
#[derive(Clone)]
pub(crate) struct Grouping {
    keys: Vec<(Expr, bool)>,
    computed: Vec<bool>,
    /// Conversions of a column to its own type, which the server takes for the column.
    casts: Vec<(Expr, Expr)>,
}

fn cast_of_own_type<'a>(expr: &'a Expr, scope: &[ScopeColumn]) -> Option<&'a Expr> {
    let (Expr::Cast { expr, sql_type, is_try: false } | Expr::Convert { expr, sql_type, style: None, is_try: false }) = expr else { return None };
    let (qualifier, name) = match expr.as_ref() {
        Expr::Ident(name) | Expr::QuotedIdent(name) => (None, name),
        Expr::CompoundIdent(names) => match names.as_slice() {
            [.., qualifier, name] => (Some(qualifier), name),
            _ => return None,
        },
        _ => return None,
    };
    let column = scope.iter().find(|c| c.display_name.same_name(name)
        && qualifier.is_none_or(|q| c.qualifier.as_ref().is_some_and(|own| own.same_name(q))))?;
    (column.sql_type == *sql_type).then_some(expr.as_ref())
}

impl Grouping {
    fn new(all: &[Expr], active: &[Expr], scope: &[ScopeColumn]) -> Self {
        let casts: Vec<(Expr, Expr)> = all.iter()
            .filter_map(|key| cast_of_own_type(key, scope).map(|column| (key.clone(), column.clone()))).collect();
        let bare = |list: &[Expr]| -> Vec<Expr> {
            list.iter().map(|key| cast_of_own_type(key, scope).unwrap_or(key).clone()).collect()
        };
        let (all, active) = (bare(all), bare(active));
        Self {
            keys: all.iter().map(|key| {
                let omitted = !active.iter().any(|item| exprs_match_group(item, key));
                (key.clone(), omitted)
            }).collect(),
            computed: all.iter().enumerate().map(|(at, key)| {
                let others: Vec<&Expr> = all.iter().enumerate()
                    .filter(|(other, item)| *other != at && !exprs_match_group(item, key)).map(|(_, item)| item).collect();
                grouping::computes(&others, &mut key.clone())
            }).collect(),
            casts,
        }
    }

    /// Whether the expression is a key that this branch leaves out, or a key
    /// that it reads from the group as a whole.
    pub(crate) fn replaced(&self, expr: &Expr) -> Option<bool> {
        let expr = self.bare(expr);
        let at = self.keys.iter().position(|(key, _)| exprs_match_group(key, expr))?;
        (!self.computed[at]).then_some(self.keys[at].1)
    }

    fn bare<'a>(&'a self, expr: &'a Expr) -> &'a Expr {
        self.casts.iter().find(|(cast, _)| cast == expr).map_or(expr, |(_, column)| column)
    }

    pub(crate) fn omitted(&self, expr: &Expr) -> Option<bool> {
        let expr = self.bare(expr);
        self.keys.iter().find(|(key, _)| exprs_match_group(key, expr)).map(|(_, omitted)| *omitted)
    }
}

// Use bound source names and projection positions, never output aliases.
// An expression or a repeated direct projection cannot become a generator.
fn copied_identity(q: &QuerySpec, aliases: &[(String, TableMeta)], projection: &[ColumnMeta]) -> Option<CopiedIdentity> {
    let [source] = q.from.as_slice() else { return None };
    let TableFactor::Table { name, .. } = &source.factor else { return None };
    if !source.joins.is_empty() || name.parts.len() > 3 { return None; }
    let [(_, table)] = aliases else { return None };
    let id = table.columns.iter().find(|c| c.is_identity)?;
    let mut matches = projection.iter().enumerate().filter(|(_, c)| c.is_identity);
    let (ordinal, _) = matches.next()?;
    if matches.next().is_some() { return None; }
    Some(CopiedIdentity { ordinal, seed: id.identity_seed, increment: id.identity_increment, generated: false })
}

fn generated_identity(q: &QuerySpec, projection: &[ColumnMeta]) -> Result<Option<CopiedIdentity>, SqlError> {
    let mut items = q.projection.iter().filter_map(SelectItem::new_identity);
    let Some((ty, seed, increment, name)) = items.next() else { return Ok(None) };
    let table = q.into.as_ref().map_or("", |table| table.table_name());
    if items.next().is_some() {
        return Err(SqlError::new(8109, 16, 1, format!(
            "Attempting to add multiple identity columns to table '{table}' using the SELECT INTO statement.")));
    }
    if !ty.is_integer() && !matches!(ty, SqlType::Decimal { scale: 0, .. } | SqlType::Numeric { scale: 0, .. }) {
        return Err(SqlError::new(2749, 16, 1, format!(
            "Identity column '{}' must be of data type int, bigint, smallint, tinyint, or decimal or numeric with a scale of 0, unencrypted, and constrained to be nonnullable.",
            pockettsql_types::type_pair::shown(ty))));
    }
    if increment == 0 {
        return Err(SqlError::new(2753, 16, 2, format!("Identity column '{name}' contains invalid INCREMENT.")));
    }
    Ok(projection.iter().position(|column| column.name.same_name(name))
        .map(|ordinal| CopiedIdentity { ordinal, seed, increment, generated: true }))
}

/// The condition of HAVING for a group that has at least one row.
fn with_rows(having: Option<&Expr>) -> Expr {
    let count = Expr::FunctionCall {
        name: ObjectName::from(vec!["COUNT_BIG".into()]),
        distinct: false,
        args: vec![FunctionArg::Star],
        within_group: None,
        over: None,
        ignore_nulls: false,
    };
    let filled = Expr::BinaryOp { op: BinaryOp::Gt, left: Box::new(count), right: Box::new(Expr::Int("0".into())) };
    match having {
        Some(condition) => Expr::BinaryOp { op: BinaryOp::And, left: Box::new(filled), right: Box::new(condition.clone()) },
        None => filled,
    }
}

/// `SELECT x.*` in a subquery can name a table of a query around it.
fn with_outer_stars(q: &QuerySpec, ctx: &BindContext<'_>) -> Option<QuerySpec> {
    if ctx.outer_scope.is_empty() || !q.projection.iter().any(|item| matches!(item, SelectItem::QualifiedWildcard(_))) {
        return None;
    }
    let own = |name: &str| q.from.iter().flat_map(TableRef::relations).any(|relation| match relation {
        TableFactor::TableFunction { name: function, alias, .. } =>
            alias.as_deref().unwrap_or(function.table_name()).same_name(name),
        other => relation_name(other, false).same_name(name),
    });
    let mut found = false;
    let projection = q.projection.iter().flat_map(|item| {
        let columns = match item {
            SelectItem::QualifiedWildcard(name) if !own(name.table_name()) => outer_columns(name.table_name(), ctx),
            _ => Vec::new(),
        };
        if columns.is_empty() {
            return vec![item.clone()];
        }
        found = true;
        columns
    }).collect();
    found.then(|| QuerySpec { projection, ..q.clone() })
}

/// The columns of the nearest table with this name.
fn outer_columns(table: &str, ctx: &BindContext<'_>) -> Vec<SelectItem> {
    let named = |column: &&ScopeColumn| column.qualifier.as_deref().is_some_and(|own| own.same_name(table));
    // The nearest level comes first, as for the name of a column.
    let mut rest = ctx.outer_scope.as_slice();
    let level = ctx.outer_widths.iter().rev().find_map(|width| {
        let (level, outer) = rest.split_at((*width).min(rest.len()));
        rest = outer;
        level.iter().any(|column| named(&column)).then_some(level)
    });
    level.unwrap_or_default().iter().filter(named)
        .filter(|column| !column.hidden)
        .map(|column| SelectItem::Expr {
            expr: Expr::CompoundIdent(vec![table.to_owned(), column.display_name.clone()]),
            alias: None,
        }).collect()
}

fn lower_query_spec(
    q: &QuerySpec,
    ctx: &mut BindContext<'_>,
    outer_order_by: &[OrderByExpr],
    rank_page: bool,
) -> Result<LowerSetResult, SqlError> {
    if let Some(query) = with_outer_stars(q, ctx) {
        return lower_query_spec(&query, ctx, outer_order_by, rank_page);
    }
    if q.group_all && let Some((query, order)) = grouping::with_empty_groups(q, outer_order_by, ctx)? {
        return lower_query_spec(&query, ctx, &order, rank_page);
    }
    // A simple GROUP BY can also use GROUPING in its ORDER BY. Bind
    // this inside the grouping scope instead of the final result scope.
    let sets = q.group_by_sets.as_deref().or_else(|| {
        (!q.group_by.is_empty() && outer_order_by.iter().any(|o| expr_has_grouping(&o.expr)))
            .then(|| std::slice::from_ref(&q.group_by))
    });
    if let Some(sets) = sets.filter(|sets| !sets.is_empty()) {
        // ORDER BY reads the columns of all branches by place.
        ctx.applied = None;
        // Output aliases and ordinals refer to the projected relation.
        // All remaining sort expressions must be bound against source rows
        // inside each grouping branch (including non-projected aggregates).
        let mut order = outer_order_by.to_vec();
        let mut hidden_ob_aliases = Vec::new();
        for (oi, o) in order.iter_mut().enumerate() {
            if matches!(o.expr, Expr::Int(_)) { continue; }
            if let Expr::Ident(name) | Expr::QuotedIdent(name) = &o.expr
                && q.projection.iter().any(|p| matches!(p, SelectItem::Expr {
                    alias: Some(alias), .. } if alias.same_name(name)))
            {
                continue;
            }
            if let Some(index) = q.projection.iter().position(|p| matches!(p,
                SelectItem::Expr { expr, .. } if exprs_match_group(expr, &o.expr)))
            {
                o.expr = Expr::Int((index + 1).to_string());
            } else {
                let alias = format!("__grp_ord_{oi}");
                o.expr = Expr::Ident(alias.clone());
                hidden_ob_aliases.push((oi, alias));
            }
        }
        let mut hidden_columns = Vec::new();
        let mut union_sqls = Vec::with_capacity(sets.len());
        let mut first_cols = Vec::new();
        let mut first_scope = Vec::new();
        let mut first_info = Vec::new();
        // Clone the query once, not the entire power set for each branch.
        let mut sub_q = q.clone();
        sub_q.group_by_sets = None;
        // TOP and DISTINCT apply after concatenating all grouping branches.
        sub_q.top = None;
        sub_q.distinct = false;
        for (oi, hname) in &hidden_ob_aliases {
            sub_q.projection.push(SelectItem::Expr {
                expr: outer_order_by[*oi].expr.clone(),
                alias: Some(hname.clone()),
            });
        }
        let first_param = ctx.params.len();
        let mut first_end = first_param;
        for (idx, active_set) in sets.iter().enumerate() {
            sub_q.group_by.clone_from(active_set);
            // The total of no rows is no row, unlike without GROUP BY.
            sub_q.having = if active_set.is_empty() { Some(with_rows(q.having.as_ref())) } else { q.having.clone() };
            let outer_params = ctx.repeated_params.replace(first_param..first_end);
            let branch = lower_single_query_spec(&sub_q, ctx, &[], &q.group_by, true, false);
            ctx.repeated_params = outer_params;
            let (s_sql, s_cols, _, _s_scope, sub_info) = branch?;
            if idx == 0 {
                first_end = ctx.params.len();
            }
            let visible_len = s_cols.len().saturating_sub(hidden_ob_aliases.len());
            if idx == 0 {
                hidden_columns = s_cols[visible_len..].to_vec();
                first_cols = s_cols[..visible_len].to_vec();
                first_info = sub_info.into_iter().take(visible_len).collect();
                first_scope = first_cols
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let n = if c.name.is_empty() {
                            format!("column_{}", i + 1)
                        } else {
                            c.name.clone()
                        };
                        ScopeColumn {
                            qualifier: None,
                            display_name: n.clone(),
                            physical_name: n,
                            sql_type: c.sql_type.clone(),
                            nullable: c.nullable,
                            is_identity: c.is_identity,
                            hidden: c.hidden,
                            rowguid: false,
                            computed_sql: None,
                        }
                    })
                    .collect();
            } else {
                for (fc, sc) in first_cols.iter_mut().zip(s_cols[..visible_len].iter()) {
                    fc.nullable |= sc.nullable;
                    fc.is_identity &= sc.is_identity;
                    if matches!(fc.sql_type, SqlType::Null) && !matches!(sc.sql_type, SqlType::Null) {
                        fc.sql_type = sc.sql_type.clone();
                    }
                }
                for (fs, ss) in first_scope.iter_mut().zip(s_cols[..visible_len].iter()) {
                    fs.nullable |= ss.nullable;
                    fs.is_identity &= ss.is_identity;
                    if matches!(fs.sql_type, SqlType::Null) && !matches!(ss.sql_type, SqlType::Null) {
                        fs.sql_type = ss.sql_type.clone();
                    }
                }
            }
            union_sqls.push(s_sql);
        }
        // SQLite limits the terms of a single compound SELECT. Nest
        // bounded UNION ALL groups without changing row multiplicity.
        let union_sql = if union_sqls.len() > 256 {
            union_sqls.chunks(256)
                .map(|chunk| format!("SELECT * FROM ({})", chunk.join(" UNION ALL ")))
                .collect::<Vec<_>>().join(" UNION ALL ")
        } else {
            union_sqls.join(" UNION ALL ")
        };
        let visible_idents: Vec<String> = first_cols
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let n = if c.name.is_empty() {
                    format!("column_{}", i + 1)
                } else {
                    c.name.clone()
                };
                format!("__gs.{}", sqlite_ident(&n))
            })
            .collect();
        let mut full_scope = first_scope.clone();
        for sc in &mut full_scope {
            sc.qualifier = Some("__gs".into());
        }
        for hidden in hidden_columns {
            full_scope.push(ScopeColumn {
                qualifier: Some("__gs".into()),
                display_name: hidden.name.clone(),
                physical_name: hidden.name,
                sql_type: hidden.sql_type,
                nullable: hidden.nullable,
                is_identity: false,
                hidden: false,
                rowguid: false,
                computed_sql: None,
            });
        }
        let relation = if q.distinct {
            if !hidden_ob_aliases.is_empty() {
                return Err(SqlError::new(145, 15, 1,
                    "ORDER BY items must appear in the select list if SELECT DISTINCT is specified."));
            }
            distinct_rows(&union_sql, &first_cols)
        } else {
            union_sql
        };
        let windowed = rank_page || q.top.as_ref().is_some_and(|t| needs_rank(t, ctx));
        let top_spec = lower_top(q.top.as_ref(), ctx, &full_scope)?;
        if windowed {
            let mut rank = RankStage::new(first_cols.len());
            for (oi, o) in order.iter().enumerate() {
                let index = if let Some(h) = hidden_ob_aliases.iter().position(|(i, _)| *i == oi) {
                    rank.width += 1;
                    first_cols.len() + h
                } else {
                    projected_index(&o.expr, &first_cols)?
                        .ok_or_else(|| SqlError::internal("Unresolved grouping sort key"))?
                };
                rank.push(index, &full_scope[index].sql_type, o.asc)?;
            }
            ctx.order_by_consumed = true;
            let sql = rank.apply(relation, q.top.as_ref())?;
            return Ok((sql, first_cols, top_spec, first_scope.into(), first_info));
        }
        let projection = if !hidden_ob_aliases.is_empty() { visible_idents } else { vec!["__gs.*".into()] };
        let mut sql = format!("SELECT {} FROM ({relation}) AS __gs", projection.join(", "));
        if !order.is_empty() {
            ctx.order_by_consumed = true;
            let mut obs = Vec::new();
            for o in &order {
                let dir = if o.asc { "ASC" } else { "DESC" };
                if let Expr::Int(n) = &o.expr {
                    let ordinal = n.parse::<usize>().ok().filter(|i| (1..=first_cols.len()).contains(i))
                        .ok_or_else(|| SqlError::new(108, 16, 1, "ORDER BY position is outside the select list."))?;
                    if first_cols[ordinal - 1].sql_type == SqlType::UniqueIdentifier {
                        obs.push(format!("tsql_guid_key({}) {dir}", full_scope[ordinal - 1].sql_ref()));
                    } else if matches!(first_cols[ordinal - 1].sql_type, SqlType::VarBinary(_)) {
                        obs.push(format!("tsql_bin_key({}) {dir}", full_scope[ordinal - 1].sql_ref()));
                    } else {
                        obs.push(format!("{ordinal} {dir}"));
                    }
                } else {
                    let be = lower_expr(&o.expr, ctx, &full_scope)?.sort_key()?;
                    obs.push(format!("{} {dir}", be.ordered(crate::expr::projected_collation(&o.expr, ctx))));
                }
            }
            sql.push_str(" ORDER BY ");
            sql.push_str(&obs.join(", "));
        }
        return Ok((sql, first_cols, top_spec, first_scope.into(), first_info));
    }
    lower_single_query_spec(q, ctx, outer_order_by, &q.group_by, false, rank_page)
}

pub(crate) fn exprs_match_group(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Expr::Ident(x), Expr::Ident(y)) => x.same_name(y),
        (Expr::CompoundIdent(x), Expr::CompoundIdent(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(l, r)| l.same_name(r))
        }
        (Expr::Ident(x), Expr::CompoundIdent(y)) | (Expr::CompoundIdent(y), Expr::Ident(x)) => y
            .last()
            .map(|last| last.same_name(x))
            .unwrap_or(false),
        _ => a == b,
    }
}

fn find_mask_fn<'a>(
    aliases: &'a [(String, TableMeta)],
    qual: Option<&str>,
    col_name: &str,
) -> Option<(&'a str, &'a SqlType)> {
    if let Some(q) = qual {
        for (a, meta) in aliases {
            if a.same_name(q)
                && let Some(c) = meta.columns.iter().find(|c| c.name.same_name(col_name))
            {
                return c.masking_function.as_deref().map(|mf| (mf, &c.sql_type));
            }
        }
    } else {
        for (_, meta) in aliases {
            if let Some(c) = meta.columns.iter().find(|c| c.name.same_name(col_name))
                && let Some(mf) = c.masking_function.as_deref()
            {
                return Some((mf, &c.sql_type));
            }
        }
    }
    None
}

fn apply_ddm_if_needed(
    raw_sql: String,
    aliases: &[(String, TableMeta)],
    qual: Option<&str>,
    col_name: &str,
    ctx: &mut BindContext<'_>,
) -> String {
    if ctx.vars.has_unmask() {
        return raw_sql;
    }
    if let Some((mf, ty)) = find_mask_fn(aliases, qual, col_name) {
        let mf_idx = ctx.push_param(SqlValue::String(mf.to_string()));
        let ty_idx = ctx.push_param(SqlValue::String(ty.serialize_spec()));
        format!("tsql_mask_value({raw_sql}, ?{mf_idx}, ?{ty_idx})")
    } else {
        raw_sql
    }
}

pub fn collect_rls_predicates(
    aliases: &[(Option<String>, TableMeta)],
    scope: &[ScopeColumn],
    ctx: &mut BindContext<'_>,
) -> Result<Vec<String>, SqlError> {
    let mut conds = Vec::new();
    for (qual_opt, meta) in aliases {
        if let Some((_, key)) = ctx.skip_locked.iter().rev().find(|(name, _)| Some(name) == qual_opt.as_ref()) {
            conds.push(format!("tsql_row_free({}, {key})", meta.object_id));
        }
        if ctx.active_rls_objects.contains(&meta.object_id) {
            continue;
        }
        let policies = ctx.find_rls_cached(meta.object_id)?;
        if policies.is_empty() {
            continue;
        }
        ctx.active_rls_objects.push(meta.object_id);
        let result = (|| -> Result<(), SqlError> {
            for pol in policies {
                let parts: Vec<&str> = pol.predicate_func.split('.').collect();
                let (f_schema, f_name) = if parts.len() >= 2 {
                    (parts[parts.len() - 2], parts[parts.len() - 1])
                } else {
                    ("dbo", parts[0])
                };
                if let Some(m) = ctx.find_module_cached(f_schema, f_name, Some("IF"))?
                    && let Ok(batch) = pockettsql_parser::parse_batch(&m.definition)
                    && let Some(Stmt::CreateFunction(cf)) = batch.statements.first()
                    && let FunctionKind::InlineTable { query } = &cf.kind
                {
                    let mut subst = Arguments::default();
                    if let Some(first_param) = cf.params.first() {
                        let arg_expr = if let Some(q) = qual_opt {
                            Expr::CompoundIdent(vec![q.clone(), pol.predicate_arg_col.clone()])
                        } else {
                            Expr::Ident(pol.predicate_arg_col.clone())
                        };
                        subst = Arguments::new([&arg_expr], |column| crate::expr::table_of_column(column, scope, ctx));
                        subst.insert_argument(&first_param.name, &arg_expr, |value| Expr::Cast {
                            expr: Box::new(value),
                            sql_type: first_param.sql_type.clone(),
                            is_try: false,
                        });
                    }
                    let rewritten = subst_select(query, &subst.for_body());
                    let sub = lower_correlated_subquery(&rewritten, ctx, scope)?;
                    conds.push(format!("EXISTS ({})", sub.sql));
                } else {
                    return Err(SqlError::internal(format!("Cannot resolve active security predicate '{}'.", pol.predicate_func)));
                }
            }
            Ok(())
        })();
        ctx.active_rls_objects.pop();
        result?;
    }
    Ok(conds)
}

/// The first query of a set operation names the result. Its source column
/// still sorts when the select list gives it another name.
fn renamed_column(body: &SetExpr, name: &str) -> Option<usize> {
    match body {
        SetExpr::Query(q) => {
            if q.projection.iter().any(|item| !matches!(item, SelectItem::Expr { .. })) {
                return None;
            }
            q.projection.iter().position(|item| match item {
                SelectItem::Expr { expr: Expr::Ident(column) | Expr::QuotedIdent(column), .. } => column.same_name(name),
                SelectItem::Expr { expr: Expr::CompoundIdent(parts), .. } => parts.last().is_some_and(|c| c.same_name(name)),
                _ => false,
            })
        }
        SetExpr::SetOp { left, .. } => renamed_column(left, name),
        SetExpr::Parenthesized(inner) => renamed_column(&inner.body, name),
    }
}

/// The expression of an output column whose alias hides a source column.
fn computed_output<'a>(body: &'a SetExpr, key: &'a Expr, quoted_identifier: bool) -> Option<(&'a str, &'a Expr)> {
    let name = match key {
        Expr::Ident(name) => name,
        Expr::QuotedIdent(name) if quoted_identifier => name,
        _ => return None,
    };
    let SetExpr::Query(q) = body else { return None };
    q.projection.iter().find_map(|item| match item {
        SelectItem::Expr { expr, alias: Some(alias) } if alias.same_name(name) => {
            let source = match expr {
                Expr::Ident(column) | Expr::QuotedIdent(column) => Some(column),
                Expr::CompoundIdent(parts) => parts.last(),
                _ => None,
            };
            (!source.is_some_and(|column| column.same_name(name))).then_some((name.as_str(), expr))
        }
        _ => None,
    })
}

fn projected_index(expr: &Expr, cols: &[ColumnMeta]) -> Result<Option<usize>, SqlError> {
    match expr {
        Expr::Int(n) => n.parse::<usize>().ok().and_then(|n| n.checked_sub(1))
            .filter(|&i| i < cols.len()).map(Some)
            .ok_or_else(|| SqlError::internal("Invalid projected order key.")),
        Expr::Ident(name) | Expr::QuotedIdent(name) | Expr::String { value: name, .. } => {
            let mut found = cols.iter().enumerate().filter(|(_, c)| c.name.same_name(name));
            let first = found.next().map(|(i, _)| i);
            if found.next().is_some() {
                return Err(SqlError::new(209, 16, 1, format!("Ambiguous column name '{name}'.")));
            }
            Ok(first)
        }
        _ => Ok(None),
    }
}

// Rank the completed relation. Internal slots keep duplicate output labels
// distinct and prevent hidden ordering keys from leaking into client metadata.
struct RankStage {
    visible: usize,
    width: usize,
    /// Columns behind the keys that the query around it reads.
    passed: std::ops::Range<usize>,
    order: Vec<String>,
}

impl RankStage {
    fn new(visible: usize) -> Self {
        Self { visible, width: visible, passed: 0..0, order: Vec::new() }
    }

    fn push(&mut self, index: usize, ty: &SqlType, asc: bool) -> Result<(), SqlError> {
        crate::expr::check_sortable(ty)?;
        let key = crate::expr::BoundExpr {
            sql: format!("p{index}"), sql_type: ty.clone(), nullable: true,
        }.with_key_collation().into_order_sql();
        let dir = if asc { "ASC" } else { "DESC" };
        self.order.push(format!("{key} {dir}"));
        Ok(())
    }

    /// The rows of `input` in the order, without a number.
    fn sorted(self, input: &str, columns: &[ColumnMeta]) -> String {
        if self.order.is_empty() {
            return input.to_owned();
        }
        let source = private_cte_name("__rank_input", input);
        let slots = (0..self.width).map(|i| format!("p{i}")).collect::<Vec<_>>();
        let list = columns.iter().zip(&slots).enumerate().map(|(i, (column, slot))| {
            let name = if column.name.is_empty() { format!("column_{}", i + 1) } else { column.name.clone() };
            format!("{slot} AS {}", sqlite_ident(&name))
        }).collect::<Vec<_>>();
        format!("SELECT {} FROM (WITH {source}({}) AS ({input}) SELECT * FROM {source}) ORDER BY {}",
            list.join(", "), slots.join(", "), self.order.join(", "))
    }

    fn apply(self, input: String, top: Option<&TopClause>) -> Result<String, SqlError> {
        if top.is_some_and(|t| t.with_ties) && self.order.is_empty() {
            return Err(SqlError::new(1062, 16, 1, "The TOP N WITH TIES clause is not allowed without a corresponding ORDER BY clause."));
        }
        let slots = (0..self.width).map(|i| format!("p{i}")).collect::<Vec<_>>();
        let mut output = slots[..self.visible].to_vec();
        output.extend_from_slice(&slots[self.passed.clone()]);
        let order = if self.order.is_empty() { String::new() } else {
            format!("ORDER BY {}", self.order.join(", "))
        };
        let (func, suffix) = if top.is_some_and(|t| t.with_ties) { ("RANK", "rnk") } else { ("ROW_NUMBER", "rn") };
        output.push(format!("{func}() OVER ({order}) AS __pockettsql_top_{suffix}"));
        if top.is_some_and(|t| t.percent) {
            output.push("COUNT(*) OVER () AS __pockettsql_top_tot".into());
        }
        let source = private_cte_name("__rank_input", &input);
        Ok(format!("SELECT {} FROM (WITH {source}({}) AS ({input}) SELECT * FROM {source})",
            output.join(", "), slots.join(", ")))
    }
}

fn lower_limit_expr(kind: RowLimit, expr: &Expr, ctx: &mut BindContext<'_>, scope: &[ScopeColumn]) -> Result<String, SqlError> {
    ctx.limit_levels.push(ctx.outer_widths.len());
    let result = lower_in(Clause::Top, expr, ctx, scope);
    ctx.limit_levels.pop();
    kind.check(expr, result?)
}

fn lower_top(
    top: Option<&TopClause>,
    ctx: &mut BindContext<'_>,
    expr_scope: &[ScopeColumn],
) -> Result<Option<TopSpec>, SqlError> {
    let top_spec = if let Some(top) = top {
        let value = lower_limit_expr(top.into(), &top.expr, ctx, expr_scope)?;
        Some(if needs_rank(top, ctx) {
            TopSpec::Ranked { value, percent: top.percent, ties: top.with_ties }
        } else if matches!(&*top.expr, Expr::Int(_)) {
            TopSpec::Limit(value)
        } else {
            TopSpec::Limit(format!("tsql_top_limit({value})"))
        })
    } else {
        None
    };

    Ok(top_spec)
}

/// Collect all invalid-column (207) errors in a query in SQL Server clause order
/// (WHERE before SELECT projection). Only called on the 207 error path so valid
/// queries keep identical parameter numbering and startup expressions.
fn collect_query_207s(
    q: &QuerySpec,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
    fallback: SqlError,
) -> SqlError {
    fn walk_expr(expr: &Expr, ctx: &mut BindContext<'_>, scope: &[ScopeColumn], out: &mut Vec<SqlError>) {
        match expr {
            Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_) => {
                if let Err(e) = crate::expr::lower_expr(expr, ctx, scope)
                    && e.number == 207
                {
                    out.push(e);
                }
            }
            Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
                walk_expr(left, ctx, scope, out);
                walk_expr(right, ctx, scope, out);
            }
            Expr::Unary { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Convert { expr, .. }
            | Expr::Collate { expr, .. } => walk_expr(expr, ctx, scope, out),
            Expr::Case { operand, when_clauses, else_clause } => {
                if let Some(op) = operand {
                    walk_expr(op, ctx, scope, out);
                }
                for (w, t) in when_clauses {
                    walk_expr(w, ctx, scope, out);
                    walk_expr(t, ctx, scope, out);
                }
                if let Some(el) = else_clause {
                    walk_expr(el, ctx, scope, out);
                }
            }
            Expr::InList { expr, list, .. } => {
                walk_expr(expr, ctx, scope, out);
                for item in list {
                    walk_expr(item, ctx, scope, out);
                }
            }
            Expr::Between { expr, low, high, .. } => {
                walk_expr(expr, ctx, scope, out);
                walk_expr(low, ctx, scope, out);
                walk_expr(high, ctx, scope, out);
            }
            Expr::Like { expr, pattern, escape, .. } => {
                walk_expr(expr, ctx, scope, out);
                walk_expr(pattern, ctx, scope, out);
                if let Some(esc) = escape {
                    walk_expr(esc, ctx, scope, out);
                }
            }
            Expr::FunctionCall { args, .. } => {
                for arg in args {
                    if let FunctionArg::Expr(e) = arg {
                        walk_expr(e, ctx, scope, out);
                    }
                }
            }
            _ => {
                if let Err(e) = crate::expr::lower_expr(expr, ctx, scope)
                    && e.number == 207
                {
                    out.push(e);
                }
            }
        }
    }

    let mut errors = Vec::new();
    if let Some(w) = &q.where_clause {
        walk_expr(w, ctx, scope, &mut errors);
    }
    for item in &q.projection {
        if let SelectItem::Expr { expr, .. } = item {
            walk_expr(expr, ctx, scope, &mut errors);
        }
    }
    errors.into_iter().reduce(SqlError::followed_by).unwrap_or(fallback)
}

/// Whether only an aggregate in the select list gives the query its one row.
pub(super) fn totals(q: &QuerySpec) -> bool {
    q.group_by.is_empty() && (q.having.is_some() || q.projection.iter().any(|item|
        matches!(item, SelectItem::Expr { expr, .. } if grouping::has_aggregate(&mut expr.clone()))))
}

/// Whether the query is one total without groups, which has exactly one row.
/// An aggregate over a column of an enclosing query belongs to that one.
pub(crate) fn is_one_total(q: &QuerySpec) -> bool {
    let own = |source: &str| q.from.iter().flat_map(TableRef::relations).any(|r| relation_name(r, false).same_name(source));
    let is_own = |e: &Expr| match e {
        Expr::FunctionCall { args, .. } => match args.as_slice() {
            [FunctionArg::Star] => true,
            [FunctionArg::Expr(Expr::CompoundIdent(parts))] => matches!(parts.as_slice(), [source, _] if own(source)),
            _ => false,
        },
        _ => false,
    };
    q.group_by.is_empty() && !q.group_all && q.group_by_sets.is_none() && q.having.is_none() && q.top.is_none() && !q.distinct
        && matches!(q.projection.as_slice(), [SelectItem::Expr { expr, .. }] if grouping::is_aggregate(expr) && is_own(expr))
}

/// The select list of an APPLY, with marks around the columns that do not
/// order the rows. See [`super::unread`].
fn unread_columns(
    source: &str, q: &QuerySpec, order_by: &[OrderByExpr], list: &[String], columns: &[ColumnMeta], aggregate: bool,
) -> Vec<String> {
    let orders = |at: usize, column: &ColumnMeta| order_by.iter().any(|o| match &o.expr {
        Expr::Ident(name) | Expr::QuotedIdent(name) | Expr::String { value: name, .. } => column.name.same_name(name),
        Expr::CompoundIdent(parts) => parts.last().is_some_and(|name| column.name.same_name(name)),
        Expr::Int(_) => true,
        // Which item stands at this place is not known after a star.
        e => q.projection.len() != columns.len()
            || matches!(q.projection.get(at), Some(SelectItem::Expr { expr, .. }) if exprs_match_group(expr, e)),
    } || matches!(q.projection.get(at), Some(SelectItem::Expr { expr, .. }) if exprs_match_group(expr, &o.expr)));
    list.iter().enumerate().map(|(at, item)| {
        let Some(column) = columns.get(at).filter(|column| !orders(at, column)) else { return item.clone() };
        let name = if column.name.is_empty() { format!("column_{}", at + 1) } else { column.name.clone() };
        let named = format!(" AS {}", sqlite_ident(&name));
        match item.strip_suffix(&named) {
            Some(value) => {
                let wrapped = if aggregate {
                    super::unread::aggregate_value(source, at, value)
                } else {
                    super::unread::value(source, at, value)
                };
                format!("{wrapped}{named}")
            }
            None => item.clone(),
        }
    }).collect()
}

/// Like [`unread_columns`], for a named CTE, derived table, or inline TVF.
fn unread_named_columns(
    prefix: &str,
    exposed: &[String],
    q: &QuerySpec,
    order_by: &[OrderByExpr],
    list: &[String],
    columns: &[ColumnMeta],
    aggregate: bool,
) -> Vec<String> {
    let orders = |at: usize, column: &ColumnMeta| order_by.iter().any(|o| match &o.expr {
        Expr::Ident(name) | Expr::QuotedIdent(name) | Expr::String { value: name, .. } => column.name.same_name(name),
        Expr::CompoundIdent(parts) => parts.last().is_some_and(|name| column.name.same_name(name)),
        Expr::Int(_) => true,
        e => q.projection.len() != columns.len()
            || matches!(q.projection.get(at), Some(SelectItem::Expr { expr, .. }) if exprs_match_group(expr, e)),
    } || matches!(q.projection.get(at), Some(SelectItem::Expr { expr, .. }) if exprs_match_group(expr, &o.expr)));
    list.iter().enumerate().map(|(at, item)| {
        let Some(column) = columns.get(at).filter(|column| !orders(at, column)) else { return item.clone() };
        let name = if column.name.is_empty() { format!("column_{}", at + 1) } else { column.name.clone() };
        let named = format!(" AS {}", sqlite_ident(&name));
        match item.strip_suffix(&named) {
            Some(value) => {
                let target = exposed.get(at).map(String::as_str).unwrap_or(&name);
                let needle = format!("{prefix}.{}", sqlite_ident(target));
                format!("{}{named}", super::unread::column_value(&needle, value, aggregate))
            }
            None => item.clone(),
        }
    }).collect()
}

fn lower_single_query_spec(
    q: &QuerySpec,
    ctx: &mut BindContext<'_>,
    outer_order_by: &[OrderByExpr],
    keys: &[Expr],
    expanded: bool,
    rank_page: bool,
) -> Result<LowerSetResult, SqlError> {
    let outer = ctx.grouping.take();
    let ungrouped = ctx.ungrouped.len();
    let result = lower_group_branch(q, ctx, outer_order_by, keys, expanded, rank_page);
    ctx.ungrouped.truncate(ungrouped);
    ctx.grouping = outer;
    result
}

fn lower_group_branch(
    q: &QuerySpec,
    ctx: &mut BindContext<'_>,
    outer_order_by: &[OrderByExpr],
    keys: &[Expr],
    expanded: bool,
    rank_page: bool,
) -> Result<LowerSetResult, SqlError> {
    let unique_rows = std::mem::take(&mut ctx.unique_rows);
    let applied = ctx.applied.take().filter(|_| !q.distinct && !unique_rows && !expanded);
    let unread_cols = ctx.unread_cols.take().filter(|_| !q.distinct && !unique_rows && !expanded);
    let mut known = std::mem::take(&mut ctx.known);
    if expanded || rank_page {
        known.clear();
    }
    let numbered = known::without_unread_numbers(q, &known, outer_order_by);
    let q = numbered.as_ref().unwrap_or(q);
    let facts = known::facts(q, known, Some(outer_order_by), ctx);
    let mark = ctx.startup.enter();
    let mut from_parts = Vec::new();
    let mut scope = Vec::new();
    let aliases_start = ctx.table_aliases.len();
    let saved_relations = std::mem::take(&mut ctx.relation_semantics);

    let query_outer = ctx.outer_scope.clone();
    // A relation of FROM still needs its own names.
    let sorts = std::mem::take(&mut ctx.takes_sorted) && !expanded && !unique_rows;
    let gives_inputs = std::mem::take(&mut ctx.gives_inputs) && !expanded && !unique_rows;
    let full_unfiltered = q.from.iter().any(super::late::joins_fully) && q.where_clause.is_none();
    let late = ((sorts || gives_inputs) && !full_unfiltered).then(Vec::new);
    let outer_late = std::mem::replace(&mut ctx.late, late);
    let force = std::mem::take(&mut ctx.force_column_aliases);
    let own_facts = facts.clone();
    let outer_facts = std::mem::replace(&mut ctx.facts, facts);
    for tref in &q.from {
        let (part_sql, part_scope) = lower_table_ref(tref, ctx, &query_outer)?;
        from_parts.push(part_sql);
        scope.extend(part_scope);
    }
    ctx.facts = outer_facts;
    ctx.force_column_aliases = force;
    let late = std::mem::replace(&mut ctx.late, outer_late).unwrap_or_default();
    let block = grouping::Block { query: q, scope: &scope, quoted_identifier: ctx.vars.quoted_identifier() };
    let ungrouped = block.check(keys, expanded, outer_order_by, ctx.outer_widths.len())?;
    let local_aliases: Vec<(String, TableMeta)> = ctx.table_aliases[aliases_start..].to_vec();
    let mut alias_crypto: HashMap<String, HashMap<String, ColumnCryptoMeta>> = HashMap::new();
    if !local_aliases.is_empty() {
        let db_id = ctx
            .vars
            .cached_database_id()
            .unwrap_or_else(|| pockettsql_catalog::tde::lookup_database_id(ctx.conn, &ctx.vars.current_database()));
        for (alias_name, tmeta) in &local_aliases {
            if let Ok(cmap) = ctx.table_crypto_map_cached(db_id, tmeta.object_id)
                && !cmap.is_empty()
            {
                alias_crypto.insert(alias_name.name_key(), cmap);
            }
        }
    }
    let find_col_crypto = |qual: Option<&str>, phys_col: &str| -> Option<ColumnCryptoMeta> {
        let key = phys_col.name_key();
        if let Some(q) = qual {
            alias_crypto
                .get(&q.name_key())
                .and_then(|m| m.get(&key))
                .cloned()
        } else {
            for (aname, _) in &local_aliases {
                if let Some(cm) = alias_crypto
                    .get(&aname.name_key())
                    .and_then(|m| m.get(&key))
                {
                    return Some(cm.clone());
                }
            }
            None
        }
    };

    let saved_windows = std::mem::take(&mut ctx.window_defs);
    for nw in &q.window_defs {
        ctx.window_defs
            .insert(nw.name.name_key(), nw.spec.clone());
    }

    let mut expr_scope = scope.clone();
    expr_scope.extend(ctx.outer_scope.iter().cloned());

    let (filtered, needed) = known::filtered(q, &own_facts, &scope, ctx);
    let q = filtered.as_ref().unwrap_or(q);
    let restricted = ungrouped.is_some();
    ctx.ungrouped.extend(ungrouped);
    let saved_total = std::mem::replace(&mut ctx.one_total, q.group_by.is_empty() && keys.is_empty());
    let mut proj_sqls = Vec::new();
    let relations_end = ctx.startup.len();
    // Keep source expressions aligned with expanded wildcard columns.
    let ranked = rank_page || q.top.as_ref().is_some_and(|t| needs_rank(t, ctx));
    let mut rank_keys = (ranked || q.distinct).then(Vec::new);
    let mut out_cols = Vec::new();
    let mut projected = Vec::new();
    let mut anon_counter = 0usize;

    if expanded || !keys.is_empty() {
        ctx.grouping = Some(Grouping::new(keys, &q.group_by, &scope));
    }
    let relations: Vec<String> = q.from.iter().flat_map(TableRef::relations).map(|r| relation_name(r, false)).collect();
    let source_of = |col: &ScopeColumn| col.qualifier.as_deref()
        .and_then(|own| relations.iter().position(|name| name.same_name(own))).map_or(0, |i| i + 1);
    for item in &q.projection {
        match item {
            SelectItem::Wildcard => {
                if scope.is_empty() {
                    return Err(SqlError::new(263, 16, 1, "Must specify table to select from."));
                }
                for col in scope.iter().filter(|c| !c.hidden) {
                    ctx.check_nodes_column(col)?;
                    let ref_sql = apply_ddm_if_needed(
                        col.sql_ref(),
                        &local_aliases,
                        col.qualifier.as_deref(),
                        &col.physical_name,
                        ctx,
                    );
                    if let Some(keys) = &mut rank_keys {
                        keys.push((None, Some(col)));
                    }
                    proj_sqls.push(format!("{ref_sql} AS {}", sqlite_ident(&col.display_name)));
                    let cm = find_col_crypto(col.qualifier.as_deref(), &col.physical_name);
                    projected.push(ProjectionSemantics {
                        source: source_of(col),
                        ..ctx.column_semantics(col.qualifier.as_deref(), &col.display_name)
                    });
                    out_cols.push(ColumnMeta {
                        name: col.display_name.clone(),
                        sql_type: col.sql_type.clone(),
                        nullable: col.nullable,
                        is_identity: col.is_identity,
                        hidden: col.hidden,
                        crypto_meta: cm.map(Box::new),
                        collation: pockettsql_types::collation::other_database_collation(),
                        user_type: None,
                    });
                }
            }
            SelectItem::QualifiedWildcard(obj) => {
                let qname = obj.table_name();
                let matching: Vec<&ScopeColumn> = scope
                    .iter()
                    .filter(|c| {
                        c.qualifier
                            .as_deref()
                            .map(|cq| cq.same_name(qname))
                            .unwrap_or(false)
                    })
                    .collect();
                if matching.is_empty() {
                    return Err(SqlError::unknown_prefix(&obj.display()));
                }
                for col in matching.into_iter().filter(|c| !c.hidden) {
                    ctx.check_nodes_column(col)?;
                    let ref_sql = apply_ddm_if_needed(
                        col.sql_ref(),
                        &local_aliases,
                        col.qualifier.as_deref(),
                        &col.physical_name,
                        ctx,
                    );
                    if let Some(keys) = &mut rank_keys {
                        keys.push((None, Some(col)));
                    }
                    proj_sqls.push(format!("{ref_sql} AS {}", sqlite_ident(&col.display_name)));
                    let cm = find_col_crypto(col.qualifier.as_deref(), &col.physical_name);
                    projected.push(ProjectionSemantics {
                        source: source_of(col),
                        ..ctx.column_semantics(col.qualifier.as_deref(), &col.display_name)
                    });
                    out_cols.push(ColumnMeta {
                        name: col.display_name.clone(),
                        sql_type: col.sql_type.clone(),
                        nullable: col.nullable,
                        is_identity: col.is_identity,
                        hidden: col.hidden,
                        crypto_meta: cm.map(Box::new),
                        collation: pockettsql_types::collation::other_database_collation(),
                        user_type: None,
                    });
                }
            }
            SelectItem::Expr { expr, alias } => {
                ctx.last_subquery = ProjectionSemantics::default();
                let (value, is_identity) = match crate::expr::lower_projection(expr, ctx, &expr_scope) {
                    Ok(v) => v,
                    Err(e) if e.number == 207 => return Err(collect_query_207s(q, ctx, &expr_scope, e)),
                    Err(e) => return Err(e),
                };
                let mut be = value.with_key_collation();
                // Without a declared collation SQLite compares literal projections
                // bytewise during duplicate elimination and set membership.
                if matches!(expr, Expr::String { .. }) {
                    be.sql = format!("{} COLLATE {}", be.sql, pockettsql_types::collation::comparison_name(pockettsql_types::DEFAULT_COLLATION, &be.sql_type));
                }
                let json = json_mark(expr, &be.sql_type, false, ctx, &expr_scope);
                let info = if be.sql_type.is_string() {
                    if matches!(expr, Expr::Subquery(_)) { ctx.last_subquery } else { crate::expr::text_semantics(expr, ctx) }
                } else {
                    ProjectionSemantics::default()
                };
                let named = match expr {
                    Expr::Ident(id) => Some((None, id)),
                    Expr::CompoundIdent(parts) if parts.len() > 1 =>
                        Some((Some(&parts[parts.len() - 2]), &parts[parts.len() - 1])),
                    _ => None,
                };
                let source = named.and_then(|(qualifier, name)| scope.iter().find(|c| {
                    c.answers_to(name)
                        && qualifier.is_none_or(|q| c.qualifier.as_deref().is_some_and(|own| own.same_name(q)))
                })).map_or(0, source_of);
                projected.push(ProjectionSemantics { json, source, user_type: crate::expr::user_type(expr, ctx), ..info });
                let cm = match expr {
                    Expr::Ident(id) => {
                        be.sql = apply_ddm_if_needed(be.sql, &local_aliases, None, id, ctx);
                        find_col_crypto(None, id)
                    }
                    Expr::CompoundIdent(parts) if !parts.is_empty() => {
                        let cname = parts[parts.len() - 1].as_str();
                        let q = if parts.len() >= 2 {
                            Some(parts[parts.len() - 2].as_str())
                        } else {
                            None
                        };
                        be.sql = apply_ddm_if_needed(be.sql, &local_aliases, q, cname, ctx);
                        find_col_crypto(q, cname)
                    }
                    _ => None,
                };
                let col_name = if let Some(a) = alias {
                    a.clone()
                } else if let Some(column) = pseudocolumn(expr, &expr_scope) {
                    column.display_name.clone()
                } else {
                    let mut named = expr;
                    while let Expr::Unary { op: pockettsql_parser::UnaryOp::Plus, expr } = named {
                        named = expr;
                    }
                    match named {
                        Expr::Ident(id) if ["CURRENT_TIMESTAMP", "CURRENT_USER", "SESSION_USER", "SYSTEM_USER", "USER", "CURRENT_DATE"]
                            .iter().any(|f| id.same_name(f)) => String::new(),
                        Expr::Ident(id) => id.clone(),
                        Expr::QuotedIdent(id) if ctx.vars.quoted_identifier() => id.clone(),
                        Expr::CompoundIdent(parts) if !crate::expr::is_property(&be.sql) => {
                            parts.last().cloned().unwrap_or_default()
                        }
                        _ => {
                            anon_counter += 1;
                            if !ctx.force_column_aliases {
                                String::new()
                            } else {
                                format!("column_{anon_counter}")
                            }
                        }
                    }
                };
                if (expanded || q.having.is_some()) && q.group_by.is_empty() && proj_sqls.is_empty() {
                    // SQLite only creates an implicit grand total if the
                    // projection contains an aggregate, including on empty input.
                    be.sql = format!("CASE WHEN COUNT(*) IS NOT NULL THEN {} END", be.sql);
                }
                if let Some(keys) = &mut rank_keys {
                    keys.push((Some(expr), None));
                }
                if col_name.is_empty() {
                    let sql_alias = format!("column_{}", out_cols.len() + 1);
                    proj_sqls.push(format!("{} AS {}", be.sql, sqlite_ident(&sql_alias)));
                } else {
                    proj_sqls.push(format!("{} AS {}", be.sql, sqlite_ident(&col_name)));
                }
                out_cols.push(ColumnMeta {
                    name: col_name,
                    sql_type: be.sql_type,
                    nullable: be.nullable,
                    is_identity,
                    hidden: named_columns(expr, &expr_scope).any(|c| c.hidden),
                    crypto_meta: cm.map(Box::new),
                    collation: pockettsql_types::collation::other_database_collation(),
                    user_type: None,
                });
            }
        }
    }

    let subqueries = ctx.startup.split(relations_end);
    let select_list = proj_sqls.clone();
    let mut stage = None;
    let same_bytes = !(q.distinct && has_binary(&out_cols));
    if let Some(keys) = rank_keys.filter(|_| ranked || !same_bytes) {
        let mut rank = RankStage::new(out_cols.len());
        for o in outer_order_by {
            let index = projected_index(&o.expr, &out_cols)?.or_else(|| {
                keys.iter().position(|(expr, col)| {
                    expr.is_some_and(|e| exprs_match_group(e, &o.expr)) ||
                    col.is_some_and(|c| matches!(&o.expr, Expr::CompoundIdent(parts)
                        if parts.len() == 2 && c.display_name.same_name(&parts[1])
                            && c.qualifier.as_ref().is_some_and(|q| q.same_name(&parts[0]))))
                })
            });
            if let Some(i) = index {
                rank.push(i, &out_cols[i].sql_type, o.asc)?;
            } else {
                if q.distinct {
                    return Err(SqlError::new(145, 15, 1,
                        "ORDER BY items must appear in the select list if SELECT DISTINCT is specified."));
                }
                let key = lower_expr(&o.expr, ctx, &expr_scope)?;
                rank.push(rank.width, &key.sql_type, o.asc)?;
                rank.width += 1;
                proj_sqls.push(key.sql);
            }
        }
        stage = Some(rank);
    }
    let output_group = ctx.grouping.take();
    let ungrouped = if restricted { ctx.ungrouped.pop() } else { None };
    if q.into.is_some() {
        let copied = copied_identity(q, &local_aliases, &out_cols);
        ctx.copied_identity = match generated_identity(q, &out_cols)? {
            Some(identity) => {
                if let Some(copied) = copied {
                    return Err(SqlError::new(8108, 16, 1, format!(
                        "Cannot add identity column, using the SELECT INTO statement, to table '{}', which already has column '{}' that inherits the identity property.",
                        q.into.as_ref().map_or("", |name| name.table_name()), out_cols[copied.ordinal].name)));
                }
                Some(identity)
            }
            None => copied,
        };
    }

    let top_spec = lower_top(q.top.as_ref(), ctx, &expr_scope)?;

    // A subquery can have other tables with the names that the expression uses.
    for sql in proj_sqls.iter_mut().filter(|sql| !late.is_empty() && !sql.contains("SELECT")) {
        for (read, value) in &late {
            *sql = sql.replace(read, value);
        }
    }
    let computed_late = if (sorts || gives_inputs) && proj_sqls[..out_cols.len()].iter().any(|sql| sql.contains("tsql_")) {
        super::late::split(q, outer_order_by, &out_cols, &super::late::Place {
            scope: &scope,
            outer: &query_outer,
            known: &ctx.plain_inputs,
            as_inputs: gives_inputs,
            packed: gives_inputs && applied.is_some(),
        }, &mut proj_sqls).map(|mut found| {
            if let Some(stage) = &mut stage {
                stage.passed = stage.width..stage.width + found.width;
                stage.width += found.width;
            }
            if let Some(source) = applied.as_ref().filter(|_| !gives_inputs) {
                found.mark(source, &out_cols);
            } else if let Some((prefix, exposed)) = unread_cols.as_ref().filter(|_| !gives_inputs) {
                found.mark_named(prefix, exposed, &out_cols);
            }
            found
        })
    } else {
        None
    };

    let mut sql = String::from("SELECT ");
    if q.distinct || unique_rows {
        let errors = out_cols.iter()
            .filter(|c| !c.sql_type.is_comparable()).map(|c| SqlError::new(421, 16, 1, format!(
            "The {} data type cannot be selected as DISTINCT because it is not comparable.", c.sql_type.sql_server_name())));
        if let Some(error) = errors.reduce(SqlError::followed_by) { return Err(error); }
    }
    if q.distinct && same_bytes {
        sql.push_str("DISTINCT ");
    }
    match (applied, unread_cols.filter(|_| !gives_inputs)) {
        (Some(source), _) => sql.push_str(&unread_columns(&source, q, outer_order_by, &proj_sqls, &out_cols, totals(q)).join(", ")),
        (None, Some((prefix, exposed))) => sql.push_str(&unread_named_columns(&prefix, &exposed, q, outer_order_by, &proj_sqls, &out_cols, totals(q)).join(", ")),
        (None, None) => sql.push_str(&proj_sqls.join(", ")),
    }

    if !from_parts.is_empty() {
        sql.push_str(" FROM ");
        sql.push_str(&from_parts.join(", "));
    }

    let rls_aliases: Vec<(Option<String>, TableMeta)> = local_aliases
        .iter()
        .map(|(q, m)| (Some(q.clone()), m.clone()))
        .collect();
    let rls_conds = collect_rls_predicates(&rls_aliases, &expr_scope, ctx)?;
    let mut where_parts = Vec::new();
    if let Some(w) = &q.where_clause {
        let bw = match lower_in(Clause::Where, w, ctx, &expr_scope) {
            Ok(b) => b,
            Err(e) if e.number == 207 => return Err(collect_query_207s(q, ctx, &expr_scope, e)),
            Err(e) => return Err(e),
        };
        where_parts.push(bw.sql);
        if let Some(latest) = super::latest::of_groups(q, &scope).filter(|_| ctx.running.is_none()) {
            let key = lower_in(Clause::Where, &latest.key, ctx, &expr_scope)?.sql;
            let value = lower_in(Clause::Where, &latest.value, ctx, &expr_scope)?.sql;
            let groups = lower_select_with_ctx(&latest.groups, ctx)?.sql;
            where_parts.push(format!("({key}, {value}) IN ({groups})"));
        }
    }
    where_parts.extend(rls_conds);
    if !where_parts.is_empty() {
        sql.push_str(&format!(" WHERE {}", where_parts.join(" AND ")));
    }

    let filter = where_parts.join(" AND ");
    let mut groups = String::new();
    if !q.group_by.is_empty() {
        let mut gs = Vec::new();
        let determined = if expanded { Vec::new() } else { group_keys::determined(q, &local_aliases, &scope, &needed, ctx.conn) };
        for (at, g) in q.group_by.iter().enumerate() {
            let first = ctx.params.len();
            let key = lower_in(Clause::GroupBy, g, ctx, &expr_scope)?.group_key("GROUP BY")?.sql;
            if determined.get(at) == Some(&true) {
                ctx.drop_params(first);
            } else {
                gs.push(key);
            }
        }
        groups = gs.join(", ");
        sql.push_str(&format!(" GROUP BY {groups}"));
    }

    ctx.grouping = output_group;
    if let Some(h) = &q.having {
        ctx.ungrouped.extend(ungrouped.map(grouping::Ungrouped::in_having));
        let bh = lower_in(Clause::Having, h, ctx, &expr_scope)?;
        sql.push_str(&format!(" HAVING {}", bh.sql));
        groups.push_str(" HAVING ");
        groups.push_str(&bh.sql);
    }
    ctx.end_level(mark, &super::startup::Level {
        query: q, tables: &local_aliases, scope: &expr_scope, from: &from_parts, filter: &filter, projection: &select_list, groups: &groups,
        more: outer_order_by.iter().any(|o| !matches!(o.expr, Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_) | Expr::Int(_))),
    }, subqueries)?;

    if !same_bytes {
        sql = distinct_rows(&sql, &out_cols);
    }
    if let Some(rank) = stage {
        sql = if ranked { rank.apply(sql, q.top.as_ref())? } else { rank.sorted(&sql, &out_cols) };
        ctx.order_by_consumed = true;
    }

    ctx.computed_late = computed_late;

    // Scope for ORDER BY includes output aliases too
    let mut order_scope = scope;
    for col in &out_cols {
        if !col.name.is_empty()
            && !order_scope
                .iter()
                .any(|c| c.display_name.same_name(&col.name))
        {
            order_scope.push(ScopeColumn {
                qualifier: None,
                display_name: col.name.clone(),
                physical_name: col.name.clone(),
                sql_type: col.sql_type.clone(),
                nullable: col.nullable,
                is_identity: col.is_identity,
                hidden: col.hidden,
                rowguid: false,
                computed_sql: None,
            });
        }
    }

    let relations = std::mem::replace(&mut ctx.relation_semantics, saved_relations);
    ctx.window_defs = saved_windows;
    ctx.one_total = saved_total;
    ctx.table_aliases.truncate(aliases_start);
    let order = OrderScope { columns: order_scope, relations, aliases: local_aliases };
    Ok((sql, out_cols, top_spec, order, projected))
}

/// The name of a relation. AUTO mode shows a table as FROM has it, and a
/// column refers to its last part.
pub(super) fn relation_name(relation: &TableFactor, shown: bool) -> String {
    match relation {
        // OPENJSON and the like are no tables here. A user function has a schema.
        TableFactor::TableFunction { name, .. } if name.parts.len() == 1 => String::new(),
        TableFactor::Table { name, alias, .. } | TableFactor::TableFunction { name, alias, .. } =>
            alias.clone().unwrap_or_else(|| if shown { name.display() } else { name.table_name().to_owned() }),
        TableFactor::Derived { alias, .. } | TableFactor::Values { alias, .. } | TableFactor::XmlNodes { alias, .. } => alias.clone(),
        TableFactor::Pivot { alias, .. } | TableFactor::Unpivot { alias, .. } => alias.clone().unwrap_or_default(),
        TableFactor::Nested(_) => String::new(),
    }
}

/// AUTO mode needs a table to name its objects.
fn has_named_relation(body: &SetExpr) -> bool {
    !matches!(body, SetExpr::Query(q)
        if q.from.iter().flat_map(TableRef::relations).all(|r| relation_name(r, false).is_empty()))
}

/// Where AUTO mode finds a column of a query.
enum Origin {
    /// The name of the table, and the way to it through the table expressions.
    Table(String, Vec<usize>),
    /// A calculated column, also one of a recursive table expression.
    Nowhere,
    Unknown,
}

/// The table inside a table expression that has the column `wanted`.
fn origin_in(query: &SelectStmt, columns: &[String], outer: &[&Cte], wanted: &str, mut way: Vec<usize>) -> Origin {
    let SetExpr::Query(body) = &query.body else { return Origin::Nowhere };
    let ctes: Vec<&Cte> = query.ctes.iter().chain(outer.iter().copied()).collect();
    let last = |expr: &Expr| match expr {
        Expr::Ident(name) | Expr::QuotedIdent(name) => Some((None, name.clone())),
        Expr::CompoundIdent(parts) => {
            let (name, table) = parts.split_last()?;
            Some((table.last().cloned(), name.clone()))
        }
        _ => None,
    };
    let at = columns.iter().position(|name| name.same_name(wanted));
    let item = body.projection.iter().enumerate().find_map(|(i, item)| match item {
        SelectItem::Expr { expr, alias } => {
            let source = last(expr);
            let named = at.map_or_else(
                || alias.as_ref().or(source.as_ref().map(|(_, name)| name)).is_some_and(|name| name.same_name(wanted)),
                |at| at == i);
            named.then_some(source)
        }
        _ => None,
    });
    let (qualifier, name) = match item {
        Some(Some(source)) => source,
        Some(None) => return Origin::Nowhere,
        None if at.is_none() => (None, wanted.to_owned()),
        None => return Origin::Unknown,
    };
    let relations: Vec<&TableFactor> = body.from.iter().flat_map(TableRef::relations).collect();
    let relation = match &qualifier {
        Some(table) => relations.iter().position(|r| relation_name(r, false).same_name(table)),
        None if relations.len() == 1 => Some(0),
        None => None,
    };
    let Some(at) = relation else { return Origin::Unknown };
    way.push(at);
    match relations[at] {
        TableFactor::Derived { query, columns, .. } => origin_in(query, columns, &ctes, &name, way),
        relation => origin_of(relation, &ctes, &name, way),
    }
}

/// AUTO mode looks through a table expression, but not through a derived table.
fn origin_of(relation: &TableFactor, ctes: &[&Cte], column: &str, way: Vec<usize>) -> Origin {
    if let TableFactor::Table { name, .. } = relation
        && name.parts.len() == 1
        && let Some(at) = ctes.iter().position(|cte| cte.name.same_name(name.table_name()))
    {
        let cte = ctes[at];
        // The names after this one are not its own, but a recursive one is.
        let others: Vec<&Cte> = ctes.iter().copied().filter(|other| !other.name.same_name(&cte.name)).collect();
        return origin_in(&cte.query, &cte.columns, &others, column, way);
    }
    Origin::Table(relation_name(relation, true), way)
}

/// The table of every column in AUTO mode. An expression belongs to the
/// column before it, or to the first column of a table. The number is the same
/// for the columns of one table.
pub fn auto_tables(sel: &SelectStmt, columns: &[ProjectionSemantics], shown: &[ColumnMeta], outer: &[Cte]) -> Vec<(String, usize)> {
    let mut body = &sel.body;
    while let SetExpr::SetOp { left, .. } = body {
        body = left;
    }
    let (relations, items): (Vec<&TableFactor>, &[SelectItem]) = match body {
        SetExpr::Query(q) => (q.from.iter().flat_map(TableRef::relations).collect(), &q.projection),
        _ => Default::default(),
    };
    let names: Vec<String> = relations.iter().map(|r| crate::subst::written_name(&relation_name(r, true)).to_owned()).collect();
    let ctes: Vec<&Cte> = sel.ctes.iter().chain(outer.iter().rev()).collect();
    let tables: Vec<Option<(String, Vec<usize>)>> = columns.iter().enumerate().map(|(i, column)| {
        let at = column.source.checked_sub(1)?;
        let read = match items.get(i) {
            Some(SelectItem::Expr { expr, .. }) if items.len() == columns.len() => match expr {
                Expr::Ident(name) | Expr::QuotedIdent(name) => Some(name.as_str()),
                Expr::CompoundIdent(parts) => parts.last().map(String::as_str),
                _ => None,
            },
            _ => shown.get(i).map(|column| column.name.as_str()),
        };
        let origin = match (relations.get(at), read) {
            // A table expression without an alias keeps its own name.
            (Some(relation @ TableFactor::Table { alias: Some(_), .. }), Some(name)) if !ctes.is_empty() =>
                origin_of(relation, &ctes, name, vec![at]),
            _ => Origin::Unknown,
        };
        match origin {
            Origin::Table(name, way) => Some((name, way)),
            Origin::Nowhere => None,
            Origin::Unknown => names.get(at).map(|name| (name.clone(), vec![at])),
        }
    }).collect();
    let mut current = tables.iter().flatten().next()
        .cloned().or_else(|| names.iter().position(|name| !name.is_empty()).map(|at| (names[at].clone(), vec![at])))
        .unwrap_or_else(|| ("row".into(), Vec::new()));
    let mut ways: Vec<Vec<usize>> = Vec::new();
    tables.into_iter().map(|table| {
        if let Some(table) = table {
            current = table;
        }
        let place = ways.iter().position(|way| *way == current.1).unwrap_or_else(|| {
            ways.push(current.1.clone());
            ways.len() - 1
        });
        (current.0.clone(), place)
    }).collect()
}

pub fn for_xml_spec(
    sel: &SelectStmt,
    fx: &ForXmlSpec,
    columns: &[pockettsql_types::ColumnMeta],
    semantics: &[ProjectionSemantics],
    outer: &[Cte],
) -> Result<pockettsql_catalog::for_xml::Spec, SqlError> {
    use pockettsql_catalog::for_xml::{Column, Mode, Spec};
    if columns.iter().any(|column| matches!(column.sql_type, SqlType::Geometry | SqlType::Geography)) {
        return Err(SqlError::new(6865, 16, 1,
            "FOR XML does not support CLR types - cast CLR types explicitly into one of the supported types in FOR XML queries."));
    }
    let mode = match &fx.mode {
        ForXmlMode::Raw(tag) => Mode::Raw(tag.clone().unwrap_or_else(|| "row".into())),
        ForXmlMode::Path(tag) => Mode::Path(tag.clone().unwrap_or_else(|| "row".into())),
        ForXmlMode::Explicit => Mode::Explicit,
        ForXmlMode::Auto => {
            if !has_named_relation(&sel.body) {
                return Err(SqlError::new(6800, 16, 1, "FOR XML AUTO requires at least one table for generating XML tags. Use FOR XML RAW or add a FROM clause with a table name."));
            }
            Mode::Auto
        }
    };
    let tables = if mode == Mode::Auto { auto_tables(sel, semantics, columns, outer) } else { vec![Default::default(); columns.len()] };
    Ok(Spec {
        mode,
        root: fx.root.clone(),
        elements: fx.elements,
        xsinil: fx.elements_xsinil,
        base64: fx.binary_base64,
        namespaces: sel.xml_namespaces.clone(),
        columns: columns.iter().zip(tables).map(|(column, (table, place))| Column {
            name: column.name.clone(),
            table,
            place,
            xml: column.sql_type == SqlType::Xml,
            binary: column.sql_type.is_binary(),
        }).collect(),
    })
}

pub(crate) fn lower_for_xml_scalar(
    sq: &SelectStmt,
    fx: &ForXmlSpec,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<crate::expr::BoundExpr, SqlError> {
    let mut inner = sq.clone();
    inner.for_xml = None;
    let sub = lower_correlated_subquery(&inner, ctx, outer_scope)?;
    let spec = for_xml_spec(sq, fx, &sub.columns, &sub.projection_semantics, &ctx.table_expressions)?;
    pockettsql_catalog::for_xml::validate(&spec)?;
    let spec = ctx.push_param(SqlValue::String(spec.encode()?));
    // Column names may repeat or be empty, so address them by position.
    let names: Vec<String> = (1..=sub.columns.len()).map(|i| format!("c{i}")).collect();
    let cells: Vec<String> = sub.columns.iter().zip(&names).map(|(column, name)| {
        if column.sql_type.is_binary() {
            format!("tsql_base64_encode({name})")
        } else {
            serialized_cell(&column.sql_type, name, false)
        }
    }).collect();
    let sql = format!(
        "(WITH __fx({}) AS ({}) SELECT tsql_for_xml(?{spec}, json_group_array(json_array({}))) FROM __fx)",
        names.join(", "), sub.sql, cells.join(", "));
    Ok(crate::expr::BoundExpr {
        sql,
        sql_type: if fx.type_directive { SqlType::Xml } else { SqlType::NVarChar(None) },
        nullable: true,
    })
}

// FOR XML and FOR JSON render dates, floats and money in their own style.
fn serialized_cell(ty: &SqlType, cell: &str, json: bool) -> String {
    if *ty == SqlType::SqlVariant {
        format!("tsql_variant_cell({cell}, {})", u8::from(json))
    } else if *ty == SqlType::HierarchyId {
        format!("tsql_hid_to_string({cell})")
    } else if ty.is_datetime() || matches!(ty, SqlType::Float | SqlType::Real | SqlType::Money | SqlType::SmallMoney) {
        format!("tsql_convert('NVARCHAR(MAX)', {cell}, 0, 0, '^{}')", ty.serialize_spec())
    } else {
        format!("tsql_display_cell({cell})")
    }
}

pub(crate) fn lower_for_json_scalar(
    sq: &SelectStmt,
    fj: &ForJsonSpec,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<crate::expr::BoundExpr, SqlError> {
    let sub = lower_correlated_subquery(sq, ctx, outer_scope)?;
    let json_flags = &sub.projection_semantics;
    let tables = if fj.auto_mode { auto_tables(sq, json_flags, &sub.columns, &ctx.table_expressions) } else { Vec::new() };
    let json_esc = |s: &str| {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    };
    let opt_str = |o: Option<&str>| match o {
        Some(s) => json_esc(s),
        None => "null".into(),
    };
    let cols_json: Vec<String> = sub
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let kind = if c.sql_type == SqlType::SqlVariant || json_flags.get(i).is_some_and(|info| info.json.applies_to(&c.sql_type)) {
                "json"
            } else {
                match &c.sql_type {
                    SqlType::Bit => "bit",
                    SqlType::UniqueIdentifier => "guid",
                    SqlType::VarBinary(_) | SqlType::Binary(_) | SqlType::RowVersion | SqlType::Image => "binary",
                    SqlType::Money | SqlType::SmallMoney | SqlType::Float | SqlType::Real => "number",
                    SqlType::Decimal { .. } | SqlType::Numeric { .. } => "decimal",
                    _ => "other",
                }
            };
            format!("{{\"name\":{},\"kind\":\"{kind}\",\"table\":{},\"place\":{}}}", json_esc(&c.name),
                opt_str(tables.get(i).map(|(name, _)| name.as_str())), tables.get(i).map_or(0, |(_, place)| *place))
        })
        .collect();
    let arr_args: Vec<String> = sub
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let cname = if c.name.is_empty() {
                format!("column_{}", i + 1)
            } else {
                c.name.clone()
            };
            let col = sqlite_ident(&cname);
            match c.sql_type {
                SqlType::VarBinary(_) | SqlType::Binary(_) | SqlType::RowVersion | SqlType::Image =>
                    format!("tsql_base64_encode(__fj.{col})"),
                _ => serialized_cell(&c.sql_type, &format!("__fj.{col}"), true),
            }
        })
        .collect();
    let chunked = arr_args.len() > 80;
    let row_expr = if !chunked {
        format!("json_array({})", arr_args.join(", "))
    } else {
        let chunk_exprs: Vec<String> = arr_args
            .chunks(80)
            .map(|ch| format!("json_array({})", ch.join(", ")))
            .collect();
        format!("json_array({})", chunk_exprs.join(", "))
    };
    let spec_json = format!(
        "{{\"auto_mode\":{},\"include_null_values\":{},\"without_array_wrapper\":{},\"root\":{},\"chunked\":{},\"cols\":[{}]}}",
        fj.auto_mode,
        fj.include_null_values,
        fj.without_array_wrapper,
        opt_str(fj.root.as_deref()),
        chunked,
        cols_json.join(",")
    );
    let spec_idx = ctx.push_param(SqlValue::String(spec_json));
    let sql = format!(
        "tsql_for_json(?{spec_idx}, COALESCE((SELECT json_group_array({row_expr}) FROM ({}) AS __fj), '[]'))",
        sub.sql
    );
    Ok(crate::expr::BoundExpr {
        sql,
        sql_type: SqlType::NVarChar(None),
        nullable: true,
    })
}
