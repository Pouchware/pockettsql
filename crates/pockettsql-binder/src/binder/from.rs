use pockettsql_types::type_pair;
use pockettsql_types::collation::Name;
use pockettsql_parser::{ProcParam, SystemTimeClause, TableFuncCol, TableSample};
use super::*;
use super::select::{relation_names, validate_relation_names};
use crate::expr::is_unicode;

// Outer joins synthesize NULLs even for NOT NULL base columns. Widen
// the result scope only, preserving catalog declarations and other aliases.
fn extend_join_scope(left: &mut Vec<ScopeColumn>, mut right: Vec<ScopeColumn>, join: &JoinType) {
    if matches!(join, JoinType::Right | JoinType::Full) {
        for col in left.iter_mut() {
            col.nullable = true;
        }
    }
    if matches!(join, JoinType::Left | JoinType::Full | JoinType::OuterApply) {
        for col in &mut right {
            col.nullable = true;
        }
    }
    left.extend(right);
}

/// initial_outer_scope already contains all enclosing query levels.
/// Only APPLY exposes sibling columns to the right-hand table expression.
/// ON can see both local operands and the enclosing levels.
pub(super) fn lower_table_ref(
    tref: &TableRef,
    ctx: &mut BindContext<'_>,
    initial_outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    let (mut sql, mut scope) = lower_table_factor(&tref.factor, ctx, initial_outer_scope)?;

    for j in &tref.joins {
        if matches!(j.join_type, JoinType::CrossApply | JoinType::OuterApply) {
            let join_kw = if matches!(j.join_type, JoinType::OuterApply) {
                "LEFT JOIN"
            } else {
                "JOIN"
            };
            let mut combined_outer = scope.clone();
            combined_outer.extend(initial_outer_scope.iter().cloned());
            match &j.right {
                TableFactor::Derived {
                    query,
                    alias,
                    columns,
                } => {
                    let (rsql, rscope) =
                        lower_apply_derived(query, alias, columns, ctx, &combined_outer)?;
                    extend_join_scope(&mut scope, rscope, &j.join_type);
                    sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                    continue;
                }
                TableFactor::Values {
                    rows,
                    alias,
                    columns,
                } => {
                    let (rsql, rscope) =
                        lower_apply_values(rows, alias, columns, ctx, &combined_outer)?;
                    extend_join_scope(&mut scope, rscope, &j.join_type);
                    sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                    continue;
                }
                TableFactor::TableFunction { name, args, alias, .. } => {
                    let fn_upper = name.table_name().to_ascii_uppercase();
                    let system = name.schema_name().is_some_and(|s| s.eq_ignore_ascii_case("sys"));
                    if system
                        && let Some((inner_sql, cols)) =
                            super::management_functions::lower(&fn_upper, args, ctx, &combined_outer)?
                    {
                        let qual = alias.clone().unwrap_or_else(|| name.table_name().to_string());
                        let (rsql, rscope) = wrap_inner_subquery_apply(&inner_sql, &cols, &qual, ctx);
                        extend_join_scope(&mut scope, rscope, &j.join_type);
                        sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                        continue;
                    }
                    if !is_value_rowset(&fn_upper)
                        && !fn_upper.starts_with("CHANGETABLE")
                        && !fn_upper.starts_with("FN_CDC_")
                        && fn_upper != "OPENXML"
                        && fn_upper != "FN_LISTEXTENDEDPROPERTY"
                        && fn_upper != "DM_DB_INDEX_PHYSICAL_STATS"
                    {
                        let tbl = name.table_name();
                        let tvf_opt = ctx.load_module(name, "IF")?;
                        if let Some(m) = tvf_opt
                            && let Stmt::CreateFunction(cf) = &m.definition
                            && let FunctionKind::InlineTable { query } = &cf.kind
                        {
                            ctx.has_volatile_sysvar |= m.foreign;
                            let subst = inline_arguments(name, &cf.params, args, ctx, &combined_outer)?;
                            let rewritten = subst_select(query, &subst);
                            let qual = alias.clone().unwrap_or_else(|| tbl.to_string());
                            let (rsql, rscope) =
                                lower_apply_derived(&rewritten, &qual, &[], ctx, &combined_outer)?;
                            extend_join_scope(&mut scope, rscope, &j.join_type);
                            sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                            continue;
                        }
                        let mstv_opt = ctx.load_module(name, "TF")?;
                        if let Some(m) = mstv_opt
                            && let Stmt::CreateFunction(cf) = &m.definition
                            && matches!(cf.kind, FunctionKind::MultiStatementTable { .. })
                        {
                            let qual = alias.clone().unwrap_or_else(|| tbl.to_string());
                            m.require_local(name)?;
                            let (rsql, rscope) = lower_mstvf_table_factor(
                                name,
                                &m.meta,
                                cf,
                                args,
                                &qual,
                                ctx,
                                &combined_outer,
                            )?;
                            extend_join_scope(&mut scope, rscope, &j.join_type);
                            sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                            continue;
                        }
                    } else if matches!(
                        fn_upper.as_str(),
                        "FN_LISTEXTENDEDPROPERTY"
                            | "FN_HELPCOLLATIONS"
                            | "FN_MAPPED_SYSTEM_ERROR_LIST"
                    ) {
                        let qual = alias
                            .clone()
                            .unwrap_or_else(|| name.table_name().to_string());
                        let (inner_sql, cols) = lower_builtin_catalog_tvf(
                            &fn_upper,
                            args,
                            ctx,
                            &combined_outer,
                        )?
                        .unwrap();
                        let (rsql, rscope) = wrap_inner_subquery_apply(
                            &inner_sql,
                            &cols,
                            &qual,
                            ctx,
                        );
                        extend_join_scope(&mut scope, rscope, &j.join_type);
                        sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                        continue;
                    }
                }
                _ => {}
            }
            // Built-in rowsets such as OPENJSON use the generic lowering
            // path but retain the same lateral visibility as derived APPLY.
            let (rsql, rscope) = lower_table_factor(&j.right, ctx, &combined_outer)?;
            extend_join_scope(&mut scope, rscope, &j.join_type);
            sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
            continue;
        }
        let join_kw = match j.join_type {
            JoinType::Inner => "INNER JOIN",
            JoinType::Left => "LEFT JOIN",
            JoinType::Right => "RIGHT JOIN",
            JoinType::Full => "FULL OUTER JOIN",
            JoinType::Cross => "CROSS JOIN",
            JoinType::CrossApply | JoinType::OuterApply => unreachable!("APPLY lowered above"),
        };
        let (rsql, rscope) = lower_table_factor(&j.right, ctx, initial_outer_scope)?;
        extend_join_scope(&mut scope, rscope, &j.join_type);
        sql.push_str(&format!(" {join_kw} {rsql}"));
        if let Some(on) = &j.on {
            let local_len = scope.len();
            scope.extend_from_slice(initial_outer_scope);
            let bon = lower_in(Clause::On, on, ctx, &scope)?;
            scope.truncate(local_len);
            sql.push_str(&format!(" ON {}", bon.sql));
        }
    }

    Ok((sql, scope))
}

pub(super) type TvfColSpec = (String, SqlType, bool);

fn lower_apply_derived(
    query: &SelectStmt,
    alias: &str,
    columns: &[String],
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    if let Some(fx) = &query.for_xml {
        let bx = lower_for_xml_scalar(query, fx, ctx, outer_scope)?;
        let cname = columns
            .first()
            .cloned()
            .unwrap_or_else(|| "XML_F52E2B61-18A1-11d1-B105-00805F49916B".into());
        let inner_sql = format!("SELECT ({}) AS {}", bx.sql, sqlite_ident(&cname));
        return Ok(wrap_inner_subquery_apply(
            &inner_sql,
            &[(cname, SqlType::NVarChar(None), true)],
            alias,
            ctx,
        ));
    }
    if let Some(fj) = &query.for_json {
        let bx = lower_for_json_scalar(query, fj, ctx, outer_scope)?;
        let cname = columns
            .first()
            .cloned()
            .unwrap_or_else(|| "JSON_F52E2B61-18A1-11d1-B105-00805F49916B".into());
        ctx.record_projection(
            alias,
            std::slice::from_ref(&cname),
            &[ProjectionSemantics { json: JsonMark::of_for_json(fj), ..Default::default() }],
        );
        let inner_sql = format!("SELECT ({}) AS {}", bx.sql, sqlite_ident(&cname));
        return Ok(wrap_inner_subquery_apply(
            &inner_sql,
            &[(cname, SqlType::NVarChar(None), true)],
            alias,
            ctx,
        ));
    }
    let single = matches!(query.body, SetExpr::Query(_));
    ctx.startup.unread = single;
    ctx.applies = true;
    ctx.applied = Some(rowset_ident(alias, ctx));
    let sub = lower_correlated_subquery(query, ctx, outer_scope)?;
    let names = relation_names(alias, columns, &sub.columns)?;
    ctx.record_projection(alias, &names, &sub.projection_semantics);
    let sql = rename_by_position(sub.sql, columns);
    let cols = sub.columns.iter().zip(names)
        .map(|(c, name)| (name, c.sql_type.clone(), c.nullable))
        .collect::<Vec<_>>();
    let (sql, scope) = wrap_inner_subquery_apply(&sql, &cols, alias, ctx);
    if single {
        ctx.startup.name_columns(&scope);
    }
    Ok((sql, scope))
}

/// The name of a `json_each` source in SQL. That source has columns of its own,
/// such as `id` and `value`. An argument that names a table of an outer query
/// must not find them, so the source gets another name than that table.
fn rowset_ident(alias: &str, ctx: &BindContext<'_>) -> String {
    let taken = ctx.outer_scope.iter().any(|c| c.qualifier.as_deref().is_some_and(|q| q.same_name(alias)));
    if taken {
        sqlite_ident(&crate::subst::renamed_at(alias, ctx.outer_widths.len()))
    } else {
        sqlite_ident(alias)
    }
}

fn wrap_inner_subquery_apply(
    inner_sql: &str,
    cols: &[TvfColSpec],
    alias: &str,
    ctx: &mut BindContext<'_>,
) -> (String, Vec<ScopeColumn>) {
    let q_ident = rowset_ident(alias, ctx);
    let mut pairs = Vec::with_capacity(cols.len());
    for (i, (name, _, _)) in cols.iter().enumerate() {
        pairs.push(super::unread::pair(&q_ident, i, &format!("__ap_row.{}", sqlite_ident(name))));
    }
    let scope = apply_scope(cols, alias, ctx);
    let sql = format!(
        "json_each((SELECT COALESCE(json_group_array(json_object({})), '[]') FROM ({inner_sql}) AS __ap_row)) AS {q_ident}",
        pairs.join(", "),
    );
    (sql, scope)
}

