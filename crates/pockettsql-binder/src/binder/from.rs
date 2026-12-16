use super::*;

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
            combined_outer.extend(ctx.outer_scope.iter().cloned());
            match &j.right {
                TableFactor::Derived {
                    query,
                    alias,
                    columns,
                } => {
                    let (rsql, rscope) =
                        lower_apply_derived(query, alias, columns, ctx, &combined_outer)?;
                    scope.extend(rscope);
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
                    scope.extend(rscope);
                    sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                    continue;
                }
                TableFactor::TableFunction { name, args, alias, .. } => {
                    let fn_upper = name.table_name().to_ascii_uppercase();
                    if fn_upper != "OPENJSON"
                        && fn_upper != "STRING_SPLIT"
                        && fn_upper != "MAX_CONNECTIONS"
                        && fn_upper != "REGEXP_MATCHES"
                        && fn_upper != "REGEXP_SPLIT_TO_TABLE"
                        && !fn_upper.starts_with("CHANGETABLE")
                        && !fn_upper.starts_with("FN_CDC_")
                        && fn_upper != "GENERATE_SERIES"
                        && fn_upper != "OPENXML"
                        && fn_upper != "FN_LISTEXTENDEDPROPERTY"
                        && fn_upper != "DM_DB_INDEX_PHYSICAL_STATS"
                    {
                        let schema = name.schema_name().unwrap_or(ctx.default_schema);
                        let tbl = name.table_name();
                        let tvf_opt = ctx.find_module_cached(schema, tbl, Some("IF"))?.or_else(|| {
                            if name.schema_name().is_none() {
                                ctx.find_module_cached("dbo", tbl, Some("IF")).ok().flatten()
                            } else {
                                None
                            }
                        });
                        if let Some(m) = tvf_opt
                            && let Ok(batch) = pockettsql_parser::parse_batch(&m.definition)
                            && let Some(Stmt::CreateFunction(cf)) = batch.statements.first()
                            && let FunctionKind::InlineTable { query } = &cf.kind
                        {
                            let mut subst = HashMap::new();
                            for (i, p) in cf.params.iter().enumerate() {
                                let arg_e = args
                                    .get(i)
                                    .cloned()
                                    .or_else(|| p.default.clone())
                                    .unwrap_or(Expr::Null);
                                let bound_arg = if matches!(arg_e, Expr::Null) {
                                    arg_e
                                } else {
                                    Expr::Cast {
                                        expr: Box::new(arg_e),
                                        sql_type: p.sql_type.clone(),
                                        is_try: false,
                                    }
                                };
                                subst.insert(p.name.to_ascii_lowercase(), bound_arg);
                            }
                            let rewritten = subst_select(query, &subst);
                            let qual = alias.clone().unwrap_or_else(|| tbl.to_string());
                            let (rsql, rscope) =
                                lower_apply_derived(&rewritten, &qual, &[], ctx, &combined_outer)?;
                            scope.extend(rscope);
                            sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                            continue;
                        }
                        let mstv_opt = ctx.find_module_cached(schema, tbl, Some("TF"))?.or_else(|| {
                            if name.schema_name().is_none() {
                                ctx.find_module_cached("dbo", tbl, Some("TF")).ok().flatten()
                            } else {
                                None
                            }
                        });
                        if let Some(m) = mstv_opt
                            && let Ok(batch) = pockettsql_parser::parse_batch(&m.definition)
                            && let Some(Stmt::CreateFunction(cf)) = batch.statements.first()
                            && matches!(cf.kind, FunctionKind::MultiStatementTable { .. })
                        {
                            let qual = alias.clone().unwrap_or_else(|| tbl.to_string());
                            let (rsql, rscope) = lower_mstvf_table_factor(
                                &m,
                                cf,
                                args,
                                &qual,
                                ctx,
                                &combined_outer,
                            )?;
                            scope.extend(rscope);
                            sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                            continue;
                        }
                        let qual = alias.clone().unwrap_or_else(|| tbl.to_string());
                        if let Some(res) = try_lower_scalar_fn_as_table_factor(
                            name,
                            args,
                            &qual,
                            ctx,
                            &combined_outer,
                        ) {
                            let (rsql, rscope) = res?;
                            scope.extend(rscope);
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
                        scope.extend(rscope);
                        sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                        continue;
                    }
                }
                _ => {}
            }
        }
        let join_kw = match j.join_type {
            JoinType::Inner => "INNER JOIN",
            JoinType::Left => "LEFT JOIN",
            JoinType::Right => "RIGHT JOIN",
            JoinType::Full => "FULL OUTER JOIN",
            JoinType::Cross | JoinType::CrossApply => "CROSS JOIN",
            JoinType::OuterApply => "LEFT JOIN",
        };
        let (rsql, rscope) = lower_table_factor(&j.right, ctx, &scope)?;
        scope.extend(rscope);
        sql.push_str(&format!(" {join_kw} {rsql}"));
        if let Some(on) = &j.on {
            let bon = lower_expr(on, ctx, &scope)?;
            sql.push_str(&format!(" ON {}", bon.sql));
        } else if matches!(j.join_type, JoinType::OuterApply) {
            sql.push_str(" ON 1=1");
        }
    }

    Ok((sql, scope))
}

type TvfColSpec = (String, SqlType, bool);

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
        ctx.record_raw_json_cols(
            alias,
            std::slice::from_ref(&cname),
            &[!fj.without_array_wrapper],
        );
        let inner_sql = format!("SELECT ({}) AS {}", bx.sql, sqlite_ident(&cname));
        return Ok(wrap_inner_subquery_apply(
            &inner_sql,
            &[(cname, SqlType::NVarChar(None), true)],
            alias,
            ctx,
        ));
    }
    let sub = lower_correlated_subquery(query, ctx, outer_scope)?;
    let cols: Vec<TvfColSpec> = sub
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let src_col = if c.name.is_empty() {
                format!("column_{}", i + 1)
            } else {
                c.name.clone()
            };
            (src_col, c.sql_type.clone(), c.nullable)
        })
        .collect();
    let dst_names: Vec<String> = sub
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| columns.get(i).cloned().unwrap_or_else(|| c.name.clone()))
        .collect();
    ctx.record_raw_json_cols(alias, &dst_names, &sub.col_is_raw_json);
    let (sql, mut scope) = wrap_inner_subquery_apply(&sub.sql, &cols, alias, ctx);
    for (sc, dst) in scope.iter_mut().zip(columns.iter()) {
        sc.display_name = dst.clone();
        sc.physical_name = dst.clone();
    }
    Ok((sql, scope))
}

