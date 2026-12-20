use std::collections::{HashMap, HashSet};

use pockettsql_binder::{
    BindContext, ScopeColumn, bind_select, lower_expr, sql_value_to_sqlite_param, sqlite_ident,
    sqlite_value_to_sql_value,
};
use pockettsql_catalog::TableMeta;
use pockettsql_parser::{
    Expr, MergeMatchedAction, MergeStmt, MergeWhen, OutputClause, QuerySpec, SelectItem,
    SelectStmt, SetExpr, TableFactor, TableRef,
};
use pockettsql_types::{ColumnMeta, ExecOutput, ResultSet, SqlError, SqlType, SqlValue};

use crate::session::Session;

pub fn execute_merge(
    sess: &mut Session,
    m: &MergeStmt,
    outputs: &mut Vec<ExecOutput>,
) -> Result<(), SqlError> {
    let tgt_meta = sess.resolve_user_table(&m.target)?;
    let tgt_alias = m
        .target_alias
        .clone()
        .unwrap_or_else(|| m.target.table_name().to_string());

    // Materialize source rows
    let (src_alias, src_cols, src_rows) = materialize_merge_source(sess, &m.source)?;

    sess.conn()
        .execute_batch("SAVEPOINT __pockettsql_merge")
        .map_err(|e| sess.map_err(e))?;

    let res = execute_merge_inner(
        sess,
        m,
        &tgt_meta,
        &tgt_alias,
        &src_alias,
        &src_cols,
        &src_rows,
        outputs,
    );

    match res {
        Ok(()) => {
            sess.conn()
                .execute_batch("RELEASE SAVEPOINT __pockettsql_merge")
                .map_err(|e| sess.map_err(e))?;
            Ok(())
        }
        Err(e) => {
            let _ = sess
                .conn()
                .execute_batch("ROLLBACK TO SAVEPOINT __pockettsql_merge; RELEASE SAVEPOINT __pockettsql_merge");
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_merge_inner(
    sess: &mut Session,
    m: &MergeStmt,
    tgt_meta: &TableMeta,
    tgt_alias: &str,
    src_alias: &str,
    src_cols: &[ColumnMeta],
    src_rows: &[Vec<SqlValue>],
    outputs: &mut Vec<ExecOutput>,
) -> Result<(), SqlError> {
    let key = tgt_meta.storage_rowid()?;
    let mut matched_rowids: HashSet<i64> = HashSet::new();
    let mut out_rows: Vec<Vec<SqlValue>> = Vec::new();
    let mut total_affected: u64 = 0;

    let mut out_cols_spec: Option<Vec<(String, SqlType)>> = None;
    if let Some(out) = &m.output {
        out_cols_spec = Some(describe_merge_output(out, tgt_meta, src_alias, src_cols));
    }

    for srow in src_rows {
        let (src_cte_sql, mut src_params, src_scope) =
            build_single_source_row_cte(src_alias, src_cols, srow);

        let mut tgt_scope: Vec<ScopeColumn> = tgt_meta
            .columns
            .iter()
            .map(|c| ScopeColumn {
                qualifier: Some(tgt_alias.to_string()),
                display_name: c.name.clone(),
                physical_name: c.name.clone(),
                sql_type: c.sql_type.clone(),
                nullable: c.nullable,
                is_identity: c.is_identity,
                computed_sql: None,
            })
            .collect();
        tgt_scope.extend(src_scope.clone());

        let on_sql = {
            let mut ctx = BindContext::new(sess.conn(), sess);
            ctx.params = src_params;
            let b_on = lower_expr(&m.on, &mut ctx, &tgt_scope)?;
            src_params = ctx.params;
            b_on.sql
        };

        let tgt_col_list: Vec<String> = tgt_meta
            .columns
            .iter()
            .map(|c| format!("{}.{}", sqlite_ident(tgt_alias), sqlite_ident(&c.name)))
            .collect();

        let match_sql = format!(
            "WITH {src_cte_sql} SELECT {}.{key}, {} FROM {} AS {} INNER JOIN {} ON ({on_sql})",
            sqlite_ident(tgt_alias),
            tgt_col_list.join(", "),
            sqlite_ident(&tgt_meta.physical_name),
            sqlite_ident(tgt_alias),
            sqlite_ident(src_alias),
        );

        let matched = query_target_rows(sess, &match_sql, &src_params, tgt_meta)?;

        if !matched.is_empty() {
            for (rowid, old_vals) in matched {
                matched_rowids.insert(rowid);
                for clause in &m.when_clauses {
                    if let MergeWhen::Matched { condition, action } = clause {
                        if let Some(cond) = condition
                            && !eval_merge_condition(
                                sess,
                                cond,
                                tgt_meta,
                                tgt_alias,
                                &old_vals,
                                src_alias,
                                src_cols,
                                srow,
                            )?
                        {
                            continue;
                        }
                        match action {
                            MergeMatchedAction::Update(sets) => {
                                let new_vals = apply_merge_update(
                                    sess,
                                    tgt_meta,
                                    tgt_alias,
                                    rowid,
                                    &old_vals,
                                    src_alias,
                                    src_cols,
                                    srow,
                                    sets,
                                )?;
                                total_affected += 1;
                                if let Some(out) = &m.output {
                                    out_rows.push(build_merge_output_row(
                                        out,
                                        "UPDATE",
                                        tgt_meta,
                                        Some(&old_vals),
                                        Some(&new_vals),
                                        src_alias,
                                        src_cols,
                                        srow,
                                    )?);
                                }
                            }
                            MergeMatchedAction::Delete => {
                                sess.conn()
                                    .execute(
                                        &format!(
                                            "DELETE FROM {} WHERE {key} = ?1",
                                            sqlite_ident(&tgt_meta.physical_name)
                                        ),
                                        rusqlite::params![rowid],
                                    )
                                    .map_err(|e| sess.map_err(e))?;
                                total_affected += 1;
                                if let Some(out) = &m.output {
                                    out_rows.push(build_merge_output_row(
                                        out,
                                        "DELETE",
                                        tgt_meta,
                                        Some(&old_vals),
                                        None,
                                        src_alias,
                                        src_cols,
                                        srow,
                                    )?);
                                }
                            }
                        }
                        break;
                    }
                }
            }
        } else {
            for clause in &m.when_clauses {
                if let MergeWhen::NotMatchedByTarget {
                    condition,
                    columns,
                    values,
                } = clause
                {
                    if let Some(cond) = condition
                        && !eval_merge_condition(
                            sess,
                            cond,
                            tgt_meta,
                            tgt_alias,
                            &vec![SqlValue::Null; tgt_meta.columns.len()],
                            src_alias,
                            src_cols,
                            srow,
                        )?
                    {
                        continue;
                    }
                    let (ins_rowid, new_vals) = apply_merge_insert(
                        sess,
                        tgt_meta,
                        src_alias,
                        src_cols,
                        srow,
                        columns,
                        values,
                    )?;
                    matched_rowids.insert(ins_rowid);
                    total_affected += 1;
                    if let Some(out) = &m.output {
                        out_rows.push(build_merge_output_row(
                            out,
                            "INSERT",
                            tgt_meta,
                            None,
                            Some(&new_vals),
                            src_alias,
                            src_cols,
                            srow,
                        )?);
                    }
                    break;
                }
            }
        }
    }

    // Handle WHEN NOT MATCHED BY SOURCE if any
    let has_by_source = m
        .when_clauses
        .iter()
        .any(|c| matches!(c, MergeWhen::NotMatchedBySource { .. }));
    if has_by_source {
        let tgt_col_list: Vec<String> = tgt_meta
            .columns
            .iter()
            .map(|c| sqlite_ident(&c.name))
            .collect();
        let all_sql = format!(
            "SELECT {key}, {} FROM {}",
            tgt_col_list.join(", "),
            sqlite_ident(&tgt_meta.physical_name)
        );
        let all_rows = query_target_rows(sess, &all_sql, &[], tgt_meta)?;
        for (rowid, old_vals) in all_rows {
            if matched_rowids.contains(&rowid) {
                continue;
            }
            for clause in &m.when_clauses {
                if let MergeWhen::NotMatchedBySource { condition, action } = clause {
                    if let Some(cond) = condition
                        && !eval_merge_condition(
                            sess,
                            cond,
                            tgt_meta,
                            tgt_alias,
                            &old_vals,
                            src_alias,
                            src_cols,
                            &vec![SqlValue::Null; src_cols.len()],
                        )?
                    {
                        continue;
                    }
                    match action {
                        MergeMatchedAction::Update(sets) => {
                            let empty_src = vec![SqlValue::Null; src_cols.len()];
                            let new_vals = apply_merge_update(
                                sess,
                                tgt_meta,
                                tgt_alias,
                                rowid,
                                &old_vals,
                                src_alias,
                                src_cols,
                                &empty_src,
                                sets,
                            )?;
                            total_affected += 1;
                            if let Some(out) = &m.output {
                                out_rows.push(build_merge_output_row(
                                    out,
                                    "UPDATE",
                                    tgt_meta,
                                    Some(&old_vals),
                                    Some(&new_vals),
                                    src_alias,
                                    src_cols,
                                    &empty_src,
                                )?);
                            }
                        }
                        MergeMatchedAction::Delete => {
                            sess.conn()
                                .execute(
                                    &format!(
                                        "DELETE FROM {} WHERE {key} = ?1",
                                        sqlite_ident(&tgt_meta.physical_name)
                                    ),
                                    rusqlite::params![rowid],
                                )
                                .map_err(|e| sess.map_err(e))?;
                            total_affected += 1;
                            if let Some(out) = &m.output {
                                let empty_src = vec![SqlValue::Null; src_cols.len()];
                                out_rows.push(build_merge_output_row(
                                    out,
                                    "DELETE",
                                    tgt_meta,
                                    Some(&old_vals),
                                    None,
                                    src_alias,
                                    src_cols,
                                    &empty_src,
                                )?);
                            }
                        }
                    }
                    break;
                }
            }
        }
    }

    sess.set_rowcount(total_affected as i32);
    if let Some(cols_spec) = out_cols_spec {
        if let Some(out) = &m.output
            && let Some((into_obj, into_cols)) = &out.into_table
        {
            sess.insert_rows_into_object(into_obj, into_cols, &out_rows)?;
        } else {
            let columns = cols_spec
                .into_iter()
                .map(|(name, sql_type)| ColumnMeta::new(name, sql_type, true, false))
                .collect();
            outputs.push(ExecOutput::ResultSet(ResultSet {
                columns,
                rows: out_rows,
            }));
        }
    }
    outputs.push(ExecOutput::RowCount {
        count: total_affected,
        is_select: false,
    });

    Ok(())
}

type MaterializedSource = (String, Vec<ColumnMeta>, Vec<Vec<SqlValue>>);

fn materialize_merge_source(
    sess: &mut Session,
    factor: &TableFactor,
) -> Result<MaterializedSource, SqlError> {
    let alias = match factor {
        TableFactor::Table { name, alias, .. } => alias
            .clone()
            .unwrap_or_else(|| name.table_name().to_string()),
        TableFactor::Derived { alias, .. }
        | TableFactor::Values { alias, .. }
        | TableFactor::XmlNodes { alias, .. } => alias.clone(),
        TableFactor::TableFunction { name, alias, .. } => alias
            .clone()
            .unwrap_or_else(|| name.table_name().to_string()),
        TableFactor::Pivot { alias, .. } => alias.clone().unwrap_or_else(|| "__piv".into()),
        TableFactor::Unpivot { alias, .. } => alias.clone().unwrap_or_else(|| "__unpiv".into()),
    };

    let sel = SelectStmt {
        ctes: Vec::new(),
        xml_namespaces: Vec::new(),
        body: SetExpr::Query(QuerySpec {
            distinct: false,
            top: None,
            projection: vec![SelectItem::Wildcard],
            into: None,
            from: vec![TableRef {
                factor: factor.clone(),
                joins: Vec::new(),
            }],
            where_clause: None,
            group_by: Vec::new(),
            group_by_sets: None,
            having: None,
            window_defs: Vec::new(),
        }),
        order_by: Vec::new(),
        offset: None,
        fetch: None,
        for_json: None,
        for_xml: None,
        max_recursion: None,
        query_hints: Default::default(),
    };
    let bound = bind_select(&sel, sess.conn(), sess)?;
    let rs = sess.run_bound_query_pub(&bound)?;
    Ok((alias, rs.columns, rs.rows))
}

fn build_single_source_row_cte(
    alias: &str,
    cols: &[ColumnMeta],
    row: &[SqlValue],
) -> (String, Vec<SqlValue>, Vec<ScopeColumn>) {
    let mut proj = Vec::with_capacity(cols.len());
    let mut params = Vec::with_capacity(cols.len());
    let mut scope = Vec::with_capacity(cols.len());
    for (i, (col, val)) in cols.iter().zip(row.iter()).enumerate() {
        params.push(val.clone());
        proj.push(format!("?{} AS {}", i + 1, sqlite_ident(&col.name)));
        scope.push(ScopeColumn {
            qualifier: Some(alias.to_string()),
            display_name: col.name.clone(),
            physical_name: col.name.clone(),
            sql_type: col.sql_type.clone(),
            nullable: col.nullable,
            is_identity: col.is_identity,
            computed_sql: None,
        });
    }
    let cte = format!("{} AS (SELECT {})", sqlite_ident(alias), proj.join(", "));
    (cte, params, scope)
}

fn build_row_cte(
    alias: &str,
    cols: &[pockettsql_catalog::ColumnCatalogMeta],
    vals: &[SqlValue],
    param_offset: usize,
) -> (String, Vec<SqlValue>, Vec<ScopeColumn>) {
    let mut proj = Vec::with_capacity(cols.len());
    let mut params = Vec::with_capacity(cols.len());
    let mut scope = Vec::with_capacity(cols.len());
    for (i, (col, val)) in cols.iter().zip(vals.iter()).enumerate() {
        params.push(val.clone());
        proj.push(format!(
            "?{} AS {}",
            param_offset + i + 1,
            sqlite_ident(&col.name)
        ));
        scope.push(ScopeColumn {
            qualifier: Some(alias.to_string()),
            display_name: col.name.clone(),
            physical_name: col.name.clone(),
            sql_type: col.sql_type.clone(),
            nullable: col.nullable,
            is_identity: col.is_identity,
            computed_sql: None,
        });
    }
    let cte = format!("{} AS (SELECT {})", sqlite_ident(alias), proj.join(", "));
    (cte, params, scope)
}

fn query_target_rows(
    sess: &Session,
    sql: &str,
    params: &[SqlValue],
    tgt_meta: &TableMeta,
) -> Result<Vec<(i64, Vec<SqlValue>)>, SqlError> {
    let mut stmt = sess.conn().prepare(sql).map_err(|e| sess.map_err(e))?;
    let sqlite_params: Vec<rusqlite::types::Value> =
        params.iter().map(sql_value_to_sqlite_param).collect();
    let mut rows = stmt
        .query(rusqlite::params_from_iter(sqlite_params.iter()))
        .map_err(|e| sess.map_err(e))?;
    let mut out = Vec::new();
    while let Some(r) = rows.next().map_err(|e| sess.map_err(e))? {
        let rowid: i64 = r.get(0).map_err(|e| sess.map_err(e))?;
        let mut vals = Vec::with_capacity(tgt_meta.columns.len());
        for (i, col) in tgt_meta.columns.iter().enumerate() {
            let raw = r.get_ref(i + 1).map_err(|e| sess.map_err(e))?;
            vals.push(sqlite_value_to_sql_value(raw, &col.sql_type)?);
        }
        out.push((rowid, vals));
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn eval_merge_condition(
    sess: &Session,
    cond: &Expr,
    tgt_meta: &TableMeta,
    tgt_alias: &str,
    tgt_vals: &[SqlValue],
    src_alias: &str,
    src_cols: &[ColumnMeta],
    src_vals: &[SqlValue],
) -> Result<bool, SqlError> {
    let (src_cte, mut params, mut scope) = build_single_source_row_cte(src_alias, src_cols, src_vals);
    let (tgt_cte, tparams, tscope) = build_row_cte(tgt_alias, &tgt_meta.columns, tgt_vals, params.len());
    params.extend(tparams);
    scope.extend(tscope);

    let mut ctx = BindContext::new(sess.conn(), sess);
    ctx.params = params;
    let b = lower_expr(cond, &mut ctx, &scope)?;
    let sql = format!(
        "WITH {src_cte}, {tgt_cte} SELECT CASE WHEN ({}) THEN 1 ELSE 0 END FROM {}, {}",
        b.sql,
        sqlite_ident(src_alias),
        sqlite_ident(tgt_alias)
    );
    let sqlite_params: Vec<rusqlite::types::Value> =
        ctx.params.iter().map(sql_value_to_sqlite_param).collect();
    let flag: i64 = sess
        .conn()
        .query_row(&sql, rusqlite::params_from_iter(sqlite_params.iter()), |r| r.get(0))
        .map_err(|e| sess.map_err(e))?;
    Ok(flag != 0)
}

#[allow(clippy::too_many_arguments)]
fn apply_merge_update(
    sess: &Session,
    tgt_meta: &TableMeta,
    tgt_alias: &str,
    rowid: i64,
    old_vals: &[SqlValue],
    src_alias: &str,
    src_cols: &[ColumnMeta],
    src_vals: &[SqlValue],
    sets: &[(String, Expr)],
) -> Result<Vec<SqlValue>, SqlError> {
    let key = tgt_meta.storage_rowid()?;
    let (src_cte, mut params, mut scope) = build_single_source_row_cte(src_alias, src_cols, src_vals);
    let (tgt_cte, tparams, tscope) = build_row_cte(tgt_alias, &tgt_meta.columns, old_vals, params.len());
    params.extend(tparams);
    scope.extend(tscope);

    let mut ctx = BindContext::new(sess.conn(), sess);
    ctx.params = params;

    let mut eval_proj = Vec::with_capacity(sets.len());
    let mut target_col_indices = Vec::with_capacity(sets.len());
    for (col_name, expr) in sets {
        let cidx = tgt_meta
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(col_name))
            .ok_or_else(|| SqlError::invalid_column(col_name))?;
        let be = lower_expr(expr, &mut ctx, &scope)?;
        eval_proj.push(be.sql);
        target_col_indices.push(cidx);
    }

    let eval_sql = format!(
        "WITH {src_cte}, {tgt_cte} SELECT {} FROM {}, {}",
        eval_proj.join(", "),
        sqlite_ident(src_alias),
        sqlite_ident(tgt_alias)
    );
    let sqlite_params: Vec<rusqlite::types::Value> =
        ctx.params.iter().map(sql_value_to_sqlite_param).collect();
    let new_col_vals: Vec<SqlValue> = {
        let mut stmt = sess.conn().prepare(&eval_sql).map_err(|e| sess.map_err(e))?;
        let mut rows = stmt
            .query(rusqlite::params_from_iter(sqlite_params.iter()))
            .map_err(|e| sess.map_err(e))?;
        let row = rows
            .next()
            .map_err(|e| sess.map_err(e))?
            .ok_or_else(|| SqlError::internal("MERGE update eval returned no row"))?;
        let mut vals = Vec::with_capacity(target_col_indices.len());
        for (i, &cidx) in target_col_indices.iter().enumerate() {
            let raw = row.get_ref(i).map_err(|e| sess.map_err(e))?;
            vals.push(sqlite_value_to_sql_value(
                raw,
                &tgt_meta.columns[cidx].sql_type,
            )?);
        }
        vals
    };

    let mut set_sqls = Vec::with_capacity(target_col_indices.len());
    let mut upd_params = Vec::with_capacity(target_col_indices.len() + 1);
    for (i, &cidx) in target_col_indices.iter().enumerate() {
        set_sqls.push(format!(
            "{} = ?{}",
            sqlite_ident(&tgt_meta.columns[cidx].name),
            i + 1
        ));
        upd_params.push(sql_value_to_sqlite_param(&new_col_vals[i]));
    }
    upd_params.push(rusqlite::types::Value::Integer(rowid));

    let upd_sql = format!(
        "UPDATE {} SET {} WHERE {key} = ?{}",
        sqlite_ident(&tgt_meta.physical_name),
        set_sqls.join(", "),
        upd_params.len()
    );
    sess.conn()
        .execute(&upd_sql, rusqlite::params_from_iter(upd_params.iter()))
        .map_err(|e| sess.map_err(e))?;

    // Read back updated row (captures ROWVERSION / triggers too)
    let tgt_col_list: Vec<String> = tgt_meta
        .columns
        .iter()
        .map(|c| sqlite_ident(&c.name))
        .collect();
    let read_sql = format!(
        "SELECT {key}, {} FROM {} WHERE {key} = ?1",
        tgt_col_list.join(", "),
        sqlite_ident(&tgt_meta.physical_name)
    );
    let read = query_target_rows(sess, &read_sql, &[SqlValue::BigInt(rowid)], tgt_meta)?;
    Ok(read
        .into_iter()
        .next()
        .map(|(_, v)| v)
        .unwrap_or_else(|| old_vals.to_vec()))
}

fn apply_merge_insert(
    sess: &mut Session,
    tgt_meta: &TableMeta,
    src_alias: &str,
    src_cols: &[ColumnMeta],
    src_vals: &[SqlValue],
    columns: &[String],
    values: &[Expr],
) -> Result<(i64, Vec<SqlValue>), SqlError> {
    let key = tgt_meta.storage_rowid()?;
    let target_cols: Vec<_> = if columns.is_empty() {
        tgt_meta
            .columns
            .iter()
            .filter(|c| !c.is_identity)
            .cloned()
            .collect()
    } else {
        let mut out = Vec::with_capacity(columns.len());
        for cname in columns {
            let found = tgt_meta
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(cname))
                .ok_or_else(|| SqlError::invalid_column(cname))?;
            out.push(found.clone());
        }
        out
    };

    if target_cols.len() != values.len() {
        return Err(SqlError::syntax(
            "MERGE INSERT column count does not match VALUES count.",
            1,
        ));
    }

    let (src_cte, params, scope) = build_single_source_row_cte(src_alias, src_cols, src_vals);
    let mut ctx = BindContext::new(sess.conn(), sess);
    ctx.params = params;
    let mut eval_proj = Vec::with_capacity(values.len());
    for v in values {
        eval_proj.push(lower_expr(v, &mut ctx, &scope)?.sql);
    }

    let eval_sql = format!(
        "WITH {src_cte} SELECT {} FROM {}",
        eval_proj.join(", "),
        sqlite_ident(src_alias)
    );
    let sqlite_params: Vec<rusqlite::types::Value> =
        ctx.params.iter().map(sql_value_to_sqlite_param).collect();
    let ins_vals: Vec<SqlValue> = {
        let mut stmt = sess.conn().prepare(&eval_sql).map_err(|e| sess.map_err(e))?;
        let mut rows = stmt
            .query(rusqlite::params_from_iter(sqlite_params.iter()))
            .map_err(|e| sess.map_err(e))?;
        let row = rows
            .next()
            .map_err(|e| sess.map_err(e))?
            .ok_or_else(|| SqlError::internal("MERGE insert eval returned no row"))?;
        let mut vals = Vec::with_capacity(target_cols.len());
        for (i, col) in target_cols.iter().enumerate() {
            let raw = row.get_ref(i).map_err(|e| sess.map_err(e))?;
            vals.push(sqlite_value_to_sql_value(raw, &col.sql_type)?);
        }
        vals
    };

    let col_names: Vec<String> = target_cols.iter().map(|c| sqlite_ident(&c.name)).collect();
    let placeholders: Vec<String> = (1..=target_cols.len()).map(|i| format!("?{i}")).collect();
    let ins_sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        sqlite_ident(&tgt_meta.physical_name),
        col_names.join(", "),
        placeholders.join(", ")
    );
    let ins_params: Vec<rusqlite::types::Value> =
        ins_vals.iter().map(sql_value_to_sqlite_param).collect();
    sess.conn()
        .execute(&ins_sql, rusqlite::params_from_iter(ins_params.iter()))
        .map_err(|e| sess.map_err(e))?;
    let rowid = sess.conn().last_insert_rowid();
    if tgt_meta.columns.iter().any(|c| c.is_identity) {
        sess.set_last_identity(rowid);
    }

    let tgt_col_list: Vec<String> = tgt_meta
        .columns
        .iter()
        .map(|c| sqlite_ident(&c.name))
        .collect();
    let read_sql = format!(
        "SELECT {key}, {} FROM {} WHERE {key} = ?1",
        tgt_col_list.join(", "),
        sqlite_ident(&tgt_meta.physical_name)
    );
    let read = query_target_rows(sess, &read_sql, &[SqlValue::BigInt(rowid)], tgt_meta)?;
    Ok((
        rowid,
        read.into_iter().next().map(|(_, v)| v).unwrap_or_default(),
    ))
}

fn describe_merge_output(
    out: &OutputClause,
    tgt_meta: &TableMeta,
    src_alias: &str,
    src_cols: &[ColumnMeta],
) -> Vec<(String, SqlType)> {
    let mut cols = Vec::new();
    for item in &out.items {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                for c in &tgt_meta.columns {
                    cols.push((c.name.clone(), c.sql_type.clone()));
                }
            }
            SelectItem::Expr { expr, alias } => match expr {
                Expr::DollarAction => cols.push((
                    alias.clone().unwrap_or_else(|| "$action".into()),
                    SqlType::NVarChar(Some(10)),
                )),
                Expr::CompoundIdent(parts) if parts.len() == 2 => {
                    let qname = &parts[0];
                    let cname = &parts[1];
                    let ty = if qname.eq_ignore_ascii_case(src_alias) {
                        src_cols
                            .iter()
                            .find(|c| c.name.eq_ignore_ascii_case(cname))
                            .map(|c| c.sql_type.clone())
                            .unwrap_or(SqlType::NVarChar(None))
                    } else {
                        tgt_meta
                            .columns
                            .iter()
                            .find(|c| c.name.eq_ignore_ascii_case(cname))
                            .map(|c| c.sql_type.clone())
                            .unwrap_or(SqlType::NVarChar(None))
                    };
                    cols.push((alias.clone().unwrap_or_else(|| cname.clone()), ty));
                }
                Expr::Ident(id) => {
                    let ty = tgt_meta
                        .columns
                        .iter()
                        .find(|c| c.name.eq_ignore_ascii_case(id))
                        .map(|c| c.sql_type.clone())
                        .or_else(|| {
                            src_cols
                                .iter()
                                .find(|c| c.name.eq_ignore_ascii_case(id))
                                .map(|c| c.sql_type.clone())
                        })
                        .unwrap_or(SqlType::NVarChar(None));
                    cols.push((alias.clone().unwrap_or_else(|| id.clone()), ty));
                }
                _ => {
                    let cname = alias.clone().unwrap_or_else(|| "expr".into());
                    let ty = infer_merge_output_type(expr, tgt_meta, src_alias, src_cols);
                    cols.push((cname, ty));
                }
            },
        }
    }
    cols
}