fn lower_builtin_catalog_tvf(
    fn_upper: &str,
    args: &[Expr],
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<Option<(String, Vec<TvfColSpec>)>, SqlError> {
    match fn_upper {
        "FN_LISTEXTENDEDPROPERTY" => {
            lower_fn_listextendedproperty_inner(args, ctx, outer_scope).map(Some)
        }
        "FN_HELPCOLLATIONS" => {
            let sql = "SELECT value ->> 0 AS \"name\", value ->> 1 AS \"description\" FROM json_each(tsql_collations())".to_owned();
            let cols = vec![
                ("name".into(), SqlType::NVarChar(Some(128)), false),
                ("description".into(), SqlType::NVarChar(Some(1000)), false),
            ];
            Ok(Some((sql, cols)))
        }
        "FN_MAPPED_SYSTEM_ERROR_LIST" => {
            let rows = [
                ("22012", "Divide by zero error encountered.", 8134i32),
                ("23505", "Violation of PRIMARY KEY/UNIQUE constraint.", 2627),
                ("23503", "The statement conflicted with the FOREIGN KEY constraint.", 547),
                ("23502", "Cannot insert the value NULL into column.", 515),
                ("22001", "String or binary data would be truncated.", 8152),
                ("22003", "Arithmetic overflow error converting expression.", 8115),
                ("40P01", "Transaction was deadlocked on lock resources.", 1205),
                ("42P01", "Invalid object name.", 208),
                ("42703", "Invalid column name.", 207),
                ("42501", "The permission was denied on the object.", 229),
            ];
            let mut union_parts = Vec::with_capacity(rows.len());
            for (sqlstate, msg, code) in rows {
                let i1 = ctx.push_param(SqlValue::String(sqlstate.into()));
                let i2 = ctx.push_param(SqlValue::String(msg.into()));
                let i3 = ctx.push_param(SqlValue::Int(code));
                union_parts.push(format!(
                    "SELECT ?{i1} AS \"pg_sql_state\", ?{i2} AS \"error_message\", ?{i3} AS \"sql_error_code\""
                ));
            }
            let cols = vec![
                ("pg_sql_state".into(), SqlType::VarChar(Some(5)), false),
                ("error_message".into(), SqlType::NVarChar(Some(4000)), false),
                ("sql_error_code".into(), SqlType::Int, false),
            ];
            Ok(Some((union_parts.join(" UNION ALL "), cols)))
        }
        _ => super::management_functions::lower(fn_upper, args, ctx, outer_scope),
    }
}

/// The arguments decide the rows, so they need their values before the query runs.
fn describe_arguments(
    function: &str,
    args: &[Expr],
    ctx: &mut BindContext<'_>,
) -> Result<super::batch_shape::DescriptionJson, SqlError> {
    let by_object = function.ends_with("_FOR_OBJECT");
    let wanted = if by_object { 2 } else { 3 };
    let name = function.to_ascii_lowercase();
    if args.len() < wanted {
        return Err(SqlError::new(313, 16, 3, format!(
            "An insufficient number of arguments were supplied for the procedure or function sys.{name}.")));
    }
    if args.len() > wanted {
        return Err(SqlError::new(8144, 16, 3, format!("Procedure or function sys.{name} has too many arguments specified.")));
    }
    let mut values = Vec::with_capacity(wanted);
    for arg in args {
        let first = ctx.params.len();
        let sql = lower_expr(arg, ctx, &[])?.sql;
        let value: Option<String> = ctx.conn
            .prepare(&format!("SELECT CAST(({sql}) AS TEXT)"))
            .and_then(|mut stmt| {
                for slot in 1..=stmt.parameter_count().min(ctx.params.len()) {
                    stmt.raw_bind_parameter(slot, crate::lower::sql_value_to_sqlite_param(&ctx.params[slot - 1]))?;
                }
                let mut rows = stmt.raw_query();
                rows.next()?.map_or(Ok(None), |row| row.get(0))
            })
            .map_err(|e| SqlError::internal(e.to_string()))?;
        ctx.drop_params(first);
        values.push(value);
    }
    let browse = values[wanted - 1].as_deref().is_some_and(|v| v != "0");
    let outcome = match values[0].as_deref() {
        None => Ok(Vec::new()),
        Some(id) if by_object => super::batch_shape::describe_module(ctx.conn, ctx.vars, id.parse().unwrap_or(0), browse),
        Some(text) => super::batch_shape::describe_batch(ctx.conn, ctx.vars, text, values[1].as_deref(), browse),
    };
    Ok(super::batch_shape::description_json(outcome, &ctx.vars.current_database(), ctx.conn))
}

fn lower_fn_listextendedproperty_inner(
    args: &[Expr],
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<TvfColSpec>), SqlError> {
    if args.len() < 7 {
        return Err(SqlError::new(
            313,
            16,
            2,
            "An insufficient number of arguments were supplied for the procedure or function sys.fn_listextendedproperty.",
        ));
    }
    if args.len() > 7 {
        return Err(SqlError::new(
            8144,
            16,
            10,
            "Procedure or function sys.fn_listextendedproperty has too many arguments specified.",
        ));
    }
    let p_name = lower_expr(&args[0], ctx, outer_scope)?.sql;
    let l0_t = lower_expr(&args[1], ctx, outer_scope)?.sql;
    let l0_n = lower_expr(&args[2], ctx, outer_scope)?.sql;
    let l1_t = lower_expr(&args[3], ctx, outer_scope)?.sql;
    let l1_n = lower_expr(&args[4], ctx, outer_scope)?.sql;
    let l2_t = lower_expr(&args[5], ctx, outer_scope)?.sql;
    let l2_n = lower_expr(&args[6], ctx, outer_scope)?.sql;

    let inner_sql = format!(
        "SELECT \
            CASE \
                WHEN ep.class = 0 THEN NULL \
                WHEN ep.class = 3 THEN 'SCHEMA' \
                WHEN ep.class = 1 AND ep.minor_id > 0 THEN 'COLUMN' \
                WHEN t1.object_id IS NOT NULL THEN 'TABLE' \
                WHEN m1.object_type = 'V' THEN 'VIEW' \
                WHEN m1.object_type = 'P' THEN 'PROCEDURE' \
                WHEN m1.object_type IN ('FN','IF','TF') THEN 'FUNCTION' \
                WHEN m1.object_type = 'TR' THEN 'TRIGGER' \
                ELSE UPPER(CAST(COALESCE(({l1_t}), 'OBJECT') AS TEXT)) \
            END AS \"objtype\", \
            CASE \
                WHEN ep.class = 0 THEN NULL \
                WHEN ep.class = 3 THEN s0.name \
                WHEN ep.minor_id > 0 THEN c2.name \
                ELSE COALESCE(t1.name, m1.name) \
            END AS \"objname\", \
            ep.name AS \"name\", \
            ep.value AS \"value\" \
         FROM __sys_extended_properties ep \
         LEFT JOIN __sys_schemas s0 ON ep.class = 3 AND s0.schema_id = ep.major_id \
         LEFT JOIN __sys_tables t1 ON ep.class = 1 AND t1.object_id = ep.major_id \
         LEFT JOIN __sys_modules m1 ON ep.class = 1 AND m1.object_id = ep.major_id \
         LEFT JOIN __sys_schemas s1 ON s1.schema_id = COALESCE(t1.schema_id, m1.schema_id) \
         LEFT JOIN __sys_columns c2 ON ep.class = 1 AND ep.minor_id > 0 AND c2.object_id = ep.major_id AND c2.column_id = ep.minor_id \
         WHERE (({p_name}) IS NULL OR ep.name = ({p_name}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
           AND ( \
               (({l0_t}) IS NULL AND ({l0_n}) IS NULL AND ({l1_t}) IS NULL AND ({l1_n}) IS NULL AND ({l2_t}) IS NULL AND ({l2_n}) IS NULL AND ep.class = 0) \
               OR (({l0_t}) IS NOT NULL AND ({l1_t}) IS NULL AND ({l1_n}) IS NULL AND ({l2_t}) IS NULL AND ({l2_n}) IS NULL AND ep.class = 3 \
                   AND (({l0_n}) IS NULL OR s0.name = ({l0_n}) COLLATE SQL_Latin1_General_CP1_CI_AS)) \
               OR (({l0_t}) IS NOT NULL AND ({l1_t}) IS NOT NULL AND ({l2_t}) IS NULL AND ({l2_n}) IS NULL \
                   AND ep.class = 1 AND ep.minor_id = 0 AND (t1.object_id IS NOT NULL OR m1.object_id IS NOT NULL) \
                   AND (({l0_n}) IS NULL OR s1.name = ({l0_n}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                   AND (({l1_n}) IS NULL OR COALESCE(t1.name, m1.name) = ({l1_n}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                   AND (UPPER(CAST(({l1_t}) AS TEXT)) = CASE WHEN t1.object_id IS NOT NULL THEN 'TABLE' WHEN m1.object_type = 'V' THEN 'VIEW' WHEN m1.object_type = 'P' THEN 'PROCEDURE' WHEN m1.object_type IN ('FN','IF','TF') THEN 'FUNCTION' WHEN m1.object_type = 'TR' THEN 'TRIGGER' ELSE UPPER(CAST(({l1_t}) AS TEXT)) END)) \
               OR (({l0_t}) IS NOT NULL AND ({l1_t}) IS NOT NULL AND ({l2_t}) IS NOT NULL \
                   AND ep.class = 1 AND ep.minor_id > 0 AND c2.object_id IS NOT NULL \
                   AND (({l0_n}) IS NULL OR s1.name = ({l0_n}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                   AND (({l1_n}) IS NULL OR COALESCE(t1.name, m1.name) = ({l1_n}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                   AND (({l2_n}) IS NULL OR c2.name = ({l2_n}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                   AND UPPER(CAST(({l2_t}) AS TEXT)) = 'COLUMN') \
           )"
    );
    let cols = vec![
        ("objtype".into(), SqlType::NVarChar(Some(128)), true),
        ("objname".into(), SqlType::NVarChar(Some(128)), true),
        ("name".into(), SqlType::NVarChar(Some(128)), false),
        ("value".into(), SqlType::NVarChar(None), true),
    ];
    Ok((inner_sql, cols))
}

struct BoundValues {
    columns: Vec<(String, SqlType, bool)>,
    rows: Vec<Vec<String>>,
}

/// SQLite compares computed text byte by byte unless it names a collation.
fn collate_computed(scope: &mut [ScopeColumn], ctx: &BindContext<'_>) {
    for column in scope.iter_mut().filter(|c| c.sql_type.is_string()) {
        let name = ctx.column_semantics(column.qualifier.as_deref(), &column.display_name).collation
            .unwrap_or_else(|| pockettsql_types::collation::database_collation().name);
        if let Some(sql) = &mut column.computed_sql {
            *sql = format!("({sql} COLLATE {})", pockettsql_types::collation::comparison_name(name, &column.sql_type));
        }
    }
}

fn bind_values(
    alias: &str,
    rows: &[Vec<Expr>],
    names: &[String],
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<BoundValues, SqlError> {
    let Some(first) = rows.first() else {
        return Err(SqlError::invalid_syntax("VALUES clause cannot be empty."));
    };
    if names.is_empty() {
        let unnamed = (1..=first.len()).map(|i| SqlError::new(8155, 16, 2, format!(
            "No column name was specified for column {i} of '{alias}'."))).reduce(SqlError::followed_by);
        return unnamed.map_or_else(|| Err(SqlError::invalid_syntax("VALUES clause cannot be empty.")), Err);
    }
    validate_relation_names(alias, names, first.len())?;
    let mut columns = (0..first.len()).map(|i| {
        let name = names.get(i).cloned().unwrap_or_else(|| format!("col_{}", i + 1));
        (name, SqlType::Null, false)
    }).collect::<Vec<_>>();
    let mut texts = vec![ProjectionSemantics::default(); columns.len()];
    let mut bound = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() != columns.len() {
            return Err(SqlError::new(10709, 16, 1, "The number of columns for each row in a table value constructor must be the same."));
        }
        let mut fields = Vec::with_capacity(row.len());
        for ((expr, (_, ty, nullable)), text) in row.iter().zip(&mut columns).zip(&mut texts) {
            let field = lower_expr(expr, ctx, scope)?;
            if field.sql_type.is_string() {
                let json = json_mark(expr, &field.sql_type, false, ctx, scope);
                *text = text.combine(crate::expr::text_semantics(expr, ctx), "UNION ALL")?;
                text.json = if rows.len() == 1 || json == JsonMark::Short { json } else { text.json };
            }
            type_pair::check(type_pair::Operation::Branch, ty, &field.sql_type)?;
            *ty = crate::expr::widen_branch_type(ty.clone(), &field.sql_type);
            *nullable |= field.nullable;
            fields.push(field);
        }
        bound.push(fields);
    }
    for (i, (_, ty, _)) in columns.iter_mut().enumerate().filter(|(_, (_, ty, _))| ty.is_decimal()) {
        let mut types: Vec<SqlType> = bound.iter().map(|row| row[i].sql_type.clone()).collect();
        crate::expr::fit_integer_literals(rows.iter().map(|row| &row[i]), &mut types);
        *ty = types.iter().fold(SqlType::Null, crate::expr::widen_branch_type);
    }
    let rows = bound.into_iter().map(|row| {
        row.into_iter().zip(&columns).zip(&texts).map(|((be, (_, ty, _)), text)| {
            let sql = crate::expr::branch_sql(be.sql, &be.sql_type, ty);
            if !ty.is_string() { return sql; }
            let name = text.collation.unwrap_or_else(|| pockettsql_types::collation::database_collation().name);
            format!("({sql}) COLLATE {}", pockettsql_types::collation::comparison_name(name, ty))
        }).collect()
    }).collect();
    let names: Vec<String> = columns.iter().map(|(name, ..)| name.clone()).collect();
    ctx.record_projection(alias, &names, &texts);
    Ok(BoundValues { columns, rows })
}

/// A text in the SQL of a column. A query can leave the column out, and a
/// parameter that no text uses makes SQLite refuse all the values.
fn sql_text(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

// Only extend_join_scope may introduce NULLs for an unmatched OUTER APPLY.
fn apply_scope(col_types: &[TvfColSpec], alias: &str, ctx: &BindContext<'_>) -> Vec<ScopeColumn> {
    let q_ident = rowset_ident(alias, ctx);
    let mut scope = Vec::with_capacity(col_types.len());
    for (i, (cname, sql_type, nullable)) in col_types.iter().enumerate() {
        let spec = sql_text(&sql_type.serialize_spec());
        scope.push(ScopeColumn {
            qualifier: Some(alias.to_string()),
            display_name: cname.clone(),
            physical_name: cname.clone(),
            sql_type: sql_type.clone(),
            nullable: *nullable,
            is_identity: false,
            hidden: false,
            rowguid: false,
            computed_sql: Some(format!(
                "tsql_convert({spec}, tsql_apply_unpack(json_extract({}), 0, 0)",
                super::unread::reading(&q_ident, i)
            )),
        });
    }
    collate_computed(&mut scope, ctx);
    scope
}

fn lower_apply_values(
    rows: &[Vec<Expr>],
    alias: &str,
    columns: &[String],
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    let BoundValues { columns: col_types, rows } = bind_values(alias, rows, columns, ctx, outer_scope)?;
    let q_ident = rowset_ident(alias, ctx);
    let mut row_objs = Vec::with_capacity(rows.len());
    for row in rows {
        let pairs = row.iter().enumerate().map(|(i, sql)| super::unread::pair(&q_ident, i, sql)).collect::<Vec<_>>();
        row_objs.push(format!("json_object({})", pairs.join(", ")));
    }
    let scope = apply_scope(&col_types, alias, ctx);
    let sql = format!("json_each(json_array({})) AS {q_ident}", row_objs.join(", "));
    Ok((sql, scope))
}

/// The arguments of a call, with the declared defaults for DEFAULT. A call of
/// a function names every parameter. The state of an error tells the place.
pub fn function_arguments(name: &ObjectName, params: &[ProcParam], args: &[Expr], state: u8) -> Result<Vec<Expr>, SqlError> {
    let shown = name.display();
    match args.len().cmp(&params.len()) {
        std::cmp::Ordering::Less => return Err(SqlError::new(313, 16, state, format!(
            "An insufficient number of arguments were supplied for the procedure or function {shown}."))),
        std::cmp::Ordering::Greater => return Err(SqlError::new(8144, 16, state, format!(
            "Procedure or function {shown} has too many arguments specified."))),
        std::cmp::Ordering::Equal => {}
    }
    Ok(params.iter().zip(args).map(|(param, arg)| match arg {
        Expr::Default => param.default.clone().unwrap_or(Expr::Null),
        Expr::Ident(word) if word.eq_ignore_ascii_case("DEFAULT") => param.default.clone().unwrap_or(Expr::Null),
        _ => arg.clone(),
    }).collect())
}

/// The arguments of an inline function in place of its parameters.
fn inline_arguments(
    name: &ObjectName, params: &[ProcParam], args: &[Expr], ctx: &mut BindContext<'_>, scope: &[ScopeColumn],
) -> Result<Arguments, SqlError> {
    let args = function_arguments(name, params, args, 3)?;
    let first = ctx.params.len();
    for (param, arg) in params.iter().zip(&args) {
        lower_expr(arg, ctx, scope)?.sql_type.validate_assignment_pair(&param.sql_type)?;
    }
    ctx.drop_params(first);
    let mut arguments = Arguments::new(&args, |column| crate::expr::table_of_column(column, scope, ctx));
    for (param, arg) in params.iter().zip(&args) {
        let (sql_type, _) = pockettsql_catalog::resolve_sql_type_alias(ctx.conn, &param.sql_type)?;
        arguments.insert_argument(&param.name, arg, |value| Expr::Cast { expr: Box::new(value), sql_type, is_try: false });
    }
    Ok(arguments.for_body())
}

fn lower_mstvf_table_factor(
    name: &ObjectName,
    m: &ModuleMeta,
    cf: &pockettsql_parser::CreateFunctionStmt,
    args: &[Expr],
    qual: &str,
    ctx: &mut BindContext<'_>,
    arg_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    let FunctionKind::MultiStatementTable { columns, constraints, .. } = &cf.kind else {
        return Err(SqlError::invalid_object(&m.name));
    };
    let columns = crate::ddl::declared_columns(columns, constraints, ctx.conn)?;
    let mut sql_args = Vec::with_capacity(cf.params.len() + 2);
    let s_idx = ctx.push_param(SqlValue::String(m.schema_name.clone()));
    let n_idx = ctx.push_param(SqlValue::String(m.name.clone()));
    sql_args.push(format!("?{s_idx}"));
    sql_args.push(format!("?{n_idx}"));
    for arg in function_arguments(name, &cf.params, args, 3)? {
        sql_args.push(lower_expr(&arg, ctx, arg_scope)?.sql);
    }
    let q_ident = rowset_ident(qual, ctx);
    let sql = format!(
        "json_each(tsql_eval_mstvf_json({})) AS {q_ident}",
        sql_args.join(", ")
    );
    let scope = columns
        .iter()
        .enumerate()
        .map(|(i, col)| ScopeColumn {
            qualifier: Some(qual.to_string()),
            display_name: col.name.clone(),
            physical_name: col.name.clone(),
            sql_type: col.sql_type.clone(),
            nullable: col.nullable.unwrap_or(true),
            is_identity: col.identity.is_some(),
            hidden: false,
            rowguid: false,
            computed_sql: Some(format!(
                "tsql_apply_unpack(json_extract({q_ident}.\"value\", '$[{i}]'))"
            )),
        })
        .collect();
    Ok((sql, scope))
}

pub(super) fn lower_table_factor(
    factor: &TableFactor,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    let (sql, mut scope) = lower_relation(factor, ctx, outer_scope)?;
    if !matches!(factor, TableFactor::Nested(_)) {
        collate_computed(&mut scope, ctx);
    }
    Ok((sql, scope))
}

fn lower_relation(
    factor: &TableFactor,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    match factor {
        TableFactor::Nested(inner) => {
            let (sql, scope) = lower_table_ref(inner, ctx, outer_scope)?;
            Ok((format!("({sql})"), scope))
        }
        TableFactor::Table {
            name,
            system_time,
            tablesample,
            alias,
            hints,
        } => lower_table_source(name, system_time, tablesample, alias, hints, ctx, outer_scope),
        TableFactor::Derived {
            query,
            alias,
            columns,
        } => lower_derived_table(query, alias, columns, ctx),
        TableFactor::Values {
            rows,
            alias,
            columns,
        } => {
            let BoundValues { columns: col_types, rows } = bind_values(alias, rows, columns, ctx, outer_scope)?;
            let mut row_selects = Vec::with_capacity(rows.len());
            for (i, mut row) in rows.into_iter().enumerate() {
                if i == 0 {
                    for (sql, (name, _, _)) in row.iter_mut().zip(&col_types) {
                        sql.push_str(&format!(" AS {}", sqlite_ident(name)));
                    }
                }
                row_selects.push(format!("SELECT {}", row.join(", ")));
            }
            let scope = col_types
                .into_iter()
                .map(|(cname, sql_type, nullable)| ScopeColumn {
                    qualifier: Some(alias.clone()),
                    display_name: cname.clone(),
                    physical_name: cname,
                    sql_type,
                    nullable,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: None,
                })
                .collect();
            let sql = format!("({}) AS {}", row_selects.join(" UNION ALL "), sqlite_ident(alias));
            Ok((sql, scope))
        }
        TableFactor::TableFunction {
            name,
            args,
            with_schema,
            alias,
        } => lower_table_function(name, args, with_schema, alias, ctx, outer_scope),
        TableFactor::XmlNodes {
            source,
            xpath,
            alias,
            col_alias,
        } => {
            let src_be = crate::expr::lower_method_target(source, ctx, outer_scope)?;
            let (query, values) = crate::expr::lower_xquery(source, "nodes", Some(xpath), ctx, outer_scope)?;
            let q_ident = rowset_ident(alias, ctx);
            let sql = format!(
                "json_each(tsql_xml_nodes_json({}, {query}{values})) AS {q_ident}", src_be.sql
            );
            let scope = vec![ScopeColumn {
                qualifier: Some(alias.clone()),
                display_name: col_alias.clone(),
                physical_name: "value".into(),
                sql_type: SqlType::Xml,
                nullable: false,
                is_identity: false,
                hidden: false,
                rowguid: false,
                computed_sql: Some(format!("tsql_xml_node({}, {q_ident}.\"value\")", src_be.sql)),
            }];
            Ok((sql, scope))
        }
        TableFactor::Pivot {
            source,
            agg_func,
            agg_col,
            for_col,
            in_values,
            alias,
        } => lower_pivot_factor(source, agg_func, agg_col, for_col, in_values, alias, ctx, outer_scope),
        TableFactor::Unpivot {
            source,
            val_col,
            for_col,
            in_cols,
            alias,
        } => lower_unpivot_factor(source, val_col, for_col, in_cols, alias, ctx, outer_scope),
    }
}

fn lower_table_source(
    name: &ObjectName,
    system_time: &Option<SystemTimeClause>,
    tablesample: &Option<Box<TableSample>>,
    alias: &Option<String>,
    hints: &[String],
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    if name.parts.len() == 1 {
        let key = name.table_name().name_key();
        if let Some(cte_cols) = ctx.ctes.get(&key) {
            let qual = alias
                .clone()
                .unwrap_or_else(|| name.table_name().to_string());
            let scope: Vec<ScopeColumn> = cte_cols
                .iter()
                .map(|c| ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: c.display_name.clone(),
                    physical_name: c.physical_name.clone(),
                    sql_type: c.sql_type.clone(),
                    nullable: c.nullable,
                    is_identity: c.is_identity,
                    hidden: c.hidden,
                    rowguid: c.rowguid,
                    computed_sql: None,
                })
                .collect();
            if let Some(cte_info) = ctx.cte_semantics.get(&key).cloned() {
                let cte_names: Vec<String> =
                    scope.iter().map(|c| c.display_name.clone()).collect();
                ctx.record_projection(&qual, &cte_names, &cte_info);
            }
            let sql = format!("{} AS {}", sqlite_ident(&key), sqlite_ident(&qual));
            return Ok((sql, scope));
        }
    }

    match ctx.resolve_table_or_view(name) {
        Ok((mut phys, cols, meta_opt)) => {
            let in_tempdb = name.db_name().map_or_else(|| ctx.vars.current_database(), str::to_owned).eq_ignore_ascii_case("tempdb");
            if meta_opt.is_none() && in_tempdb && name.schema_name().is_some_and(|s| s.eq_ignore_ascii_case("sys")) {
                // A later statement can see other temporary tables.
                ctx.has_volatile_sysvar = true;
                let tables = ctx.vars.temp_tables();
                if !tables.is_empty()
                    && let Some(source) = super::temp_catalog::with_temp_tables(&phys, name.table_name(), &cols, &tables)
                {
                    phys = source;
                }
            }
            let qual = alias
                .clone()
                .unwrap_or_else(|| name.table_name().to_string());
            let target = ctx.resolve_synonym_target(name)?;
            let foreign = ctx.other_catalog(target.as_ref().unwrap_or(name));
            // FOR SYSTEM_TIME on a view reads the versioned tables in it.
            let viewed = ctx.view_time.clone().filter(|_| system_time.is_none());
            let system_time = system_time.as_ref().or(viewed.as_ref());
            let temporal_opt = match (system_time, &meta_opt) {
                (Some(_), Some(meta)) => {
                    let link = match &foreign {
                        Some(alias) => pockettsql_catalog::schema::find_temporal_meta_in_catalog(ctx.conn, alias, meta.object_id)?,
                        None => ctx.find_temporal_meta_cached(meta.object_id)?,
                    }.filter(|t| t.enabled);
                    if link.is_none() && viewed.is_none() {
                        return Err(SqlError::new(13544, 16, 2, format!(
                            "Temporal FOR SYSTEM_TIME clause can only be used with system-versioned tables. '{}' is not a system-versioned table.",
                            meta.full_name(&ctx.vars.current_database()))));
                    }
                    link
                }
                _ => None,
            };
            let versions = temporal_opt.is_some();
            if let Some(meta) = meta_opt {
                ctx.mark_storage_statement();
                if !versions && tablesample.is_none() && hints.iter().any(|h| h == "READPAST") {
                    ctx.skip_locked.push((qual.clone(), format!("{}.{}", sqlite_ident(&qual), meta.storage_rowid()?)));
                }
                // Policies and keys of this database have their own object numbers.
                let object_id = if foreign.is_some() { 0 } else { meta.object_id };
                ctx.table_aliases.push((qual.clone(), TableMeta { object_id, ..meta }));
            }
            let sql = if let (Some(st_clause), Some(tm)) = (system_time, temporal_opt) {
                let hist_ident = foreign.iter().chain([&tm.history_physical_name]).map(|part| sqlite_ident(part)).collect::<Vec<_>>().join(".");
                let sc = sqlite_ident(&tm.start_col);
                let ec = sqlite_ident(&tm.end_col);
                let col_list: Vec<String> =
                    cols.iter().map(|c| sqlite_ident(&c.name)).collect();
                let col_csv = col_list.join(", ");
                let union_src = format!(
                    "(SELECT {col_csv} FROM {phys} UNION ALL SELECT {col_csv} FROM {hist_ident})"
                );
                let period = |e: &Expr, ctx: &mut BindContext<'_>| -> Result<String, SqlError> {
                    let value = lower_expr(e, ctx, outer_scope)?;
                    Ok(crate::expr::branch_sql(value.sql, &value.sql_type, &SqlType::DateTime2(7)))
                };
                // A version that lived for no time is only in the history table.
                let pred = match st_clause {
                    pockettsql_parser::SystemTimeClause::All => "1".to_string(),
                    pockettsql_parser::SystemTimeClause::AsOf(e) => {
                        let eb = period(e, ctx)?;
                        format!("({sc} <= {} AND {} < {ec})", eb, eb)
                    }
                    pockettsql_parser::SystemTimeClause::FromTo(s, e) => {
                        let sb = period(s, ctx)?;
                        let eb = period(e, ctx)?;
                        format!("({sc} < {} AND {ec} > {})", eb, sb)
                    }
                    pockettsql_parser::SystemTimeClause::Between(s, e) => {
                        let sb = period(s, ctx)?;
                        let eb = period(e, ctx)?;
                        format!("({sc} <= {} AND {ec} > {})", eb, sb)
                    }
                    pockettsql_parser::SystemTimeClause::ContainedIn(s, e) => {
                        let sb = period(s, ctx)?;
                        let eb = period(e, ctx)?;
                        format!("({sc} >= {} AND {ec} <= {})", sb, eb)
                    }
                };
                format!(
                    "(SELECT {col_csv} FROM {union_src} WHERE {pred} AND {sc} < {ec}) AS {}",
                    sqlite_ident(&qual)
                )
            } else if let Some(ts) = tablesample {
                let val_sql = lower_expr(&ts.expr, ctx, outer_scope)?.sql;
                let seed_sql = match &ts.repeatable {
                    Some(se) => lower_expr(se, ctx, outer_scope)?.sql,
                    None => "NULL".to_string(),
                };
                let col_list: Vec<String> =
                    cols.iter().map(|c| sqlite_ident(&c.name)).collect();
                let col_csv = if col_list.is_empty() {
                    "*".to_string()
                } else {
                    col_list.join(", ")
                };
                let key = pockettsql_catalog::schema::storage_rowid(cols.iter().map(|c| c.name.as_str()))?;
                let sub_sql = if ts.is_percent {
                    format!(
                        "(SELECT {col_csv} FROM {phys} WHERE tsql_tablesample_keep({key}, {val_sql}, 1, {seed_sql}) = 1)"
                    )
                } else {
                    format!(
                        "(SELECT {col_csv} FROM {phys} ORDER BY tsql_tablesample_keep({key}, 0, 0, {seed_sql}), {key} LIMIT CAST(({val_sql}) AS INTEGER))"
                    )
                };
                format!("{sub_sql} AS {}", sqlite_ident(&qual))
            } else {
                format!("{phys} AS {}", sqlite_ident(&qual))
            };
            let scope = cols
                .into_iter()
                .map(|c| ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: c.name.clone(),
                    physical_name: c.name,
                    sql_type: c.sql_type,
                    nullable: c.nullable,
                    is_identity: c.is_identity && !versions,
                    hidden: c.hidden,
                    rowguid: c.rowguid,
                    computed_sql: None,
                })
                .collect();
            Ok((sql, scope))
        }
        Err(orig_err) => {
            // Check user-defined VIEW in __sys_modules (following synonyms if any)
            let view_obj = ctx.resolve_synonym_target(name)?.unwrap_or_else(|| name.clone());
            let tbl = view_obj.table_name();
            let mod_opt = ctx.load_module(&view_obj, "V")?;
            let Some(m) = mod_opt else {
                // Only the views of old versions have no need for their schema.
                let old = tbl.get(..3).is_some_and(|start| start.eq_ignore_ascii_case("sys"))
                    && !tbl.get(..7).is_some_and(|start| start.eq_ignore_ascii_case("system_"));
                if old && view_obj.schema_name().is_none()
                    && let Some((view_name, cols)) = resolve_system_view("sys", tbl)
                {
                    let qual = alias
                        .clone()
                        .unwrap_or_else(|| name.table_name().to_string());
                    let sql = format!(
                        "{} AS {}",
                        sqlite_ident(view_name),
                        sqlite_ident(&qual)
                    );
                    let scope = cols
                        .into_iter()
                        .map(|c| ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: c.name.clone(),
                            physical_name: c.name,
                            sql_type: c.sql_type,
                            nullable: c.nullable,
                            is_identity: c.is_identity,
                            hidden: c.hidden,
                            rowguid: c.rowguid,
                            computed_sql: None,
                        })
                        .collect();
                    return Ok((sql, scope));
                }
                return Err(orig_err);
            };
            let Stmt::CreateView(cv) = &m.definition else {
                return Err(orig_err);
            };
            ctx.has_volatile_sysvar |= m.foreign;
            let time = system_time.clone().or_else(|| ctx.view_time.clone());
            let outer = std::mem::replace(&mut ctx.view_time, time);
            ctx.startup.unread = matches!(cv.query.body, SetExpr::Query(_));
            let sub = lower_select_with_ctx(&cv.query, ctx);
            ctx.view_time = outer;
            let qual = alias.as_deref().unwrap_or(tbl);
            let (sql, scope) = expose_query(sub?, qual, &cv.columns, ctx)?;
            if matches!(cv.query.body, SetExpr::Query(_)) {
                ctx.startup.name_columns(&scope);
            }
            Ok((sql, scope))
        }
    }
}

fn lower_derived_table(
    query: &SelectStmt,
    alias: &str,
    columns: &[String],
    ctx: &mut BindContext<'_>,
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    if let Some(fx) = &query.for_xml {
        let bx = lower_for_xml_scalar(query, fx, ctx, &[])?;
        let cname = columns
            .first()
            .cloned()
            .unwrap_or_else(|| "XML_F52E2B61-18A1-11d1-B105-00805F49916B".into());
        let sql = format!(
            "(SELECT ({}) AS {}) AS {}",
            bx.sql,
            sqlite_ident(&cname),
            sqlite_ident(alias)
        );
        let scope = vec![ScopeColumn {
            qualifier: Some(alias.to_string()),
            display_name: cname.clone(),
            physical_name: cname,
            sql_type: SqlType::NVarChar(None),
            nullable: true,
            is_identity: false,
            hidden: false,
            rowguid: false,
            computed_sql: None,
        }];
        return Ok((sql, scope));
    }
    if let Some(fj) = &query.for_json {
        let bx = lower_for_json_scalar(query, fj, ctx, &[])?;
        let cname = columns
            .first()
            .cloned()
            .unwrap_or_else(|| "JSON_F52E2B61-18A1-11d1-B105-00805F49916B".into());
        ctx.record_projection(
            alias,
            std::slice::from_ref(&cname),
            &[ProjectionSemantics { json: JsonMark::of_for_json(fj), ..Default::default() }],
        );
        let sql = format!(
            "(SELECT ({}) AS {}) AS {}",
            bx.sql,
            sqlite_ident(&cname),
            sqlite_ident(alias)
        );
        let scope = vec![ScopeColumn {
            qualifier: Some(alias.to_string()),
            display_name: cname.clone(),
            physical_name: cname,
            sql_type: SqlType::NVarChar(None),
            nullable: true,
            is_identity: false,
            hidden: false,
            rowguid: false,
            computed_sql: None,
        }];
        return Ok((sql, scope));
    }
    let single = matches!(query.body, SetExpr::Query(_));
    ctx.startup.unread = single;
    let sub = lower_select_with_ctx(query, ctx)?;
    let (sql, scope) = expose_query(sub, alias, columns, ctx)?;
    if single {
        ctx.startup.name_columns(&scope);
    }
    Ok((sql, scope))
}

// SQLite addresses duplicate labels by implementation-defined suffixes.
// A CTE list assigns names by ordinal before any consumer reads a field.
fn rename_by_position(sql: String, columns: &[String]) -> String {
    if columns.is_empty() {
        return sql;
    }
    let names = columns.iter().map(|c| sqlite_ident(c)).collect::<Vec<_>>().join(", ");
    let mut relation = String::from("__pql_named");
    let lower = sql.to_ascii_lowercase();
    while lower.contains(&relation) {
        relation.push('_');
    }
    format!("WITH {relation}({names}) AS ({sql}) SELECT * FROM {relation}")
}

fn expose_query(
    sub: BoundQuery, alias: &str, columns: &[String], ctx: &mut BindContext<'_>,
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    let names = relation_names(alias, columns, &sub.columns)?;
    ctx.record_projection(alias, &names, &sub.projection_semantics);
    let scope = sub.columns.into_iter().zip(names).map(|(c, name)| ScopeColumn {
        qualifier: Some(alias.to_string()),
        display_name: name.clone(),
        physical_name: name,
        sql_type: c.sql_type,
        nullable: c.nullable,
        is_identity: c.is_identity,
        hidden: c.hidden,
        rowguid: false,
        computed_sql: None,
    }).collect();
    let sql = rename_by_position(sub.sql, columns);
    Ok((format!("({sql}) AS {}", sqlite_ident(alias)), scope))
}

/// Built-in rowsets computed from values without opening a user table.
/// The caller still has to inspect arguments for subqueries.
pub fn is_value_rowset(name: &str) -> bool {
    ["OPENJSON", "STRING_SPLIT", "REGEXP_MATCHES",
     "REGEXP_SPLIT_TO_TABLE", "GENERATE_SERIES"]
        .iter().any(|builtin| name.same_name(builtin))
}

fn lower_table_function(
    name: &ObjectName,
    args: &[Expr],
    with_schema: &[TableFuncCol],
    alias: &Option<String>,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    let fn_upper = name.table_name().to_ascii_uppercase();
    let qual = alias
        .clone()
        .unwrap_or_else(|| name.table_name().to_string());
    match fn_upper.as_str() {
        "OPENJSON" => lower_openjson_tvf(args, with_schema, &qual, ctx, outer_scope),
        "STRING_SPLIT" => {
            if args.len() < 2 {
                return Err(SqlError::new(313, 16, 3,
                    "An insufficient number of arguments were supplied for the procedure or function STRING_SPLIT."));
            }
            let most = if ctx.vars.server_level() < 160 { 2 } else { 3 };
            if args.len() > most {
                return Err(SqlError::new(8144, 16, 3, "Procedure or function STRING_SPLIT has too many arguments specified."));
            }
            let text = lower_expr(&args[0], ctx, outer_scope)?;
            let separator = lower_expr(&args[1], ctx, outer_scope)?;
            for (at, ty) in [&text.sql_type, &separator.sql_type].into_iter().enumerate() {
                if !ty.is_string() && *ty != SqlType::Null {
                    return Err(crate::expr::invalid_argument(ty, at, "string_split"));
                }
            }
            let with_ordinal = match args.get(2) {
                Some(flag) => split_ordinal(flag, ctx, outer_scope)?,
                None => false,
            };
            let unicode = is_unicode(&text.sql_type) || is_unicode(&separator.sql_type);
            let length = match text.sql_type {
                SqlType::Char(n) | SqlType::NChar(n) | SqlType::VarChar(Some(n)) | SqlType::NVarChar(Some(n)) => Some(n),
                SqlType::Null => Some(1),
                _ => None,
            };
            let value_type = if unicode { SqlType::NVarChar(length) } else { SqlType::VarChar(length) };
            ctx.record_projection(&qual, &["value".into()], &[crate::expr::text_semantics(&args[0], ctx)]);
            let (s_sql, sep_sql) = (text.sql, separator.sql);
            let call_sql = format!("tsql_split_json({s_sql}, {sep_sql})");
            let q_ident = rowset_ident(&qual, ctx);
            let sql = format!("json_each({call_sql}) AS {q_ident}");
            let mut scope = vec![
                ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: "value".into(),
                    physical_name: "value".into(),
                    sql_type: value_type,
                    nullable: text.nullable,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: Some(format!("CAST({q_ident}.\"value\" AS TEXT)")),
                },
                ScopeColumn {
                    qualifier: Some(qual.to_string()),
                    display_name: "ordinal".into(),
                    physical_name: "ordinal".into(),
                    sql_type: SqlType::BigInt,
                    nullable: false,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: Some(format!("(CAST({q_ident}.\"key\" AS INTEGER) + 1)")),
                },
            ];
            // The column exists only if the third argument asks for it.
            if !with_ordinal { scope.pop(); }
            Ok((sql, scope))
        }
        "REGEXP_MATCHES" => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::invalid_object("REGEXP_MATCHES"));
            }
            if args.len() < 2 {
                return Err(SqlError::invalid_syntax("REGEXP_MATCHES requires string and pattern arguments."));
            }
            let mut l_args = Vec::with_capacity(args.len());
            for a in args {
                l_args.push(lower_expr(a, ctx, outer_scope)?.sql);
            }
            let q_ident = rowset_ident(&qual, ctx);
            let sql = format!(
                "json_each(tsql_regexp_matches_json({})) AS {q_ident}",
                l_args.join(", ")
            );
            let scope = vec![
                ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: "match_id".into(),
                    physical_name: "match_id".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: Some(format!("CAST(json_extract({q_ident}.\"value\", '$.match_id') AS INTEGER)")),
                },
                ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: "start_position".into(),
                    physical_name: "start_position".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: Some(format!("CAST(json_extract({q_ident}.\"value\", '$.start_position') AS INTEGER)")),
                },
                ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: "end_position".into(),
                    physical_name: "end_position".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: Some(format!("CAST(json_extract({q_ident}.\"value\", '$.end_position') AS INTEGER)")),
                },
                ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: "match_value".into(),
                    physical_name: "match_value".into(),
                    sql_type: SqlType::NVarChar(None),
                    nullable: true,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: Some(format!("json_extract({q_ident}.\"value\", '$.match_value')")),
                },
                ScopeColumn {
                    qualifier: Some(qual.to_string()),
                    display_name: "substring_matches".into(),
                    physical_name: "substring_matches".into(),
                    sql_type: SqlType::NVarChar(None),
                    nullable: true,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: Some(format!("json_extract({q_ident}.\"value\", '$.substring_matches')")),
                },
            ];
            Ok((sql, scope))
        }
        "REGEXP_SPLIT_TO_TABLE" => {
            if ctx.vars.compat_level() < 170 {
                return Err(SqlError::invalid_object("REGEXP_SPLIT_TO_TABLE"));
            }
            if args.len() < 2 {
                return Err(SqlError::invalid_syntax("REGEXP_SPLIT_TO_TABLE requires string and pattern arguments."));
            }
            let mut l_args = Vec::with_capacity(args.len());
            for a in args {
                l_args.push(lower_expr(a, ctx, outer_scope)?.sql);
            }
            let q_ident = rowset_ident(&qual, ctx);
            let sql = format!(
                "json_each(tsql_regexp_split_json({})) AS {q_ident}",
                l_args.join(", ")
            );
            let scope = vec![
                ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: "value".into(),
                    physical_name: "value".into(),
                    sql_type: SqlType::NVarChar(None),
                    nullable: true,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: Some(format!("json_extract({q_ident}.\"value\", '$.value')")),
                },
                ScopeColumn {
                    qualifier: Some(qual.to_string()),
                    display_name: "ordinal".into(),
                    physical_name: "ordinal".into(),
                    sql_type: SqlType::BigInt,
                    nullable: false,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: Some(format!("CAST(json_extract({q_ident}.\"value\", '$.ordinal') AS INTEGER)")),
                },
            ];
            Ok((sql, scope))
        }
        "GENERATE_SERIES" => {
            if ctx.vars.compat_level() < 160 {
                return Err(SqlError::invalid_object("GENERATE_SERIES"));
            }
            if args.len() < 2 {
                return Err(SqlError::new(313, 16, 3,
                    "An insufficient number of arguments were supplied for the procedure or function GENERATE_SERIES."));
            }
            if args.len() > 3 {
                return Err(SqlError::new(8144, 16, 3, "Procedure or function GENERATE_SERIES has too many arguments specified."));
            }
            let bound = args.iter().map(|arg| lower_expr(arg, ctx, outer_scope)).collect::<Result<Vec<_>, _>>()?;
            let value_type = series_type(&bound)?;
            if args.get(2).is_some_and(is_zero) {
                return Err(SqlError::new(4199, 16, 1, "Argument value 0 is invalid for argument 3 of generate_series function."));
            }
            let nulls = args.iter().filter(|arg| matches!(arg, Expr::Null)).count();
            let nullable = nulls == args.len()
                || !value_type.is_decimal() && args.iter().zip(&bound).any(|(arg, b)| b.nullable && !matches!(arg, Expr::Null));
            let mut values: Vec<String> = bound.into_iter()
                .map(|b| crate::expr::branch_sql(b.sql, &b.sql_type, &value_type)).collect();
            // A tinyint has no negative step, so that a falling series is empty.
            if values.len() == 2 && value_type == SqlType::TinyInt {
                values.push("1".into());
            }
            let sql = format!("tsql_series({}) AS {}", values.join(", "), sqlite_ident(&qual));
            let scope = vec![ScopeColumn {
                qualifier: Some(qual.to_string()),
                display_name: "value".into(),
                physical_name: "value".into(),
                sql_type: value_type,
                nullable,
                is_identity: false,
                hidden: false,
                rowguid: false,
                computed_sql: None,
            }];
            Ok((sql, scope))
        }
        "CONTAINSTABLE" | "FREETEXTTABLE" => {
            if args.len() < 3 {
                return Err(SqlError::invalid_syntax(format!("{fn_upper} requires (table, column, search_condition).")));
            }
            let tbl_obj = match &args[0] {
                Expr::Ident(s) => ObjectName::single(s.clone()),
                Expr::CompoundIdent(parts) => ObjectName { parts: parts.clone() },
                _ => return Err(SqlError::invalid_syntax("First argument to fulltext table must be table name.")),
            };
            let (_, _, meta_opt) = ctx.resolve_table_or_view(&tbl_obj)?;
            let meta = meta_opt.ok_or_else(|| SqlError::invalid_object(&tbl_obj.display()))?;
            let ft_meta = find_fulltext_index(ctx.conn, meta.object_id)?.ok_or_else(|| {
                SqlError::new(
                    7601,
                    16,
                    2,
                    format!(
                        "Cannot use a CONTAINS or FREETEXT predicate on table or indexed view '{}' because it is not full-text indexed.",
                        tbl_obj.display()
                    ),
                )
            })?;
            let pk_col = meta
                .columns
                .iter()
                .find(|c| c.is_primary_key)
                .or_else(|| meta.columns.first())
                .ok_or_else(|| SqlError::invalid_object(&tbl_obj.display()))?;

            let col_filter_prefix = match &args[1] {
                Expr::Ident(c) if c == "*" => None,
                Expr::Ident(c) => Some(c.clone()),
                Expr::String { value, .. } if value.starts_with("__COLS__:") => {
                    let cols_space = value["__COLS__:".len()..].replace(',', " ");
                    Some(format!("{{{cols_space}}}"))
                }
                _ => None,
            };
            let search_be = lower_expr(&args[2], ctx, outer_scope)?;
            let match_udf = if fn_upper == "FREETEXTTABLE" {
                "tsql_freetext_match_expr"
            } else {
                "tsql_fts_match_expr"
            };
            let match_expr = match col_filter_prefix {
                Some(cf) => {
                    let p_idx = ctx.push_param(SqlValue::String(format!("{cf} : (")));
                    format!("(?{p_idx} || {match_udf}({}) || ')')", search_be.sql)
                }
                None => format!("{match_udf}({})", search_be.sql),
            };
            let limit_clause = if let Some(top_e) = args.get(3) {
                let tb = lower_expr(top_e, ctx, outer_scope)?;
                format!(" LIMIT CAST(({}) AS INTEGER)", tb.sql)
            } else {
                String::new()
            };
            let fts_ident = sqlite_ident(&ft_meta.fts_table_name);
            let phys_ident = sqlite_ident(&meta.physical_name);
            let pk_ident = sqlite_ident(&pk_col.name);
            let key = meta.storage_rowid()?;
            let q_ident = sqlite_ident(&qual);
            let sql = format!(
                "(SELECT t.{pk_ident} AS \"KEY\", CAST(ROUND(-bm25({fts_ident}) * 100.0) AS INTEGER) AS \"RANK\" FROM {fts_ident} JOIN {phys_ident} AS t ON t.{key} = {fts_ident}.rowid WHERE {fts_ident} MATCH {match_expr} ORDER BY bm25({fts_ident}) ASC{limit_clause}) AS {q_ident}"
            );
            let scope = vec![
                ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: "KEY".into(),
                    physical_name: "KEY".into(),
                    sql_type: pk_col.sql_type.clone(),
                    nullable: false,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: None,
                },
                ScopeColumn {
                    qualifier: Some(qual.to_string()),
                    display_name: "RANK".into(),
                    physical_name: "RANK".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: None,
                },
            ];
            Ok((sql, scope))
        }
        "OPENXML" => {
            if args.len() < 2 {
                return Err(SqlError::invalid_syntax("OPENXML requires (@idoc, rowpattern [, flags])."));
            }
            let handle = match &args[0] {
                Expr::Var(v) => ctx.vars.get_var(v).map(|(_, value)| value.to_display_string()).unwrap_or_default(),
                Expr::Int(s) => s.clone(),
                _ => String::new(),
            };
            let handle = handle.trim().split('.').next().and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
            // A handle that is not there is an error of the run.
            let (xml_doc, prolog) = ctx.vars.get_xml_doc(handle).unwrap_or_else(|| (format!("\u{1}{handle}"), String::new()));
            let xml_idx = ctx.push_param(SqlValue::String(xml_doc));
            let prolog_idx = ctx.push_param(SqlValue::String(prolog));
            let pat_be = lower_expr(&args[1], ctx, outer_scope)?;
            let flags_sql = if let Some(fe) = args.get(2) {
                lower_expr(fe, ctx, outer_scope)?.sql
            } else {
                "1".into()
            };
            if with_schema.is_empty() {
                let q_ident = rowset_ident(&qual, ctx);
                let text = SqlType::NVarChar(Some(4000));
                let scope = [
                    ("id", SqlType::BigInt), ("parentid", SqlType::BigInt), ("nodetype", SqlType::Int), ("localname", text.clone()),
                    ("prefix", text.clone()), ("namespaceuri", text.clone()), ("datatype", text), ("prev", SqlType::BigInt), ("text", SqlType::NText),
                ].into_iter().enumerate().map(|(at, (name, sql_type))| ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: name.into(),
                    physical_name: name.into(),
                    sql_type,
                    nullable: true,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: Some(format!("json_extract({q_ident}.\"value\", '$[{at}]')")),
                }).collect();
                return Ok((format!("json_each(tsql_openxml_edges(?{xml_idx}, ?{prolog_idx}, {})) AS {q_ident}", pat_be.sql), scope));
            }
            let specs_items: Vec<String> = with_schema
                .iter()
                .map(|c| {
                    let n = c.name.replace('\\', "\\\\").replace('"', "\\\"");
                    let p = c
                        .path
                        .as_deref()
                        .unwrap_or("")
                        .replace('\\', "\\\\")
                        .replace('"', "\\\"");
                    format!("[\"{n}\",\"{p}\"]")
                })
                .collect();
            let specs_json = format!("[{}]", specs_items.join(","));
            let specs_idx = ctx.push_param(SqlValue::String(specs_json));
            let q_ident = rowset_ident(&qual, ctx);
            let sql = format!(
                "json_each(tsql_openxml_json(?{xml_idx}, ?{prolog_idx}, {}, {flags_sql}, ?{specs_idx})) AS {q_ident}",
                pat_be.sql
            );
            let mut scope = Vec::with_capacity(with_schema.len());
            for col in with_schema {
                let path = sql_text(&format!("$.{}", col.name));
                let spec = sql_text(&col.sql_type.serialize_spec());
                scope.push(ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: col.name.clone(),
                    physical_name: col.name.clone(),
                    sql_type: col.sql_type.clone(),
                    nullable: true,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: Some(format!(
                        "tsql_convert({spec}, json_extract({q_ident}.\"value\", {path}), 0, 0)"
                    )),
                });
            }
            Ok((sql, scope))
        }
        "CHANGETABLE" => lower_changetable_tvf(args, &qual, ctx, outer_scope),
        s if s.starts_with("FN_CDC_GET_ALL_CHANGES_") => {
            if args.len() < 3 {
                return Err(SqlError::invalid_syntax(format!("{} requires (from_lsn, to_lsn, row_filter_option).", name.display())));
            }
            let ci = &name.table_name()["FN_CDC_GET_ALL_CHANGES_".len()..];
            let (ct_phys, _) = pockettsql_catalog::lookup_cdc_capture_instance(ctx.conn, ci)?
                .ok_or_else(|| SqlError::invalid_object(&name.display()))?;
            let ct_meta = ctx
                .find_table_cached("cdc", &format!("{ci}_CT"))?
                .ok_or_else(|| SqlError::invalid_object(&name.display()))?;
            let from_be = lower_expr(&args[0], ctx, outer_scope)?;
            let to_be = lower_expr(&args[1], ctx, outer_scope)?;
            let opt_be = lower_expr(&args[2], ctx, outer_scope)?;
            let q_ident = sqlite_ident(&qual);
            let ct_ident = sqlite_ident(&ct_phys);
            let sql = format!(
                "(SELECT * FROM {ct_ident} \
                  WHERE \"__$start_lsn\" >= ({}) AND \"__$start_lsn\" <= ({}) \
                    AND (LOWER(COALESCE({}, 'all')) = 'all update old' OR \"__$operation\" != 3) \
                  ORDER BY rowid ASC) AS {q_ident}",
                from_be.sql, to_be.sql, opt_be.sql
            );
            let scope = ct_meta
                .columns
                .iter()
                .map(|c| ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: c.name.clone(),
                    physical_name: c.name.clone(),
                    sql_type: c.sql_type.clone(),
                    nullable: c.nullable,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: None,
                })
                .collect();
            Ok((sql, scope))
        }
        "FN_LISTEXTENDEDPROPERTY"
        | "FN_HELPCOLLATIONS"
        | "FN_MAPPED_SYSTEM_ERROR_LIST"
        | "DM_EXEC_SQL_TEXT"
        | "DM_EXEC_QUERY_PLAN"
        | "DM_EXEC_INPUT_BUFFER"
        | "DM_DB_STATS_PROPERTIES"
        | "DM_DB_MISSING_INDEX_COLUMNS"
        | "DM_SQL_REFERENCING_ENTITIES" => {
            let (inner_sql, cols) =
                lower_builtin_catalog_tvf(&fn_upper, args, ctx, outer_scope)?.unwrap();
            let q_ident = sqlite_ident(&qual);
            let sql = format!("({inner_sql}) AS {q_ident}");
            let scope = cols
                .into_iter()
                .map(|(cname, sql_type, nullable)| ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: cname.clone(),
                    physical_name: cname,
                    sql_type,
                    nullable,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: None,
                })
                .collect();
            Ok((sql, scope))
        }
        "DM_EXEC_DESCRIBE_FIRST_RESULT_SET" | "DM_EXEC_DESCRIBE_FIRST_RESULT_SET_FOR_OBJECT" => {
            let (rows, cols) = describe_arguments(&fn_upper, args, ctx)?;
            // The columns belong to the catalog of this moment.
            ctx.has_volatile_sysvar = true;
            let list = cols.iter().enumerate()
                .map(|(i, (cname, _))| format!("value ->> {i} AS {}", sqlite_ident(cname)))
                .collect::<Vec<_>>().join(", ");
            let sql = format!("(SELECT {list} FROM json_each({})) AS {}", sql_text(&rows), sqlite_ident(&qual));
            let scope = cols.into_iter().map(|(cname, sql_type)| ScopeColumn {
                qualifier: Some(qual.clone()),
                display_name: cname.into(),
                physical_name: cname.into(),
                sql_type,
                nullable: true,
                is_identity: false,
                hidden: false,
                rowguid: false,
                computed_sql: None,
            }).collect();
            Ok((sql, scope))
        }
        "DM_DB_INDEX_PHYSICAL_STATS" => {
            for a in args {
                let _ = lower_expr(a, ctx, outer_scope)?;
            }
            let q_ident = sqlite_ident(&qual);
            let cols = [
                ("database_id", SqlType::SmallInt),
                ("object_id", SqlType::Int),
                ("index_id", SqlType::Int),
                ("partition_number", SqlType::Int),
                ("index_type_desc", SqlType::NVarChar(Some(60))),
                ("alloc_unit_type_desc", SqlType::NVarChar(Some(60))),
                ("index_depth", SqlType::TinyInt),
                ("index_level", SqlType::TinyInt),
                ("avg_fragmentation_in_percent", SqlType::Float),
                ("fragment_count", SqlType::BigInt),
                ("avg_fragment_size_in_pages", SqlType::Float),
                ("page_count", SqlType::BigInt),
            ];
            let select_cols: Vec<String> = cols
                .iter()
                .map(|(cname, _)| format!("NULL AS {}", sqlite_ident(cname)))
                .collect();
            let sql = format!("(SELECT {} WHERE 0 = 1) AS {q_ident}", select_cols.join(", "));
            let scope = cols
                .into_iter()
                .map(|(cname, sql_type)| ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: cname.into(),
                    physical_name: cname.into(),
                    sql_type,
                    nullable: true,
                    is_identity: false,
                    hidden: false,
                    rowguid: false,
                    computed_sql: None,
                })
                .collect();
            Ok((sql, scope))
        }
        _ => {
            let tvf_opt = ctx.load_module(name, "IF")?;
            if let Some(m) = tvf_opt
                && let Stmt::CreateFunction(cf) = &m.definition
                && let FunctionKind::InlineTable { query } = &cf.kind
            {
                ctx.has_volatile_sysvar |= m.foreign;
                let subst = inline_arguments(name, &cf.params, args, ctx, outer_scope)?;
                let rewritten = subst_select(query, &subst);
                let sub = lower_select_with_ctx(&rewritten, ctx)?;
                let names: Vec<String> = sub.columns.iter().map(|c| c.name.clone()).collect();
                ctx.record_projection(&qual, &names, &sub.projection_semantics);
                let scope = sub
                    .columns
                    .iter()
                    .map(|c| ScopeColumn {
                        qualifier: Some(qual.clone()),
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
                let sql = format!("({}) AS {}", sub.sql, sqlite_ident(&qual));
                return Ok((sql, scope));
            }
            let mstv_opt = ctx.load_module(name, "TF")?;
            if let Some(m) = mstv_opt
                && let Stmt::CreateFunction(cf) = &m.definition
                && matches!(cf.kind, FunctionKind::MultiStatementTable { .. })
            {
                m.require_local(name)?;
                return lower_mstvf_table_factor(
                    name,
                    &m.meta,
                    cf,
                    args,
                    &qual,
                    ctx,
                    outer_scope,
                );
            }
            Err(SqlError::invalid_object(&name.display()))
        }
    }
}