fn wrap_inner_subquery_apply(
    inner_sql: &str,
    cols: &[TvfColSpec],
    alias: &str,
    ctx: &mut BindContext<'_>,
) -> (String, Vec<ScopeColumn>) {
    let q_ident = sqlite_ident(alias);
    let mut pairs = Vec::with_capacity(cols.len());
    let mut scope = Vec::with_capacity(cols.len());
    for (i, (cname, sql_type, _nullable)) in cols.iter().enumerate() {
        let key = format!("c{i}");
        pairs.push(format!("'{key}', tsql_json_safe(__ap_row.{})", sqlite_ident(cname)));
        let path_idx = ctx.push_param(SqlValue::String(format!("$.{key}")));
        let spec_idx = ctx.push_param(SqlValue::String(sql_type.serialize_spec()));
        scope.push(ScopeColumn {
            qualifier: Some(alias.to_string()),
            display_name: cname.clone(),
            physical_name: cname.clone(),
            sql_type: sql_type.clone(),
            nullable: true,
            is_identity: false,
            computed_sql: Some(format!(
                "tsql_convert(?{spec_idx}, tsql_json_unbox(json_extract({q_ident}.\"value\", ?{path_idx})), 0, 0)"
            )),
        });
    }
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
            let rows = [
                ("SQL_Latin1_General_CP1_CI_AS", "Latin1-General, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive for Unicode Data, SQL Server Sort Order 52 on Code Page 1252 for non-Unicode Data"),
                ("SQL_Latin1_General_CP1_CS_AS", "Latin1-General, case-sensitive, accent-sensitive, kanatype-insensitive, width-insensitive for Unicode Data, SQL Server Sort Order 51 on Code Page 1252 for non-Unicode Data"),
                ("SQL_Latin1_General_CP1_CI_AI", "Latin1-General, case-insensitive, accent-insensitive, kanatype-insensitive, width-insensitive for Unicode Data"),
                ("Latin1_General_CI_AS", "Latin1-General, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive"),
                ("Latin1_General_CS_AS", "Latin1-General, case-sensitive, accent-sensitive, kanatype-insensitive, width-insensitive"),
                ("Latin1_General_BIN", "Latin1-General, binary sort"),
                ("Latin1_General_BIN2", "Latin1-General, binary code point comparison sort"),
                ("Latin1_General_100_CI_AS_SC_UTF8", "Latin1-General-100, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive, supplementary characters, UTF8"),
                ("Turkish_CI_AS", "Turkish, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive"),
                ("Turkish_CS_AS", "Turkish, case-sensitive, accent-sensitive, kanatype-insensitive, width-insensitive"),
            ];
            let mut union_parts = Vec::with_capacity(rows.len());
            for (cname, cdesc) in rows {
                let i1 = ctx.push_param(SqlValue::String(cname.into()));
                let i2 = ctx.push_param(SqlValue::String(cdesc.into()));
                union_parts.push(format!("SELECT ?{i1} AS \"name\", ?{i2} AS \"description\""));
            }
            let cols = vec![
                ("name".into(), SqlType::NVarChar(Some(128)), false),
                ("description".into(), SqlType::NVarChar(Some(1000)), false),
            ];
            Ok(Some((union_parts.join(" UNION ALL "), cols)))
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
        _ => Ok(None),
    }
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

fn lower_apply_values(
    rows: &[Vec<Expr>],
    alias: &str,
    columns: &[String],
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    if rows.is_empty() {
        return Err(SqlError::syntax("VALUES clause cannot be empty.", 1));
    }
    let mut row_objs = Vec::with_capacity(rows.len());
    let mut col_types: Vec<(String, SqlType)> = Vec::new();
    for (r_idx, row) in rows.iter().enumerate() {
        let mut kv_pairs = Vec::with_capacity(row.len());
        for (c_idx, expr) in row.iter().enumerate() {
            let be = lower_expr(expr, ctx, outer_scope)?;
            let key = format!("c{c_idx}");
            kv_pairs.push(format!("'{key}', tsql_json_safe({})", be.sql));
            if r_idx == 0 {
                let cname = columns
                    .get(c_idx)
                    .cloned()
                    .unwrap_or_else(|| format!("col_{}", c_idx + 1));
                col_types.push((cname, be.sql_type));
            }
        }
        row_objs.push(format!("json_object({})", kv_pairs.join(", ")));
    }
    let q_ident = sqlite_ident(alias);
    let mut scope = Vec::with_capacity(col_types.len());
    for (i, (cname, sql_type)) in col_types.into_iter().enumerate() {
        let path_idx = ctx.push_param(SqlValue::String(format!("$.c{i}")));
        let spec_idx = ctx.push_param(SqlValue::String(sql_type.serialize_spec()));
        scope.push(ScopeColumn {
            qualifier: Some(alias.to_string()),
            display_name: cname.clone(),
            physical_name: cname,
            sql_type,
            nullable: true,
            is_identity: false,
            computed_sql: Some(format!(
                "tsql_convert(?{spec_idx}, tsql_json_unbox(json_extract({q_ident}.\"value\", ?{path_idx})), 0, 0)"
            )),
        });
    }
    let sql = format!("json_each(json_array({})) AS {q_ident}", row_objs.join(", "));
    Ok((sql, scope))
}

fn try_lower_scalar_fn_as_table_factor(
    name: &ObjectName,
    args: &[Expr],
    qual: &str,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Option<Result<(String, Vec<ScopeColumn>), SqlError>> {
    let schema = name.schema_name().unwrap_or(ctx.default_schema);
    let tbl = name.table_name();
    let is_user_scalar_fn = ctx
        .find_module_cached(schema, tbl, Some("FN"))
        .ok()
        .flatten()
        .is_some()
        || (name.schema_name().is_none()
            && ctx
                .find_module_cached("dbo", tbl, Some("FN"))
                .ok()
                .flatten()
                .is_some());
    let is_builtin_candidate = name.schema_name().is_none()
        || name
            .schema_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("sys") || s.eq_ignore_ascii_case("dbo"));
    if !is_user_scalar_fn && !is_builtin_candidate {
        return None;
    }
    let fn_expr = Expr::FunctionCall {
        name: name.clone(),
        distinct: false,
        args: args.iter().cloned().map(FunctionArg::Expr).collect(),
        within_group: None,
        over: None,
        ignore_nulls: false,
    };
    match lower_expr(&fn_expr, ctx, outer_scope) {
        Ok(be) => {
            let sql = format!("(SELECT {} AS \"col1\") AS {}", be.sql, sqlite_ident(qual));
            let scope = vec![ScopeColumn {
                qualifier: Some(qual.to_string()),
                display_name: String::new(),
                physical_name: "col1".into(),
                sql_type: be.sql_type,
                nullable: be.nullable,
                is_identity: false,
                computed_sql: None,
            }];
            Some(Ok((sql, scope)))
        }
        Err(e) => {
            if is_user_scalar_fn {
                Some(Err(e))
            } else {
                None
            }
        }
    }
}