#[allow(clippy::too_many_arguments)]
fn build_merge_output_row(
    out: &OutputClause,
    action_name: &str,
    tgt_meta: &TableMeta,
    deleted: Option<&[SqlValue]>,
    inserted: Option<&[SqlValue]>,
    src_alias: &str,
    src_cols: &[ColumnMeta],
    src_vals: &[SqlValue],
) -> Result<Vec<SqlValue>, SqlError> {
    let col_map: HashMap<String, usize> = tgt_meta
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| (c.name.to_ascii_lowercase(), i))
        .collect();
    let src_map: HashMap<String, usize> = src_cols
        .iter()
        .enumerate()
        .map(|(i, c)| (c.name.to_ascii_lowercase(), i))
        .collect();

    let mut row = Vec::new();
    for item in &out.items {
        match item {
            SelectItem::Wildcard => {
                let src = inserted.or(deleted);
                if let Some(vals) = src {
                    row.extend(vals.iter().cloned());
                } else {
                    row.extend(vec![SqlValue::Null; tgt_meta.columns.len()]);
                }
            }
            SelectItem::QualifiedWildcard(obj) => {
                let qn = obj.table_name();
                if qn.eq_ignore_ascii_case(src_alias) {
                    row.extend(src_vals.iter().cloned());
                } else {
                    let is_del = qn.eq_ignore_ascii_case("DELETED");
                    let src = if is_del { deleted } else { inserted };
                    if let Some(vals) = src {
                        row.extend(vals.iter().cloned());
                    } else {
                        row.extend(vec![SqlValue::Null; tgt_meta.columns.len()]);
                    }
                }
            }
            SelectItem::Expr { expr, .. } => match expr {
                Expr::DollarAction => row.push(SqlValue::String(action_name.to_string())),
                Expr::CompoundIdent(parts) if parts.len() == 2 => {
                    if parts[0].eq_ignore_ascii_case(src_alias) {
                        let idx = src_map.get(&parts[1].to_ascii_lowercase()).copied();
                        row.push(idx.and_then(|i| src_vals.get(i).cloned()).unwrap_or(SqlValue::Null));
                    } else {
                        let is_del = parts[0].eq_ignore_ascii_case("DELETED");
                        let src = if is_del { deleted } else { inserted };
                        let idx = col_map.get(&parts[1].to_ascii_lowercase()).copied();
                        match (src, idx) {
                            (Some(vals), Some(i)) => row.push(vals[i].clone()),
                            _ => row.push(SqlValue::Null),
                        }
                    }
                }
                Expr::Ident(id) => {
                    let src = inserted.or(deleted);
                    let idx = col_map.get(&id.to_ascii_lowercase()).copied();
                    match (src, idx) {
                        (Some(vals), Some(i)) => row.push(vals[i].clone()),
                        _ => {
                            let sidx = src_map.get(&id.to_ascii_lowercase()).copied();
                            row.push(sidx.and_then(|i| src_vals.get(i).cloned()).unwrap_or(SqlValue::Null));
                        }
                    }
                }
                _ => row.push(eval_merge_output_expr(
                    expr,
                    action_name,
                    &col_map,
                    deleted,
                    inserted,
                    src_alias,
                    &src_map,
                    src_vals,
                )),
            },
        }
    }
    Ok(row)
}