/// PIVOT over a join cannot show two columns with one name.
fn repeated_column(columns: &[&ScopeColumn], relation: &str) -> Option<SqlError> {
    let repeated = columns.iter().enumerate()
        .find(|(i, c)| columns[..*i].iter().any(|before| before.display_name.same_name(&c.display_name)))?.1;
    Some(SqlError::new(8156, 16, 1, format!(
        "The column '{}' was specified multiple times for '{relation}'.", repeated.display_name)))
}

#[allow(clippy::too_many_arguments)]
fn lower_pivot_factor(
    source: &TableFactor,
    agg_func: &str,
    agg_col: &Expr,
    for_col: &Expr,
    in_values: &[String],
    alias: &Option<String>,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    let (src_sql, src_scope) = lower_table_factor(source, ctx, outer_scope)?;
    let used = |column: &ScopeColumn, by: &Expr| match by {
        Expr::Ident(name) => column.display_name.same_name(name),
        Expr::CompoundIdent(parts) => {
            let mut parts = parts.iter().rev();
            parts.next().is_some_and(|name| column.display_name.same_name(name))
                && parts.next().is_none_or(|q| column.qualifier.as_deref().is_some_and(|own| own.same_name(q)))
        }
        _ => false,
    };
    // Every column that does not resolve has its own error.
    let failures = [agg_col, for_col].map(|column| lower_in(Clause::Select, column, ctx, &src_scope).err());
    let group_cols: Vec<&ScopeColumn> = src_scope
        .iter()
        .filter(|c| !c.hidden && !used(c, for_col) && !used(c, agg_col))
        .collect();
    let qual = alias.clone().unwrap_or_else(|| "__piv".to_string());
    let failures = failures.into_iter().flatten().chain(repeated_column(&group_cols, &qual));
    if let Some(error) = failures.reduce(SqlError::followed_by) {
        return Err(error);
    }
    let mut proj_parts: Vec<String> = Vec::new();
    let mut group_refs: Vec<String> = Vec::new();
    let mut out_scope: Vec<ScopeColumn> = Vec::new();

    for gc in &group_cols {
        let r = gc.sql_ref();
        proj_parts.push(format!("{r} AS {}", sqlite_ident(&gc.display_name)));
        group_refs.push(r);
        out_scope.push(ScopeColumn {
            qualifier: Some(qual.clone()),
            display_name: gc.display_name.clone(),
            physical_name: gc.display_name.clone(),
            sql_type: gc.sql_type.clone(),
            nullable: gc.nullable,
            is_identity: gc.is_identity,
            hidden: gc.hidden,
            rowguid: gc.rowguid,
            computed_sql: None,
        });
    }

    for val in in_values {
        // An aggregate like any other, over the rows of this value only.
        let aggregate = Expr::FunctionCall {
            name: ObjectName::single(agg_func),
            distinct: false,
            args: vec![FunctionArg::Expr(Expr::Case {
                operand: None,
                when_clauses: vec![(Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left: Box::new(for_col.clone()),
                    right: Box::new(Expr::String { value: val.clone(), is_unicode: true }),
                }, agg_col.clone())],
                else_clause: None,
            })],
            within_group: None,
            over: None,
            ignore_nulls: false,
        };
        let quiet = std::mem::replace(&mut ctx.quiet_nulls, true);
        let bound = lower_in(Clause::Select, &aggregate, ctx, &src_scope);
        ctx.quiet_nulls = quiet;
        let bound = bound?;
        proj_parts.push(format!("{} AS {}", bound.sql, sqlite_ident(val)));
        out_scope.push(ScopeColumn {
            qualifier: Some(qual.clone()),
            display_name: val.clone(),
            physical_name: val.clone(),
            sql_type: bound.sql_type,
            nullable: true,
            is_identity: false,
            hidden: false,
            rowguid: false,
            computed_sql: None,
        });
    }

    let group_clause = if group_refs.is_empty() {
        String::new()
    } else {
        format!(" GROUP BY {}", group_refs.join(", "))
    };
    let sql = format!(
        "(SELECT {} FROM {src_sql}{group_clause}) AS {}",
        proj_parts.join(", "),
        sqlite_ident(&qual)
    );
    Ok((sql, out_scope))
}