fn lower_mstvf_table_factor(
    m: &ModuleMeta,
    cf: &pockettsql_parser::CreateFunctionStmt,
    args: &[Expr],
    qual: &str,
    ctx: &mut BindContext<'_>,
    arg_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    let FunctionKind::MultiStatementTable { columns, .. } = &cf.kind else {
        return Err(SqlError::invalid_object(&m.name));
    };
    let mut sql_args = Vec::with_capacity(cf.params.len() + 2);
    let s_idx = ctx.push_param(SqlValue::String(m.schema_name.clone()));
    let n_idx = ctx.push_param(SqlValue::String(m.name.clone()));
    sql_args.push(format!("?{s_idx}"));
    sql_args.push(format!("?{n_idx}"));
    for (i, p) in cf.params.iter().enumerate() {
        let explicit = args.get(i).and_then(|e| match e {
            Expr::Default => None,
            Expr::Ident(s) if s.eq_ignore_ascii_case("DEFAULT") => None,
            other => Some(other),
        });
        if let Some(arg_e) = explicit {
            sql_args.push(lower_expr(arg_e, ctx, arg_scope)?.sql);
        } else if let Some(def_e) = &p.default {
            sql_args.push(lower_expr(def_e, ctx, arg_scope)?.sql);
        } else {
            sql_args.push("NULL".into());
        }
    }
    let q_ident = sqlite_ident(qual);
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
            computed_sql: Some(format!(
                "tsql_json_unbox(json_extract({q_ident}.\"value\", '$[{i}]'))"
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
    match factor {
        TableFactor::Table {
            name,
            system_time,
            tablesample,
            alias,
            ..
        } => {
            if name.parts.len() == 1 {
                let key = name.table_name().to_ascii_lowercase();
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
                            computed_sql: None,
                        })
                        .collect();
                    if let Some(cte_raw) = ctx.ctes_raw_json.get(&key).cloned() {
                        let cte_names: Vec<String> =
                            scope.iter().map(|c| c.display_name.clone()).collect();
                        ctx.record_raw_json_cols(&qual, &cte_names, &cte_raw);
                    }
                    let sql = format!("{} AS {}", sqlite_ident(name.table_name()), sqlite_ident(&qual));
                    return Ok((sql, scope));
                }
            }

            match ctx.resolve_table_or_view(name) {
                Ok((phys, cols, meta_opt)) => {
                    let qual = alias
                        .clone()
                        .unwrap_or_else(|| name.table_name().to_string());
                    let temporal_opt = if system_time.is_some()
                        && let Some(meta) = &meta_opt
                    {
                        ctx.find_temporal_meta_cached(meta.object_id)?
                    } else {
                        None
                    };
                    if let Some(meta) = meta_opt {
                        ctx.table_aliases.push((qual.clone(), meta));
                    }
                    let sql = if let (Some(st_clause), Some(tm)) = (system_time, temporal_opt) {
                        let hist_ident = sqlite_ident(&tm.history_physical_name);
                        let sc = sqlite_ident(&tm.start_col);
                        let ec = sqlite_ident(&tm.end_col);
                        let col_list: Vec<String> =
                            cols.iter().map(|c| sqlite_ident(&c.name)).collect();
                        let col_csv = col_list.join(", ");
                        let union_src = format!(
                            "(SELECT {col_csv} FROM {phys} UNION ALL SELECT {col_csv} FROM {hist_ident})"
                        );
                        let pred = match st_clause {
                            pockettsql_parser::SystemTimeClause::All => "1 = 1".to_string(),
                            pockettsql_parser::SystemTimeClause::AsOf(e) => {
                                let eb = lower_expr(e, ctx, outer_scope)?;
                                format!("({sc} <= {} AND {} < {ec})", eb.sql, eb.sql)
                            }
                            pockettsql_parser::SystemTimeClause::FromTo(s, e) => {
                                let sb = lower_expr(s, ctx, outer_scope)?;
                                let eb = lower_expr(e, ctx, outer_scope)?;
                                format!("({sc} < {} AND {ec} > {})", eb.sql, sb.sql)
                            }
                            pockettsql_parser::SystemTimeClause::Between(s, e) => {
                                let sb = lower_expr(s, ctx, outer_scope)?;
                                let eb = lower_expr(e, ctx, outer_scope)?;
                                format!("({sc} <= {} AND {ec} > {})", eb.sql, sb.sql)
                            }
                            pockettsql_parser::SystemTimeClause::ContainedIn(s, e) => {
                                let sb = lower_expr(s, ctx, outer_scope)?;
                                let eb = lower_expr(e, ctx, outer_scope)?;
                                format!("({sc} >= {} AND {ec} <= {})", sb.sql, eb.sql)
                            }
                        };
                        format!(
                            "(SELECT {col_csv} FROM {union_src} WHERE {pred}) AS {}",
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
                        let sub_sql = if ts.is_percent {
                            format!(
                                "(SELECT {col_csv} FROM {phys} WHERE tsql_tablesample_keep(rowid, {val_sql}, 1, {seed_sql}) = 1)"
                            )
                        } else {
                            format!(
                                "(SELECT {col_csv} FROM {phys} ORDER BY tsql_tablesample_keep(rowid, 0, 0, {seed_sql}), rowid LIMIT CAST(({val_sql}) AS INTEGER))"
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
                            is_identity: c.is_identity,
                            computed_sql: None,
                        })
                        .collect();
                    Ok((sql, scope))
                }
                Err(orig_err) => {
                    // Check user-defined VIEW in __sys_modules (following synonyms if any)
                    let view_obj = ctx.resolve_synonym_target(name)?.unwrap_or_else(|| name.clone());
                    let schema = view_obj.schema_name().unwrap_or(ctx.default_schema);
                    let tbl = view_obj.table_name();
                    let mod_opt = ctx.find_module_cached(schema, tbl, Some("V"))?.or_else(|| {
                        if view_obj.schema_name().is_none() {
                            ctx.find_module_cached("dbo", tbl, Some("V"))
                                .ok()
                                .flatten()
                        } else {
                            None
                        }
                    });
                    let Some(m) = mod_opt else {
                        if view_obj.schema_name().is_none()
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
                                    computed_sql: None,
                                })
                                .collect();
                            return Ok((sql, scope));
                        }
                        return Err(orig_err);
                    };
                    let batch = pockettsql_parser::parse_batch(&m.definition)?;
                    let Some(pockettsql_parser::Stmt::CreateView(cv)) = batch.statements.first() else {
                        return Err(orig_err);
                    };
                    let prev_force = ctx.force_column_aliases;
                    ctx.force_column_aliases = true;
                    let sub_res = lower_select_with_ctx(&cv.query, ctx);
                    ctx.force_column_aliases = prev_force;
                    let sub = sub_res?;
                    let qual = alias.clone().unwrap_or_else(|| tbl.to_string());
                    let view_col_names: Vec<String> = sub
                        .columns
                        .iter()
                        .enumerate()
                        .map(|(i, c)| cv.columns.get(i).cloned().unwrap_or_else(|| c.name.clone()))
                        .collect();
                    ctx.record_raw_json_cols(&qual, &view_col_names, &sub.col_is_raw_json);
                    let scope = sub
                        .columns
                        .iter()
                        .enumerate()
                        .map(|(i, c)| {
                            let cname = cv.columns.get(i).cloned().unwrap_or_else(|| c.name.clone());
                            ScopeColumn {
                                qualifier: Some(qual.clone()),
                                display_name: cname,
                                physical_name: c.name.clone(),
                                sql_type: c.sql_type.clone(),
                                nullable: c.nullable,
                                is_identity: c.is_identity,
                                computed_sql: None,
                            }
                        })
                        .collect();
                    let sql = format!("({}) AS {}", sub.sql, sqlite_ident(&qual));
                    Ok((sql, scope))
                }
            }
        }
        TableFactor::Derived {
            query,
            alias,
            columns,
        } => {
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
                    qualifier: Some(alias.clone()),
                    display_name: cname.clone(),
                    physical_name: cname,
                    sql_type: SqlType::NVarChar(None),
                    nullable: true,
                    is_identity: false,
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
                ctx.record_raw_json_cols(
                    alias,
                    std::slice::from_ref(&cname),
                    &[!fj.without_array_wrapper],
                );
                let sql = format!(
                    "(SELECT ({}) AS {}) AS {}",
                    bx.sql,
                    sqlite_ident(&cname),
                    sqlite_ident(alias)
                );
                let scope = vec![ScopeColumn {
                    qualifier: Some(alias.clone()),
                    display_name: cname.clone(),
                    physical_name: cname,
                    sql_type: SqlType::NVarChar(None),
                    nullable: true,
                    is_identity: false,
                    computed_sql: None,
                }];
                return Ok((sql, scope));
            }
            let prev_force = ctx.force_column_aliases;
            ctx.force_column_aliases = true;
            let sub_res = lower_select_with_ctx(query, ctx);
            ctx.force_column_aliases = prev_force;
            let sub = sub_res?;
            if !columns.is_empty() {
                let dst_names: Vec<String> = sub
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| columns.get(i).cloned().unwrap_or_else(|| c.name.clone()))
                    .collect();
                ctx.record_raw_json_cols(alias, &dst_names, &sub.col_is_raw_json);
                let mut proj_parts = Vec::with_capacity(sub.columns.len());
                let mut scope = Vec::with_capacity(sub.columns.len());
                for (i, c) in sub.columns.iter().enumerate() {
                    let dst = columns.get(i).cloned().unwrap_or_else(|| c.name.clone());
                    proj_parts.push(format!(
                        "__d.{} AS {}",
                        sqlite_ident(&c.name),
                        sqlite_ident(&dst)
                    ));
                    scope.push(ScopeColumn {
                        qualifier: Some(alias.clone()),
                        display_name: dst.clone(),
                        physical_name: dst,
                        sql_type: c.sql_type.clone(),
                        nullable: c.nullable,
                        is_identity: c.is_identity,
                        computed_sql: None,
                    });
                }
                let sql = format!(
                    "(SELECT {} FROM ({}) AS __d) AS {}",
                    proj_parts.join(", "),
                    sub.sql,
                    sqlite_ident(alias)
                );
                Ok((sql, scope))
            } else {
                let col_names: Vec<String> = sub.columns.iter().map(|c| c.name.clone()).collect();
                ctx.record_raw_json_cols(alias, &col_names, &sub.col_is_raw_json);
                let scope = sub
                    .columns
                    .iter()
                    .map(|c| ScopeColumn {
                        qualifier: Some(alias.clone()),
                        display_name: c.name.clone(),
                        physical_name: c.name.clone(),
                        sql_type: c.sql_type.clone(),
                        nullable: c.nullable,
                        is_identity: c.is_identity,
                        computed_sql: None,
                    })
                    .collect();
                let sql = format!("({}) AS {}", sub.sql, sqlite_ident(alias));
                Ok((sql, scope))
            }
        }
        TableFactor::Values {
            rows,
            alias,
            columns,
        } => {
            if rows.is_empty() {
                return Err(SqlError::syntax("VALUES clause cannot be empty.", 1));
            }
            let mut combined_scope = outer_scope.to_vec();
            combined_scope.extend(ctx.outer_scope.iter().cloned());
            let mut row_selects = Vec::with_capacity(rows.len());
            let mut col_types = Vec::new();
            for (r_idx, row) in rows.iter().enumerate() {
                let mut proj = Vec::with_capacity(row.len());
                for (c_idx, expr) in row.iter().enumerate() {
                    let be = lower_expr(expr, ctx, &combined_scope)?;
                    if r_idx == 0 {
                        let cname = columns
                            .get(c_idx)
                            .cloned()
                            .unwrap_or_else(|| format!("col_{}", c_idx + 1));
                        col_types.push((cname.clone(), be.sql_type, be.nullable));
                        proj.push(format!("{} AS {}", be.sql, sqlite_ident(&cname)));
                    } else {
                        proj.push(be.sql);
                    }
                }
                row_selects.push(format!("SELECT {}", proj.join(", ")));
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
        } => {
            let fn_upper = name.table_name().to_ascii_uppercase();
            let qual = alias
                .clone()
                .unwrap_or_else(|| name.table_name().to_string());
            match fn_upper.as_str() {
                "OPENJSON" => {
                    if ctx.vars.compat_level() < 130 {
                        return Err(SqlError::invalid_object("OPENJSON"));
                    }
                    if args.is_empty() {
                        return Err(SqlError::syntax("OPENJSON requires at least 1 argument.", 1));
                    }
                    let mut lowered_args = Vec::with_capacity(args.len());
                    for a in args {
                        lowered_args.push(lower_expr(a, ctx, outer_scope)?.sql);
                    }
                    let q_ident = sqlite_ident(&qual);
                    if with_schema.is_empty() {
                        let sql = format!(
                            "json_each(tsql_openjson_raw({})) AS {q_ident}",
                            lowered_args.join(", "),
                        );
                        let scope = vec![
                            ScopeColumn {
                                qualifier: Some(qual.clone()),
                                display_name: "key".into(),
                                physical_name: "key".into(),
                                sql_type: SqlType::NVarChar(Some(4000)),
                                nullable: true,
                                is_identity: false,
                                computed_sql: Some(format!("CAST({q_ident}.\"key\" AS TEXT)")),
                            },
                            ScopeColumn {
                                qualifier: Some(qual.clone()),
                                display_name: "value".into(),
                                physical_name: "value".into(),
                                sql_type: SqlType::NVarChar(None),
                                nullable: true,
                                is_identity: false,
                                computed_sql: Some(format!(
                                    "CASE {q_ident}.\"type\" WHEN 'true' THEN 'true' WHEN 'false' THEN 'false' ELSE CAST({q_ident}.\"value\" AS TEXT) END"
                                )),
                            },
                            ScopeColumn {
                                qualifier: Some(qual),
                                display_name: "type".into(),
                                physical_name: "type".into(),
                                sql_type: SqlType::TinyInt,
                                nullable: false,
                                is_identity: false,
                                computed_sql: Some(format!(
                                    "CASE {q_ident}.\"type\" WHEN 'null' THEN 0 WHEN 'text' THEN 1 WHEN 'integer' THEN 2 WHEN 'real' THEN 2 WHEN 'true' THEN 3 WHEN 'false' THEN 3 WHEN 'array' THEN 4 WHEN 'object' THEN 5 ELSE 1 END"
                                )),
                            },
                        ];
                        Ok((sql, scope))
                    } else {
                        let mut scope = Vec::with_capacity(with_schema.len());
                        for col in with_schema {
                            if col.as_json
                                && !matches!(col.sql_type, SqlType::NVarChar(None) | SqlType::Json)
                            {
                                return Err(SqlError::new(
                                    13618,
                                    16,
                                    1,
                                    "AS JSON option can be specified only for column of nvarchar(max) type in WITH clause.",
                                ));
                            }
                            let jpath = col
                                .path
                                .clone()
                                .unwrap_or_else(|| format!("$.{}", col.name));
                            let path_idx = ctx.push_param(SqlValue::String(jpath));
                            let spec_idx =
                                ctx.push_param(SqlValue::String(col.sql_type.serialize_spec()));
                            let as_json_flag = if col.as_json { 1 } else { 0 };
                            let computed_sql = format!(
                                "tsql_openjson_col({q_ident}.\"value\", {q_ident}.\"type\", ?{path_idx}, ?{spec_idx}, {as_json_flag})"
                            );
                            scope.push(ScopeColumn {
                                qualifier: Some(qual.clone()),
                                display_name: col.name.clone(),
                                physical_name: col.name.clone(),
                                sql_type: col.sql_type.clone(),
                                nullable: true,
                                is_identity: false,
                                computed_sql: Some(computed_sql),
                            });
                        }
                        let sql = format!(
                            "json_each(tsql_openjson_iter({})) AS {q_ident}",
                            lowered_args.join(", "),
                        );
                        Ok((sql, scope))
                    }
                }
                "STRING_SPLIT" => {
                    if args.len() < 2 {
                        return Err(SqlError::syntax(
                            "STRING_SPLIT requires string and separator arguments.",
                            1,
                        ));
                    }
                    if args.len() >= 3 && ctx.vars.compat_level() < 160 {
                        return Err(SqlError::new(
                            8144,
                            16,
                            10,
                            "Procedure or function STRING_SPLIT has too many arguments specified.",
                        ));
                    }
                    let s_sql = lower_expr(&args[0], ctx, outer_scope)?.sql;
                    let sep_sql = lower_expr(&args[1], ctx, outer_scope)?.sql;
                    let call_sql = if let Some(ord_arg) = args.get(2) {
                        let ord_sql = lower_expr(ord_arg, ctx, outer_scope)?.sql;
                        format!("tsql_split_json({s_sql}, {sep_sql}, {ord_sql})")
                    } else {
                        format!("tsql_split_json({s_sql}, {sep_sql})")
                    };
                    let q_ident = sqlite_ident(&qual);
                    let sql = format!("json_each({call_sql}) AS {q_ident}");
                    let scope = vec![
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "value".into(),
                            physical_name: "value".into(),
                            sql_type: SqlType::NVarChar(None),
                            nullable: false,
                            is_identity: false,
                            computed_sql: Some(format!("CAST({q_ident}.\"value\" AS TEXT)")),
                        },
                        ScopeColumn {
                            qualifier: Some(qual),
                            display_name: "ordinal".into(),
                            physical_name: "ordinal".into(),
                            sql_type: SqlType::BigInt,
                            nullable: false,
                            is_identity: false,
                            computed_sql: Some(format!("(CAST({q_ident}.\"key\" AS INTEGER) + 1)")),
                        },
                    ];
                    Ok((sql, scope))
                }
                "MAX_CONNECTIONS" => {
                    let q_ident = sqlite_ident(&qual);
                    let sql = format!("(SELECT 32767 AS max_connections) AS {q_ident}");
                    let scope = vec![ScopeColumn {
                        qualifier: Some(qual),
                        display_name: "max_connections".into(),
                        physical_name: "max_connections".into(),
                        sql_type: SqlType::Int,
                        nullable: false,
                        is_identity: false,
                        computed_sql: None,
                    }];
                    Ok((sql, scope))
                }
                "REGEXP_MATCHES" => {
                    if ctx.vars.compat_level() < 170 {
                        return Err(SqlError::invalid_object("REGEXP_MATCHES"));
                    }
                    if args.len() < 2 {
                        return Err(SqlError::syntax(
                            "REGEXP_MATCHES requires string and pattern arguments.",
                            1,
                        ));
                    }
                    let mut l_args = Vec::with_capacity(args.len());
                    for a in args {
                        l_args.push(lower_expr(a, ctx, outer_scope)?.sql);
                    }
                    let q_ident = sqlite_ident(&qual);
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
                            computed_sql: Some(format!("CAST(json_extract({q_ident}.\"value\", '$.match_id') AS INTEGER)")),
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "start_position".into(),
                            physical_name: "start_position".into(),
                            sql_type: SqlType::Int,
                            nullable: false,
                            is_identity: false,
                            computed_sql: Some(format!("CAST(json_extract({q_ident}.\"value\", '$.start_position') AS INTEGER)")),
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "end_position".into(),
                            physical_name: "end_position".into(),
                            sql_type: SqlType::Int,
                            nullable: false,
                            is_identity: false,
                            computed_sql: Some(format!("CAST(json_extract({q_ident}.\"value\", '$.end_position') AS INTEGER)")),
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "match_value".into(),
                            physical_name: "match_value".into(),
                            sql_type: SqlType::NVarChar(None),
                            nullable: true,
                            is_identity: false,
                            computed_sql: Some(format!("json_extract({q_ident}.\"value\", '$.match_value')")),
                        },
                        ScopeColumn {
                            qualifier: Some(qual),
                            display_name: "substring_matches".into(),
                            physical_name: "substring_matches".into(),
                            sql_type: SqlType::NVarChar(None),
                            nullable: true,
                            is_identity: false,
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
                        return Err(SqlError::syntax(
                            "REGEXP_SPLIT_TO_TABLE requires string and pattern arguments.",
                            1,
                        ));
                    }
                    let mut l_args = Vec::with_capacity(args.len());
                    for a in args {
                        l_args.push(lower_expr(a, ctx, outer_scope)?.sql);
                    }
                    let q_ident = sqlite_ident(&qual);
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
                            computed_sql: Some(format!("json_extract({q_ident}.\"value\", '$.value')")),
                        },
                        ScopeColumn {
                            qualifier: Some(qual),
                            display_name: "ordinal".into(),
                            physical_name: "ordinal".into(),
                            sql_type: SqlType::BigInt,
                            nullable: false,
                            is_identity: false,
                            computed_sql: Some(format!("CAST(json_extract({q_ident}.\"value\", '$.ordinal') AS INTEGER)")),
                        },
                    ];
                    Ok((sql, scope))
                }
                "GENERATE_SERIES" => {
                    if ctx.vars.compat_level() < 160 {
                        return Err(SqlError::invalid_object("GENERATE_SERIES"));
                    }
                    if args.len() < 2 || args.len() > 3 {
                        return Err(SqlError::new(
                            8144,
                            16,
                            10,
                            "Procedure or function GENERATE_SERIES has wrong number of arguments specified.",
                        ));
                    }
                    let b_start = lower_expr(&args[0], ctx, outer_scope)?;
                    let b_stop = lower_expr(&args[1], ctx, outer_scope)?;
                    let b_step = if let Some(s) = args.get(2) {
                        Some(lower_expr(s, ctx, outer_scope)?)
                    } else {
                        None
                    };
                    let val_ty = if matches!(b_start.sql_type, SqlType::Decimal { .. }) {
                        b_start.sql_type.clone()
                    } else if matches!(b_stop.sql_type, SqlType::Decimal { .. }) {
                        b_stop.sql_type.clone()
                    } else if matches!(b_start.sql_type, SqlType::Float | SqlType::Real)
                        || matches!(b_stop.sql_type, SqlType::Float | SqlType::Real)
                    {
                        SqlType::Float
                    } else if matches!(b_start.sql_type, SqlType::BigInt)
                        || matches!(b_stop.sql_type, SqlType::BigInt)
                    {
                        SqlType::BigInt
                    } else {
                        SqlType::Int
                    };
                    let use_dec = matches!(val_ty, SqlType::Decimal { .. });
                    let step_sql = match &b_step {
                        Some(bs) => bs.sql.clone(),
                        None => format!("(CASE WHEN ({}) <= ({}) THEN 1 ELSE -1 END)", b_start.sql, b_stop.sql),
                    };
                    let q_ident = sqlite_ident(&qual);
                    let cte_sql = if use_dec {
                        format!(
                            "(WITH RECURSIVE __gs(value, stop_v, step_v) AS (\
                             SELECT ({s}), ({e}), ({st}) WHERE (tsql_dec_cmp(({st}), 0) > 0 AND tsql_dec_cmp(({s}), ({e})) <= 0) OR (tsql_dec_cmp(({st}), 0) < 0 AND tsql_dec_cmp(({s}), ({e})) >= 0) \
                             UNION ALL \
                             SELECT tsql_dec_add(value, step_v), stop_v, step_v FROM __gs WHERE (tsql_dec_cmp(step_v, 0) > 0 AND tsql_dec_cmp(tsql_dec_add(value, step_v), stop_v) <= 0) OR (tsql_dec_cmp(step_v, 0) < 0 AND tsql_dec_cmp(tsql_dec_add(value, step_v), stop_v) >= 0)\
                             ) SELECT value FROM __gs) AS {q_ident}",
                            s = b_start.sql,
                            e = b_stop.sql,
                            st = step_sql,
                        )
                    } else {
                        format!(
                            "(WITH RECURSIVE __gs(value, stop_v, step_v) AS (\
                             SELECT ({s}), ({e}), ({st}) WHERE ((({st}) > 0 AND ({s}) <= ({e})) OR (({st}) < 0 AND ({s}) >= ({e}))) \
                             UNION ALL \
                             SELECT value + step_v, stop_v, step_v FROM __gs WHERE (step_v > 0 AND value + step_v <= stop_v) OR (step_v < 0 AND value + step_v >= stop_v)\
                             ) SELECT value FROM __gs) AS {q_ident}",
                            s = b_start.sql,
                            e = b_stop.sql,
                            st = step_sql,
                        )
                    };
                    let scope = vec![ScopeColumn {
                        qualifier: Some(qual),
                        display_name: "value".into(),
                        physical_name: "value".into(),
                        sql_type: val_ty,
                        nullable: false,
                        is_identity: false,
                        computed_sql: None,
                    }];
                    Ok((cte_sql, scope))
                }
                "CONTAINSTABLE" | "FREETEXTTABLE" => {
                    if args.len() < 3 {
                        return Err(SqlError::syntax(
                            format!("{fn_upper} requires (table, column, search_condition)."),
                            1,
                        ));
                    }
                    let tbl_obj = match &args[0] {
                        Expr::Ident(s) => ObjectName::single(s.clone()),
                        Expr::CompoundIdent(parts) => ObjectName { parts: parts.clone() },
                        _ => return Err(SqlError::syntax("First argument to fulltext table must be table name.", 1)),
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
                    let q_ident = sqlite_ident(&qual);
                    let sql = format!(
                        "(SELECT t.{pk_ident} AS \"KEY\", CAST(ROUND(-bm25({fts_ident}) * 100.0) AS INTEGER) AS \"RANK\" FROM {fts_ident} JOIN {phys_ident} AS t ON t.rowid = {fts_ident}.rowid WHERE {fts_ident} MATCH {match_expr} ORDER BY bm25({fts_ident}) ASC{limit_clause}) AS {q_ident}"
                    );
                    let scope = vec![
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "KEY".into(),
                            physical_name: "KEY".into(),
                            sql_type: pk_col.sql_type.clone(),
                            nullable: false,
                            is_identity: false,
                            computed_sql: None,
                        },
                        ScopeColumn {
                            qualifier: Some(qual),
                            display_name: "RANK".into(),
                            physical_name: "RANK".into(),
                            sql_type: SqlType::Int,
                            nullable: false,
                            is_identity: false,
                            computed_sql: None,
                        },
                    ];
                    Ok((sql, scope))
                }
                "OPENXML" => {
                    if args.len() < 2 {
                        return Err(SqlError::syntax("OPENXML requires (@idoc, rowpattern [, flags]).", 1));
                    }
                    let handle_i32 = match &args[0] {
                        Expr::Var(v) => ctx
                            .vars
                            .get_var(v)
                            .and_then(|(_, val)| val.as_i64().ok().flatten())
                            .unwrap_or(0) as i32,
                        Expr::Int(s) => s.parse::<i32>().unwrap_or(0),
                        _ => 0,
                    };
                    let xml_doc = ctx.vars.get_xml_doc(handle_i32).ok_or_else(|| {
                        SqlError::internal(format!("Invalid XML document handle {handle_i32}."))
                    })?;
                    let xml_idx = ctx.push_param(SqlValue::String(xml_doc));
                    let pat_be = lower_expr(&args[1], ctx, outer_scope)?;
                    let flags_sql = if let Some(fe) = args.get(2) {
                        lower_expr(fe, ctx, outer_scope)?.sql
                    } else {
                        "1".into()
                    };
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
                    let q_ident = sqlite_ident(&qual);
                    let sql = format!(
                        "json_each(tsql_openxml_json(?{xml_idx}, {}, {flags_sql}, ?{specs_idx})) AS {q_ident}",
                        pat_be.sql
                    );
                    let mut scope = Vec::with_capacity(with_schema.len());
                    for col in with_schema {
                        let jpath = format!("$.{}", col.name);
                        let path_idx = ctx.push_param(SqlValue::String(jpath));
                        let spec_idx = ctx.push_param(SqlValue::String(col.sql_type.serialize_spec()));
                        scope.push(ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: col.name.clone(),
                            physical_name: col.name.clone(),
                            sql_type: col.sql_type.clone(),
                            nullable: true,
                            is_identity: false,
                            computed_sql: Some(format!(
                                "tsql_convert(?{spec_idx}, json_extract({q_ident}.\"value\", ?{path_idx}), 0, 0)"
                            )),
                        });
                    }
                    Ok((sql, scope))
                }
                "CHANGETABLE" => {
                    if args.len() < 2 {
                        return Err(SqlError::syntax("CHANGETABLE requires (CHANGES table, sync_version).", 1));
                    }
                    let tbl_display = match &args[0] {
                        Expr::String { value, .. } => value.clone(),
                        _ => return Err(SqlError::syntax("Invalid CHANGETABLE table argument.", 1)),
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
                            qualifier: Some(qual.clone()),
                            display_name: "SYS_CHANGE_VERSION".into(),
                            physical_name: "SYS_CHANGE_VERSION".into(),
                            sql_type: SqlType::BigInt,
                            nullable: false,
                            is_identity: false,
                            computed_sql: None,
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "SYS_CHANGE_CREATION_VERSION".into(),
                            physical_name: "SYS_CHANGE_CREATION_VERSION".into(),
                            sql_type: SqlType::BigInt,
                            nullable: true,
                            is_identity: false,
                            computed_sql: None,
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "SYS_CHANGE_OPERATION".into(),
                            physical_name: "SYS_CHANGE_OPERATION".into(),
                            sql_type: SqlType::Char(1),
                            nullable: false,
                            is_identity: false,
                            computed_sql: None,
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "SYS_CHANGE_COLUMNS".into(),
                            physical_name: "SYS_CHANGE_COLUMNS".into(),
                            sql_type: SqlType::VarBinary(Some(4100)),
                            nullable: true,
                            is_identity: false,
                            computed_sql: None,
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "SYS_CHANGE_CONTEXT".into(),
                            physical_name: "SYS_CHANGE_CONTEXT".into(),
                            sql_type: SqlType::VarBinary(Some(128)),
                            nullable: true,
                            is_identity: false,
                            computed_sql: None,
                        },
                    ];
                    for c in &pk_cols {
                        let esc_key = c.name.replace('\'', "''");
                        let c_ident = sqlite_ident(&c.name);
                        pk_selects.push(format!(", json_extract(c.pk_json, '$.{esc_key}') AS {c_ident}"));
                        scope.push(ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: c.name.clone(),
                            physical_name: c.name.clone(),
                            sql_type: c.sql_type.clone(),
                            nullable: false,
                            is_identity: false,
                            computed_sql: None,
                        });
                    }
                    let ver_sql = &ver_be.sql;
                    let q_ident = sqlite_ident(&qual);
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
                s if s.starts_with("FN_CDC_GET_ALL_CHANGES_") => {
                    if args.len() < 3 {
                        return Err(SqlError::syntax(
                            format!("{} requires (from_lsn, to_lsn, row_filter_option).", name.display()),
                            1,
                        ));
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
                            computed_sql: None,
                        })
                        .collect();
                    Ok((sql, scope))
                }
                "FN_LISTEXTENDEDPROPERTY"
                | "FN_HELPCOLLATIONS"
                | "FN_MAPPED_SYSTEM_ERROR_LIST" => {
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
                            computed_sql: None,
                        })
                        .collect();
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
                            computed_sql: None,
                        })
                        .collect();
                    Ok((sql, scope))
                }
                _ => {
                    let schema = name.schema_name().unwrap_or(ctx.default_schema);
                    let tbl = name.table_name();
                    let tvf_opt = ctx.find_module_cached(schema, tbl, Some("IF"))?.or_else(|| {
                        if name.schema_name().is_none() {
                            ctx.find_module_cached("dbo", tbl, Some("IF")).ok().flatten()
                        } else {
                            None
                        }
                    });
                    if let Some(m) = tvf_opt
                        && let Ok(batch) = pockettsql_parser::parse_batch(&m.definition)
                        && let Some(Stmt::CreateFunction(cf)) = batch.statements.first()
                        && let FunctionKind::InlineTable { query } = &cf.kind
                    {
                        let mut subst = HashMap::new();
                        for (i, p) in cf.params.iter().enumerate() {
                            let arg_e = args.get(i).cloned().or_else(|| p.default.clone()).unwrap_or(Expr::Null);
                            let bound_arg = if matches!(arg_e, Expr::Null) {
                                arg_e
                            } else {
                                Expr::Cast {
                                    expr: Box::new(arg_e),
                                    sql_type: p.sql_type.clone(),
                                    is_try: false,
                                }
                            };
                            subst.insert(p.name.to_ascii_lowercase(), bound_arg);
                        }
                        let rewritten = subst_select(query, &subst);
                        let sub = lower_select_with_ctx(&rewritten, ctx)?;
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
                                computed_sql: None,
                            })
                            .collect();
                        let sql = format!("({}) AS {}", sub.sql, sqlite_ident(&qual));
                        return Ok((sql, scope));
                    }
                    let mstv_opt = ctx.find_module_cached(schema, tbl, Some("TF"))?.or_else(|| {
                        if name.schema_name().is_none() {
                            ctx.find_module_cached("dbo", tbl, Some("TF")).ok().flatten()
                        } else {
                            None
                        }
                    });
                    if let Some(m) = mstv_opt
                        && let Ok(batch) = pockettsql_parser::parse_batch(&m.definition)
                        && let Some(Stmt::CreateFunction(cf)) = batch.statements.first()
                        && matches!(cf.kind, FunctionKind::MultiStatementTable { .. })
                    {
                        let mut combined_arg_scope = outer_scope.to_vec();
                        combined_arg_scope.extend(ctx.outer_scope.iter().cloned());
                        return lower_mstvf_table_factor(
                            &m,
                            cf,
                            args,
                            &qual,
                            ctx,
                            &combined_arg_scope,
                        );
                    }
                    if let Some(res) = try_lower_scalar_fn_as_table_factor(
                        name,
                        args,
                        &qual,
                        ctx,
                        outer_scope,
                    ) {
                        return res;
                    }
                    Err(SqlError::invalid_object(&name.display()))
                }
            }
        }
        TableFactor::XmlNodes {
            source,
            xpath,
            alias,
            col_alias,
        } => {
            let src_be = lower_expr(source, ctx, outer_scope)?;
            let xp_be = lower_expr(xpath, ctx, outer_scope)?;
            let q_ident = sqlite_ident(alias);
            let sql = format!(
                "json_each(tsql_xml_nodes_json({}, {})) AS {q_ident}",
                src_be.sql, xp_be.sql
            );
            let scope = vec![ScopeColumn {
                qualifier: Some(alias.clone()),
                display_name: col_alias.clone(),
                physical_name: "value".into(),
                sql_type: SqlType::Xml,
                nullable: false,
                is_identity: false,
                computed_sql: Some(format!("CAST({q_ident}.\"value\" AS TEXT)")),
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
        } => {
            let (src_sql, src_scope) = lower_table_factor(source, ctx, outer_scope)?;
            let agg_ident_name = match agg_col {
                Expr::Ident(id) => Some(id.as_str()),
                Expr::CompoundIdent(p) => p.last().map(|s| s.as_str()),
                _ => None,
            };
            let group_cols: Vec<&ScopeColumn> = src_scope
                .iter()
                .filter(|c| {
                    !c.display_name.eq_ignore_ascii_case(for_col)
                        && agg_ident_name
                            .map(|a| !c.display_name.eq_ignore_ascii_case(a))
                            .unwrap_or(true)
                })
                .collect();
            let agg_bound = lower_expr(agg_col, ctx, &src_scope)?;
            let for_col_ref = src_scope
                .iter()
                .find(|c| c.display_name.eq_ignore_ascii_case(for_col))
                .map(|c| c.sql_ref())
                .ok_or_else(|| SqlError::invalid_column(for_col))?;

            let qual = alias.clone().unwrap_or_else(|| "__piv".to_string());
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
                    computed_sql: None,
                });
            }

            let agg_upper = agg_func.to_ascii_uppercase();
            for val in in_values {
                let v_idx = ctx.push_param(SqlValue::String(val.clone()));
                proj_parts.push(format!(
                    "{agg_upper}(CASE WHEN {for_col_ref} = ?{v_idx} COLLATE SQL_Latin1_General_CP1_CI_AS THEN {} END) AS {}",
                    agg_bound.sql,
                    sqlite_ident(val)
                ));
                out_scope.push(ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: val.clone(),
                    physical_name: val.clone(),
                    sql_type: agg_bound.sql_type.clone(),
                    nullable: true,
                    is_identity: false,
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
        TableFactor::Unpivot {
            source,
            val_col,
            for_col,
            in_cols,
            alias,
        } => {
            let (src_sql, src_scope) = lower_table_factor(source, ctx, outer_scope)?;
            let keep_cols: Vec<&ScopeColumn> = src_scope
                .iter()
                .filter(|c| !in_cols.iter().any(|ic| ic.eq_ignore_ascii_case(&c.display_name)))
                .collect();
            let qual = alias.clone().unwrap_or_else(|| "__unpiv".to_string());
            let mut val_type = SqlType::NVarChar(None);
            let mut branches = Vec::with_capacity(in_cols.len());
            for (i, ic) in in_cols.iter().enumerate() {
                let target_col = src_scope
                    .iter()
                    .find(|c| c.display_name.eq_ignore_ascii_case(ic))
                    .ok_or_else(|| SqlError::invalid_column(ic))?;
                if i == 0 {
                    val_type = target_col.sql_type.clone();
                }
                let mut proj: Vec<String> = keep_cols
                    .iter()
                    .map(|kc| format!("{} AS {}", kc.sql_ref(), sqlite_ident(&kc.display_name)))
                    .collect();
                let k_idx = ctx.push_param(SqlValue::String(target_col.display_name.clone()));
                proj.push(format!("?{k_idx} AS {}", sqlite_ident(for_col)));
                proj.push(format!("{} AS {}", target_col.sql_ref(), sqlite_ident(val_col)));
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
                    computed_sql: None,
                })
                .collect();
            out_scope.push(ScopeColumn {
                qualifier: Some(qual.clone()),
                display_name: for_col.clone(),
                physical_name: for_col.clone(),
                sql_type: SqlType::NVarChar(Some(128)),
                nullable: false,
                is_identity: false,
                computed_sql: None,
            });
            out_scope.push(ScopeColumn {
                qualifier: Some(qual.clone()),
                display_name: val_col.clone(),
                physical_name: val_col.clone(),
                sql_type: val_type,
                nullable: false,
                is_identity: false,
                computed_sql: None,
            });
            let sql = format!("({}) AS {}", branches.join(" UNION ALL "), sqlite_ident(&qual));
            Ok((sql, out_scope))
        }
    }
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