fn infer_merge_output_type(
    expr: &Expr,
    tgt_meta: &TableMeta,
    src_alias: &str,
    src_cols: &[ColumnMeta],
) -> SqlType {
    match expr {
        Expr::DollarAction => SqlType::NVarChar(Some(10)),
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            if parts[0].eq_ignore_ascii_case(src_alias) {
                src_cols
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&parts[1]))
                    .map(|c| c.sql_type.clone())
                    .unwrap_or(SqlType::NVarChar(None))
            } else {
                tgt_meta
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&parts[1]))
                    .map(|c| c.sql_type.clone())
                    .unwrap_or(SqlType::NVarChar(None))
            }
        }
        Expr::Ident(id) => tgt_meta
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(id))
            .map(|c| c.sql_type.clone())
            .or_else(|| {
                src_cols
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(id))
                    .map(|c| c.sql_type.clone())
            })
            .unwrap_or(SqlType::NVarChar(None)),
        Expr::Int(_) => SqlType::Int,
        Expr::Float(_) => SqlType::Float,
        Expr::String { .. } => SqlType::NVarChar(None),
        Expr::Bool(_) => SqlType::Bit,
        Expr::Cast { sql_type, .. } | Expr::Convert { sql_type, .. } => sql_type.clone(),
        Expr::FunctionCall { name, args, .. } => {
            let up = name.table_name().to_ascii_uppercase();
            match up.as_str() {
                "COALESCE" | "ISNULL" => args
                    .iter()
                    .filter_map(|a| match a {
                        pockettsql_parser::FunctionArg::Expr(e) => {
                            let ty = infer_merge_output_type(e, tgt_meta, src_alias, src_cols);
                            if ty == SqlType::Null { None } else { Some(ty) }
                        }
                        pockettsql_parser::FunctionArg::Star => None,
                    })
                    .next()
                    .unwrap_or(SqlType::NVarChar(None)),
                "LEN" => SqlType::Int,
                _ => SqlType::NVarChar(None),
            }
        }
        _ => SqlType::NVarChar(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_merge_output_expr(
    expr: &Expr,
    action_name: &str,
    col_map: &HashMap<String, usize>,
    deleted: Option<&[SqlValue]>,
    inserted: Option<&[SqlValue]>,
    src_alias: &str,
    src_map: &HashMap<String, usize>,
    src_vals: &[SqlValue],
) -> SqlValue {
    let eval_sub = |e: &Expr| {
        eval_merge_output_expr(
            e,
            action_name,
            col_map,
            deleted,
            inserted,
            src_alias,
            src_map,
            src_vals,
        )
    };
    match expr {
        Expr::DollarAction => SqlValue::String(action_name.to_string()),
        Expr::Null | Expr::Default => SqlValue::Null,
        Expr::Int(s) => s.parse::<i64>().map(SqlValue::BigInt).unwrap_or(SqlValue::Null),
        Expr::Float(s) => s.parse::<f64>().map(SqlValue::Float).unwrap_or(SqlValue::Null),
        Expr::String { value, .. } => SqlValue::String(value.clone()),
        Expr::Bool(b) => SqlValue::Bit(*b),
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            if parts[0].eq_ignore_ascii_case(src_alias) {
                src_map
                    .get(&parts[1].to_ascii_lowercase())
                    .and_then(|&i| src_vals.get(i).cloned())
                    .unwrap_or(SqlValue::Null)
            } else {
                let src = if parts[0].eq_ignore_ascii_case("DELETED") {
                    deleted
                } else {
                    inserted
                };
                let idx = col_map.get(&parts[1].to_ascii_lowercase()).copied();
                match (src, idx) {
                    (Some(vals), Some(i)) => vals.get(i).cloned().unwrap_or(SqlValue::Null),
                    _ => SqlValue::Null,
                }
            }
        }
        Expr::Ident(id) => {
            if let (Some(vals), Some(&i)) = (inserted.or(deleted), col_map.get(&id.to_ascii_lowercase())) {
                vals.get(i).cloned().unwrap_or(SqlValue::Null)
            } else if let Some(&i) = src_map.get(&id.to_ascii_lowercase()) {
                src_vals.get(i).cloned().unwrap_or(SqlValue::Null)
            } else {
                SqlValue::Null
            }
        }
        Expr::FunctionCall { name, args, .. } => {
            let up = name.table_name().to_ascii_uppercase();
            let eval_args: Vec<SqlValue> = args
                .iter()
                .filter_map(|a| match a {
                    pockettsql_parser::FunctionArg::Expr(e) => Some(eval_sub(e)),
                    pockettsql_parser::FunctionArg::Star => None,
                })
                .collect();
            match up.as_str() {
                "COALESCE" | "ISNULL" => eval_args
                    .into_iter()
                    .find(|v| !v.is_null())
                    .unwrap_or(SqlValue::Null),
                "CONCAT" => SqlValue::String(
                    eval_args
                        .into_iter()
                        .filter(|v| !v.is_null())
                        .map(|v| v.to_display_string())
                        .collect(),
                ),
                "UPPER" => eval_args
                    .first()
                    .filter(|v| !v.is_null())
                    .map(|v| SqlValue::String(v.to_display_string().to_uppercase()))
                    .unwrap_or(SqlValue::Null),
                "LOWER" => eval_args
                    .first()
                    .filter(|v| !v.is_null())
                    .map(|v| SqlValue::String(v.to_display_string().to_lowercase()))
                    .unwrap_or(SqlValue::Null),
                "TRIM" => eval_args
                    .first()
                    .filter(|v| !v.is_null())
                    .map(|v| SqlValue::String(v.to_display_string().trim().to_string()))
                    .unwrap_or(SqlValue::Null),
                "LEN" => eval_args
                    .first()
                    .filter(|v| !v.is_null())
                    .map(|v| SqlValue::Int(v.to_display_string().trim_end_matches(' ').chars().count() as i32))
                    .unwrap_or(SqlValue::Null),
                _ => SqlValue::Null,
            }
        }
        Expr::Unary { op: pockettsql_parser::UnaryOp::Minus, expr: inner } => match eval_sub(inner) {
            SqlValue::Int(i) => SqlValue::Int(-i),
            SqlValue::BigInt(i) => SqlValue::BigInt(-i),
            SqlValue::Float(f) => SqlValue::Float(-f),
            _ => SqlValue::Null,
        },
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            if let Some(op_e) = operand {
                let op_v = eval_sub(op_e);
                for (w, t) in when_clauses {
                    if !op_v.is_null() && eval_sub(w) == op_v {
                        return eval_sub(t);
                    }
                }
            } else {
                for (w, t) in when_clauses {
                    let wv = eval_sub(w);
                    let truthy = match wv {
                        SqlValue::Bit(b) => b,
                        SqlValue::Int(i) => i != 0,
                        SqlValue::BigInt(i) => i != 0,
                        _ => false,
                    };
                    if truthy {
                        return eval_sub(t);
                    }
                }
            }
            else_clause.as_deref().map(eval_sub).unwrap_or(SqlValue::Null)
        }
        _ => SqlValue::Null,
    }
}