#[allow(clippy::too_many_arguments)]
fn lower_unpivot_factor(
    source: &TableFactor,
    val_col: &str,
    for_col: &str,
    in_cols: &[String],
    alias: &Option<String>,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    let (src_sql, src_scope) = lower_table_factor(source, ctx, outer_scope)?;
    let keep_cols: Vec<&ScopeColumn> = src_scope
        .iter()
        .filter(|c| !c.hidden && !in_cols.iter().any(|ic| ic.same_name(&c.display_name)))
        .collect();
    let qual = alias.clone().unwrap_or_else(|| "__unpiv".to_string());
    if let Some(error) = repeated_column(&keep_cols, &qual) {
        return Err(error);
    }
    let mut val_type = SqlType::NVarChar(None);
    let mut val_nullable = false;
    let mut branches = Vec::with_capacity(in_cols.len());
    for (i, ic) in in_cols.iter().enumerate() {
        let target_col = src_scope
            .iter()
            .find(|c| c.display_name.same_name(ic))
            .ok_or_else(|| SqlError::invalid_column(ic))?;
        if i == 0 {
            val_type = target_col.sql_type.clone();
        }
        val_nullable |= target_col.nullable;
        let mut proj: Vec<String> = keep_cols
            .iter()
            .map(|kc| format!("{} AS {}", kc.sql_ref(), sqlite_ident(&kc.display_name)))
            .collect();
        let k_idx = ctx.push_param(SqlValue::String(target_col.display_name.clone()));
        proj.push(format!("{} AS {}", target_col.sql_ref(), sqlite_ident(val_col)));
        proj.push(format!("?{k_idx} AS {}", sqlite_ident(for_col)));
        branches.push(format!(
            "SELECT {} FROM {src_sql} WHERE {} IS NOT NULL",
            proj.join(", "),
            target_col.sql_ref()
        ));
    }
    let mut out_scope: Vec<ScopeColumn> = keep_cols
        .into_iter()
        .map(|kc| ScopeColumn {
            qualifier: Some(qual.clone()),
            display_name: kc.display_name.clone(),
            physical_name: kc.display_name.clone(),
            sql_type: kc.sql_type.clone(),
            nullable: kc.nullable,
            is_identity: kc.is_identity,
            hidden: kc.hidden,
            rowguid: kc.rowguid,
            computed_sql: None,
        })
        .collect();
    out_scope.push(ScopeColumn {
        qualifier: Some(qual.clone()),
        display_name: val_col.to_string(),
        physical_name: val_col.to_string(),
        sql_type: val_type,
        nullable: val_nullable,
        is_identity: false,
        hidden: false,
        rowguid: false,
        computed_sql: None,
    });
    out_scope.push(ScopeColumn {
        qualifier: Some(qual.clone()),
        display_name: for_col.to_string(),
        physical_name: for_col.to_string(),
        sql_type: SqlType::NVarChar(Some(128)),
        nullable: true,
        is_identity: false,
        hidden: false,
        rowguid: false,
        computed_sql: None,
    });
    let sql = format!("({}) AS {}", branches.join(" UNION ALL "), sqlite_ident(&qual));
    Ok((sql, out_scope))
}

pub(super) fn select_body_has_into(body: &SetExpr) -> bool {
    match body {
        SetExpr::Query(q) => q.into.is_some(),
        SetExpr::Parenthesized(s) => select_body_has_into(&s.body),
        SetExpr::SetOp { left, right, .. } => {
            select_body_has_into(left) || select_body_has_into(right)
        }
    }
}


fn lower_openjson_tvf(args: &[Expr], with_schema: &[TableFuncCol], qual: &str, ctx: &mut BindContext<'_>, outer_scope: &[ScopeColumn]) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    if ctx.vars.compat_level() < 130 {
        return Err(SqlError::invalid_object("OPENJSON"));
    }
    let mut texts = Vec::with_capacity(args.len());
    for a in args {
        let bound = lower_expr(a, ctx, outer_scope)?;
        texts.push(match bound.sql_type {
            SqlType::Xml => return Err(SqlError::new(257, 16, 3,
                "Implicit conversion from data type xml to nvarchar(max) is not allowed. Use the CONVERT function to run this query.")),
            ref ty if ty.is_binary() => crate::expr::convert_sql(bound.sql, ty, &SqlType::NVarChar(None)),
            _ => bound.sql,
        });
    }
    let mut texts = texts.into_iter();
    let json = texts.next().unwrap_or_else(|| "NULL".into());
    let path = texts.next().unwrap_or_else(|| "'$'".into());
    let q_ident = rowset_ident(qual, ctx);
    let column = |name: &str, physical: String, sql_type: SqlType, nullable: bool| ScopeColumn {
        qualifier: Some(qual.to_owned()),
        display_name: name.to_owned(),
        physical_name: name.to_owned(),
        sql_type,
        nullable,
        is_identity: false,
        hidden: false,
        rowguid: false,
        computed_sql: Some(format!("{q_ident}.\"{physical}\"")),
    };
    if with_schema.is_empty() {
        // The names of JSON properties keep their case.
        ctx.record_projection(qual, &["key".into()], &[ProjectionSemantics {
            collation: Some("Latin1_General_BIN2"), ..Default::default()
        }]);
        let scope = [
            ("key", SqlType::NVarChar(Some(4000)), false),
            ("value", SqlType::NVarChar(None), true),
            ("type", SqlType::TinyInt, false),
        ].into_iter().map(|(name, sql_type, nullable)| column(name, name.to_owned(), sql_type, nullable)).collect();
        return Ok((format!("tsql_openjson({json}, {path}, NULL) AS {q_ident}"), scope));
    }
    let mut scope = Vec::with_capacity(with_schema.len());
    let mut columns = Vec::with_capacity(with_schema.len());
    let mut names = Vec::with_capacity(with_schema.len());
    let mut semantics = Vec::with_capacity(with_schema.len());
    for (at, col) in with_schema.iter().enumerate() {
        let (sql_type, _) = pockettsql_catalog::resolve_sql_type_alias(ctx.conn, &col.sql_type).map_err(|error| match &col.sql_type {
            SqlType::UserDefined(name) if error.number == 2715 =>
                SqlError::new(2715, 16, 14, format!("Column, parameter, or variable #0: Cannot find data type {name}.")),
            _ => error,
        })?;
        if matches!(sql_type, SqlType::Text | SqlType::NText | SqlType::SqlVariant | SqlType::Image) {
            return Err(SqlError::new(13614, 16, 1,
                "TEXT, NTEXT, SQL_VARIANT and IMAGE types cannot be used as column types in OPENJSON function with explicit schema. These types are not supported in WITH clause."));
        }
        if sql_type.is_clr() {
            return Err(SqlError::new(13616, 16, 1,
                "CLR types cannot be used as column types in OPENJSON function with explicit schema. CLR types are not supported in WITH clause."));
        }
        if col.as_json && !matches!(sql_type, SqlType::NVarChar(None) | SqlType::Json) {
            return Err(SqlError::new(13618, 16, 1,
                "AS JSON option can be specified only for column of nvarchar(max) type in WITH clause."));
        }
        let source = SqlType::NVarChar(Some(4000));
        let target = match &sql_type {
            // The server does not fill the text with blanks.
            SqlType::NChar(size) => SqlType::NVarChar(Some(*size)),
            other => other.clone(),
        };
        columns.push(pockettsql_catalog::functions::JsonColumn {
            path: col.path.clone().unwrap_or_else(|| format!("$.\"{}\"", col.name)),
            form: match &sql_type {
                _ if col.as_json => "json".into(),
                SqlType::Binary(size) => format!("binary{size}"),
                SqlType::VarBinary(Some(size)) => format!("binary{size}"),
                SqlType::VarBinary(None) => "binarymax".into(),
                SqlType::RowVersion => "binaryrow".into(),
                _ => String::new(),
            },
            target: target.serialize_spec(),
            source: crate::expr::conversion_source(&source, &target).trim_matches([',', ' ', '\'']).to_owned(),
        });
        let collation = match &col.collation {
            None => None,
            Some(name) => Some(pockettsql_types::canonical_collation_name(name)
                .ok_or_else(|| SqlError::new(448, 16, 1, format!("Invalid collation '{name}'.")))?),
        };
        names.push(col.name.clone());
        semantics.push(ProjectionSemantics { collation, ..Default::default() });
        scope.push(column(&col.name, format!("c{at}"), sql_type, col.nullable));
    }
    ctx.record_projection(qual, &names, &semantics);
    let sql = format!("tsql_openjson({json}, {path}, {}) AS {q_ident}", sql_text(&pockettsql_catalog::functions::json_columns(&columns)));
    Ok((sql, scope))
}


fn lower_changetable_tvf(args: &[Expr], qual: &str, ctx: &mut BindContext<'_>, outer_scope: &[ScopeColumn]) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    if args.len() < 2 {
        return Err(SqlError::invalid_syntax("CHANGETABLE requires (CHANGES table, sync_version)."));
    }
    let tbl_display = match &args[0] {
        Expr::String { value, .. } => value.clone(),
        _ => return Err(SqlError::invalid_syntax("Invalid CHANGETABLE table argument.")),
    };
    let (sch, tbl_name) = match tbl_display.rsplit_once('.') {
        Some((s, t)) => (s.trim_matches(|c| c == '[' || c == ']'), t.trim_matches(|c| c == '[' || c == ']')),
        None => ("dbo", tbl_display.trim_matches(|c| c == '[' || c == ']')),
    };
    let meta = ctx
        .find_table_cached(sch, tbl_name)?
        .ok_or_else(|| SqlError::invalid_object(&tbl_display))?;
    let oid = meta.object_id;
    let ver_be = lower_expr(&args[1], ctx, outer_scope)?;
    let pk_cols: Vec<_> = meta.columns.iter().filter(|c| c.is_primary_key).collect();
    let mut pk_selects = Vec::with_capacity(pk_cols.len());
    let mut scope = vec![
        ScopeColumn {
            qualifier: Some(qual.to_string()),
            display_name: "SYS_CHANGE_VERSION".into(),
            physical_name: "SYS_CHANGE_VERSION".into(),
            sql_type: SqlType::BigInt,
            nullable: false,
            is_identity: false,
            hidden: false,
            rowguid: false,
            computed_sql: None,
        },
        ScopeColumn {
            qualifier: Some(qual.to_string()),
            display_name: "SYS_CHANGE_CREATION_VERSION".into(),
            physical_name: "SYS_CHANGE_CREATION_VERSION".into(),
            sql_type: SqlType::BigInt,
            nullable: true,
            is_identity: false,
            hidden: false,
            rowguid: false,
            computed_sql: None,
        },
        ScopeColumn {
            qualifier: Some(qual.to_string()),
            display_name: "SYS_CHANGE_OPERATION".into(),
            physical_name: "SYS_CHANGE_OPERATION".into(),
            sql_type: SqlType::Char(1),
            nullable: false,
            is_identity: false,
            hidden: false,
            rowguid: false,
            computed_sql: None,
        },
        ScopeColumn {
            qualifier: Some(qual.to_string()),
            display_name: "SYS_CHANGE_COLUMNS".into(),
            physical_name: "SYS_CHANGE_COLUMNS".into(),
            sql_type: SqlType::VarBinary(Some(4100)),
            nullable: true,
            is_identity: false,
            hidden: false,
            rowguid: false,
            computed_sql: None,
        },
        ScopeColumn {
            qualifier: Some(qual.to_string()),
            display_name: "SYS_CHANGE_CONTEXT".into(),
            physical_name: "SYS_CHANGE_CONTEXT".into(),
            sql_type: SqlType::VarBinary(Some(128)),
            nullable: true,
            is_identity: false,
            hidden: false,
            rowguid: false,
            computed_sql: None,
        },
    ];
    for c in &pk_cols {
        let esc_key = c.name.replace('\'', "''");
        let c_ident = sqlite_ident(&c.name);
        pk_selects.push(format!(", json_extract(c.pk_json, '$.{esc_key}') AS {c_ident}"));
        scope.push(ScopeColumn {
            qualifier: Some(qual.to_string()),
            display_name: c.name.clone(),
            physical_name: c.name.clone(),
            sql_type: c.sql_type.clone(),
            nullable: false,
            is_identity: false,
            hidden: false,
            rowguid: false,
            computed_sql: None,
        });
    }
    let ver_sql = &ver_be.sql;
    let q_ident = sqlite_ident(qual);
    let sql = format!(
        "(SELECT \
            MAX(c.change_version) AS \"SYS_CHANGE_VERSION\", \
            MAX(c.creation_version) AS \"SYS_CHANGE_CREATION_VERSION\", \
            CASE \
                WHEN MAX(CASE WHEN c.operation = 'D' THEN c.change_seq ELSE -1 END) >= MAX(c.change_seq) THEN 'D' \
                WHEN MAX(CASE WHEN c.operation = 'I' THEN 1 ELSE 0 END) = 1 THEN 'I' \
                ELSE 'U' \
            END AS \"SYS_CHANGE_OPERATION\", \
            CAST((SELECT c2.changed_cols FROM __sys_ct_changes c2 WHERE c2.object_id = {oid} AND c2.pk_json = c.pk_json AND ({ver_sql} IS NULL OR c2.change_version > ({ver_sql})) ORDER BY c2.change_seq DESC LIMIT 1) AS BLOB) AS \"SYS_CHANGE_COLUMNS\", \
            CAST(NULL AS BLOB) AS \"SYS_CHANGE_CONTEXT\" \
            {} \
          FROM __sys_ct_changes c \
          WHERE c.object_id = {oid} AND ({ver_sql} IS NULL OR c.change_version > ({ver_sql})) \
          GROUP BY c.pk_json \
          ORDER BY MAX(c.change_seq) ASC) AS {q_ident}",
        pk_selects.join("")
    );
    Ok((sql, scope))
}

/// The common type of the arguments of GENERATE_SERIES. The server converts
/// none of them: they need the same type, apart from precision and scale.
fn series_type(arguments: &[crate::expr::BoundExpr]) -> Result<SqlType, SqlError> {
    let clash = |error: SqlError| arguments.iter().fold(error, |error, argument| {
        error.followed_by(SqlError::new(206, 16, 2,
            format!("Operand type clash: {} is incompatible with void type", type_pair::shown(&argument.sql_type))))
    });
    for (at, argument) in (1_u8..).zip(arguments) {
        let ty = &argument.sql_type;
        if !matches!(ty, SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::Null
            | SqlType::Decimal { .. } | SqlType::Numeric { .. })
        {
            return Err(clash(SqlError::new(8116, 16, at, format!(
                "Argument data type {} is invalid for argument {at} of generate_series function.", type_pair::shown(ty)))));
        }
    }
    let mut common = SqlType::Null;
    for (at, argument) in (0_u8..).zip(arguments) {
        let ty = &argument.sql_type;
        if common != SqlType::Null && *ty != SqlType::Null && type_pair::shown(&common) != type_pair::shown(ty) {
            return Err(clash(SqlError::new(5373, 16, at, concat!(
                "All the input parameters should be of the same type. ",
                "Supported types are tinyint, smallint, int, bigint, decimal and numeric."))));
        }
        common = crate::expr::widen_set_type(common, ty);
    }
    Ok(if common == SqlType::Null { SqlType::Int } else { common })
}

fn is_zero(expr: &Expr) -> bool {
    match expr {
        Expr::Float(text) => text.parse::<f64>().is_ok_and(|value| value == 0.0),
        Expr::Unary { expr, .. } => is_zero(expr),
        other => crate::expr::known_int(other) == Some(0),
    }
}

/// The third argument of STRING_SPLIT, a constant 0 or 1.
fn split_ordinal(flag: &Expr, ctx: &mut BindContext<'_>, scope: &[ScopeColumn]) -> Result<bool, SqlError> {
    let bound = lower_expr(flag, ctx, scope)?;
    if !bound.sql_type.is_integer() && !matches!(bound.sql_type, SqlType::Bit | SqlType::Null) {
        return Err(crate::expr::invalid_argument(&bound.sql_type, 2, "string_split"));
    }
    if matches!(flag, Expr::Null) {
        return Ok(false);
    }
    let mut inner = flag;
    while let Expr::Cast { expr, .. } | Expr::Convert { expr, .. } = inner { inner = expr; }
    match crate::expr::known_int(inner) {
        Some(value @ (0 | 1)) => Ok(value == 1),
        Some(value) => Err(SqlError::new(4199, 16, 1, format!("Argument value {value} is invalid for argument 3 of string_split function."))),
        None => Err(SqlError::new(8748, 16, 1,
            "The enable_ordinal argument for STRING_SPLIT only supports constant values (not variables or columns).")),
    }
}
