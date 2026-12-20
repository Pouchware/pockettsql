use std::collections::{HashMap, HashSet};

use pockettsql_binder::{
    BindContext, ScopeColumn, bind_select, checked_assignment, lower_expr, sql_value_to_sqlite_param, sqlite_ident,
    sqlite_value_to_sql_value,
};
use pockettsql_catalog::TableMeta;
use pockettsql_parser::{
    Expr, MergeMatchedAction, MergeStmt, MergeWhen, OutputClause, QuerySpec, SelectItem,
    SelectStmt, SetExpr, TableFactor, TableRef, TriggerEvent,
};
use pockettsql_types::{ColumnMeta, ExecOutput, ResultSet, SqlError, SqlType, SqlValue};

use crate::session::Session;

pub(crate) fn action_events(m: &MergeStmt) -> Vec<TriggerEvent> {
    let mut events = Vec::with_capacity(3);
    for clause in &m.when_clauses {
        let event = match clause {
            MergeWhen::Matched { action, .. } | MergeWhen::NotMatchedBySource { action, .. } => match action {
                MergeMatchedAction::Update(_) => TriggerEvent::Update,
                MergeMatchedAction::Delete => TriggerEvent::Delete,
            },
            MergeWhen::NotMatchedByTarget { .. } => TriggerEvent::Insert,
        };
        if !events.contains(&event) {
            events.push(event);
        }
    }
    events
}

pub fn execute_merge(
    sess: &mut Session,
    m: &MergeStmt,
    tgt_meta: &TableMeta,
    outputs: &mut Vec<ExecOutput>,
) -> Result<(), SqlError> {
    use pockettsql_binder::binder::validate_write_columns;
    for clause in &m.when_clauses {
        match clause {
            MergeWhen::NotMatchedByTarget { columns, .. } => validate_write_columns(columns.iter())?,
            MergeWhen::Matched { action, .. } | MergeWhen::NotMatchedBySource { action, .. } => {
                if let MergeMatchedAction::Update(sets) = action {
                    validate_write_columns(sets.iter().map(|(name, _)| name))?;
                }
            }
        }
    }
    let tgt_alias = m
        .target_alias
        .clone()
        .unwrap_or_else(|| m.target.table_name().to_string());

    // The dispatcher establishes the statement savepoint before source reads.
    let (src_alias, src_cols, src_rows) = materialize_merge_source(sess, &m.source)?;
    execute_merge_inner(sess, m, tgt_meta, &tgt_alias, &src_alias, &src_cols, &src_rows, outputs)
}

struct TransitionRows {
    event: TriggerEvent,
    inserted: Vec<Vec<SqlValue>>,
    deleted: Vec<Vec<SqlValue>>,
}

impl TransitionRows {
    fn columns(&self, m: &MergeStmt, target: &TableMeta) -> Vec<String> {
        match self.event {
            TriggerEvent::Insert => target.columns.iter().map(|c| c.name.clone()).collect(),
            TriggerEvent::Delete => Vec::new(),
            TriggerEvent::Update => m.when_clauses.iter().filter_map(|clause| match clause {
                MergeWhen::Matched { action: MergeMatchedAction::Update(sets), .. }
                | MergeWhen::NotMatchedBySource { action: MergeMatchedAction::Update(sets), .. } => Some(sets),
                _ => None,
            }).flatten().map(|(name, _)| name.clone()).collect(),
        }
    }
}

enum PendingMerge<'a> {
    Existing {
        rowid: i64,
        old: Vec<SqlValue>,
        action: &'a MergeMatchedAction,
        source: &'a [SqlValue],
    },
    Insert {
        columns: &'a [String],
        values: &'a [Expr],
        source: &'a [SqlValue],
    },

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
    let direct_output = m.output.as_ref().is_some_and(|o| o.into_table.is_none());
    let mut transitions: Vec<_> = sess.merge_trigger_events(tgt_meta, action_events(m), direct_output)?
        .into_iter().map(|event| TransitionRows { event, inserted: Vec::new(), deleted: Vec::new() }).collect();
    let key = tgt_meta.storage_rowid()?;
    let mut matched_rowids: HashSet<i64> = HashSet::new();
    let mut out_rows: Vec<Vec<SqlValue>> = Vec::new();
    // Freeze the join and action predicates before applying any mutation.
    // A source row cannot match a row inserted or changed by an earlier action.
    let mut modified = HashSet::new();
    let empty_src = vec![SqlValue::Null; src_cols.len()];
    let mut pending = Vec::new();

    let mut out_cols_spec: Option<Vec<(String, SqlType)>> = None;
    if let Some(out) = &m.output {
        out_cols_spec = Some(describe_merge_output(out, tgt_meta, src_alias, src_cols));
    }

    let target_scope: Vec<ScopeColumn> = tgt_meta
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
    // Use the same target policy for the match and anti-join. Filtering
    // only the former would expose excluded rows to NOT MATCHED BY SOURCE.
    let policies = [(Some(tgt_alias.to_owned()), tgt_meta.clone())];
    for srow in src_rows {
        let (src_cte_sql, mut src_params, src_scope) =
            build_single_source_row_cte(src_alias, src_cols, srow);

        let mut tgt_scope = target_scope.clone();
        tgt_scope.extend(src_scope);

        let on_sql = {
            let mut ctx = BindContext::new(sess.conn(), sess);
            ctx.params = src_params;
            let b_on = lower_expr(&m.on, &mut ctx, &tgt_scope)?;
            let mut predicates = pockettsql_binder::binder::collect_rls_predicates(
                &policies, &target_scope, &mut ctx)?;
            predicates.push(format!("({})", b_on.sql));
            src_params = ctx.params;
            predicates.join(" AND ")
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
                        if !modified.insert(rowid) {
                            return Err(SqlError::new(8672, 16, 1,
                                "The MERGE statement attempted to UPDATE or DELETE the same row more than once."));
                        }
                        pending.push(PendingMerge::Existing { rowid, old: old_vals, action, source: srow });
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
                    pending.push(PendingMerge::Insert { columns, values, source: srow });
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
        let mut filter = BindContext::new(sess.conn(), sess);
        let predicates = pockettsql_binder::binder::collect_rls_predicates(&policies, &target_scope, &mut filter)?;
        let mut all_sql = format!(
            "SELECT {key}, {} FROM {} AS {}",
            tgt_col_list.join(", "), sqlite_ident(&tgt_meta.physical_name), sqlite_ident(tgt_alias)
        );
        if !predicates.is_empty() {
            all_sql.push_str(&format!(" WHERE {}", predicates.join(" AND ")));
        }
        let all_rows = query_target_rows(sess, &all_sql, &filter.params, tgt_meta)?;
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
                            &empty_src,
                        )?
                    {
                        continue;
                    }
                    pending.push(PendingMerge::Existing { rowid, old: old_vals, action, source: &empty_src });
                    break;
                }
            }
        }
    }

    let affected = i32::try_from(pending.len()).map_err(|_| SqlError::arithmetic_overflow("MERGE row count exceeds INT."))?;
    let pending_count = pending.len() as u64;
    // Freeze all assignments before the first write. A scalar subquery can
    // read the target indirectly (e.g. through a view), even on INSERT.
    let mut writes = Vec::with_capacity(pending.len());
    for change in pending {
        let (write, source) = match change {
            PendingMerge::Existing { rowid, old, action, source } => {
                let update = match action {
                    MergeMatchedAction::Update(sets) => Some(evaluate_merge_update(
                        sess, tgt_meta, tgt_alias, &old, src_alias, src_cols, source, sets)?),
                    MergeMatchedAction::Delete => None,
                };
                (MergeWrite::Existing { rowid, old, update }, source)
            }
            PendingMerge::Insert { columns, values, source } => {
                let assignment = evaluate_merge_insert(sess, tgt_meta, src_alias, src_cols, source, columns, values)?;
                (MergeWrite::Insert(assignment), source)
            }
        };
        writes.push((write, source));
    }
    for (write, source) in writes {
        let (event, old, new) = match write {
            MergeWrite::Existing { rowid, old, update: Some(assignment) } => {
                let new = apply_merge_update(sess, tgt_meta, rowid, assignment)?;
                (TriggerEvent::Update, Some(old), Some(new))
            }
            MergeWrite::Existing { rowid, old, update: None } => {
                let changed = sess.conn().execute(
                    &format!("DELETE FROM {} WHERE {key} = ?1", sqlite_ident(&tgt_meta.physical_name)),
                    [rowid],
                ).map_err(|e| sess.map_err(e))?;
                if changed != 1 {
                    return Err(SqlError::internal("MERGE delete target changed during execution."));
                }
                (TriggerEvent::Delete, Some(old), None)
            }
            MergeWrite::Insert(assignment) => {
                let (_, new) = apply_merge_insert(sess, tgt_meta, assignment)?;
                (TriggerEvent::Insert, None, Some(new))
            }
        };
        if let Some(out) = &m.output {
            let verb = match event {
                TriggerEvent::Insert => "INSERT",
                TriggerEvent::Update => "UPDATE",
                TriggerEvent::Delete => "DELETE",
            };
            out_rows.push(build_merge_output_row(out, verb, tgt_meta, old.as_deref(), new.as_deref(),
                src_alias, src_cols, source)?);
        }
        if let Some(rows) = transitions.iter_mut().find(|t| t.event == event) {
            rows.deleted.extend(old);
            rows.inserted.extend(new);
        }
    }
    sess.set_rowcount(affected);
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
    // Even an action with no rows has an AFTER event. Its transition
    // tables are empty, but @@ROWCOUNT reflects the entire statement.
    for rows in transitions {
        sess.set_rowcount(affected);
        sess.fire_triggers_for_event_with_cols(tgt_meta, rows.event, &rows.inserted,
            &rows.deleted, &rows.columns(m, tgt_meta), outputs)?;
    }
    sess.set_rowcount(affected);
    outputs.push(ExecOutput::RowCount {
        count: pending_count,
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
    sess.check_select_permissions(&sel)?;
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
fn evaluate_merge_update(
    sess: &Session,
    tgt_meta: &TableMeta,
    tgt_alias: &str,
    old_vals: &[SqlValue],
    src_alias: &str,
    src_cols: &[ColumnMeta],
    src_vals: &[SqlValue],
    sets: &[(String, Expr)],
) -> Result<MergeAssignment, SqlError> {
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
        let col = &tgt_meta.columns[cidx];
        if col.is_identity {
            return Err(SqlError::new(8102, 16, 1, format!("Cannot update identity column '{}'.", col.name)));
        }
        let be = lower_expr(expr, &mut ctx, &scope)?;
        eval_proj.push(checked_assignment(be, &col.sql_type, &tgt_meta.schema_name,
            &tgt_meta.table_name, &col.name, &mut ctx));
        target_col_indices.push(cidx);
    }

    let eval_sql = format!(
        "WITH {src_cte}, {tgt_cte} SELECT {} FROM {}, {}",
        eval_proj.join(", "),
        sqlite_ident(src_alias),
        sqlite_ident(tgt_alias)
    );
    evaluate_assignment(sess, tgt_meta, &eval_sql, &ctx.params, target_col_indices)
}

struct MergeAssignment {
    columns: Vec<usize>,
    values: Vec<SqlValue>,
}

enum MergeWrite {
    Existing { rowid: i64, old: Vec<SqlValue>, update: Option<MergeAssignment> },
    Insert(MergeAssignment),
}

fn evaluate_assignment(
    sess: &Session, target: &TableMeta, sql: &str, params: &[SqlValue], columns: Vec<usize>,
) -> Result<MergeAssignment, SqlError> {
    let mut stmt = sess.conn().prepare(sql).map_err(|e| sess.map_err(e))?;
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter().map(sql_value_to_sqlite_param)))
        .map_err(|e| sess.map_err(e))?;
    let row = rows.next().map_err(|e| sess.map_err(e))?
        .ok_or_else(|| SqlError::internal("MERGE assignment returned no row."))?;
    let mut values = Vec::with_capacity(columns.len());
    for (i, &index) in columns.iter().enumerate() {
        let raw = row.get_ref(i).map_err(|e| sess.map_err(e))?;
        values.push(sqlite_value_to_sql_value(raw, &target.columns[index].sql_type)?);
    }
    Ok(MergeAssignment { columns, values })
}

fn apply_merge_update(
    sess: &Session, tgt_meta: &TableMeta, rowid: i64, assignment: MergeAssignment,
) -> Result<Vec<SqlValue>, SqlError> {
    let key = tgt_meta.storage_rowid()?;
    let MergeAssignment { columns: target_col_indices, values: new_col_vals } = assignment;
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
    read.into_iter().next().map(|(_, v)| v)
        .ok_or_else(|| SqlError::internal("MERGE update target disappeared."))
}

fn evaluate_merge_insert(
    sess: &mut Session,
    tgt_meta: &TableMeta,
    src_alias: &str,
    src_cols: &[ColumnMeta],
    src_vals: &[SqlValue],
    columns: &[String],
    values: &[Expr],
) -> Result<MergeAssignment, SqlError> {
    sess.validate_identity_insert(tgt_meta, columns)?;
    let target_cols: Vec<_> = if columns.is_empty() {
        tgt_meta
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.is_identity && !c.is_computed && c.sql_type != SqlType::RowVersion)
            .map(|(i, _)| i)
            .collect()
    } else {
        let mut out = Vec::with_capacity(columns.len());
        for cname in columns {
            let found = tgt_meta
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(cname))
                .ok_or_else(|| SqlError::invalid_column(cname))?;
            out.push(found);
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
    for (v, &index) in values.iter().zip(&target_cols) {
        let col = &tgt_meta.columns[index];
        let be = lower_expr(v, &mut ctx, &scope)?;
        eval_proj.push(checked_assignment(be, &col.sql_type, &tgt_meta.schema_name,
            &tgt_meta.table_name, &col.name, &mut ctx));
    }

    let eval_sql = format!(
        "WITH {src_cte} SELECT {} FROM {}",
        eval_proj.join(", "),
        sqlite_ident(src_alias)
    );
    evaluate_assignment(sess, tgt_meta, &eval_sql, &ctx.params, target_cols)
}

fn apply_merge_insert(
    sess: &mut Session, tgt_meta: &TableMeta, assignment: MergeAssignment,
) -> Result<(i64, Vec<SqlValue>), SqlError> {
    let key = tgt_meta.storage_rowid()?;
    let MergeAssignment { columns: target_cols, values: mut ins_vals } = assignment;
    let mut col_names: Vec<String> = target_cols.iter().map(|&i| sqlite_ident(&tgt_meta.columns[i].name)).collect();
    if let Some(id) = tgt_meta.custom_identity()
        && !target_cols.iter().any(|&i| tgt_meta.columns[i].is_identity)
    {
        let value = sess.identity_range(tgt_meta, id)?.at(0)?;
        col_names.push(sqlite_ident(&id.name));
        ins_vals.push(SqlValue::BigInt(value));
    }
    let placeholders: Vec<String> = (1..=col_names.len()).map(|i| format!("?{i}")).collect();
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
    let inserted = read.into_iter().next().ok_or_else(|| SqlError::internal("MERGE insert target disappeared."))?;
    if let Some(pos) = tgt_meta.columns.iter().position(|c| c.is_identity) {
        let identity = inserted.1[pos].as_i64()?.ok_or_else(|| SqlError::internal("Missing MERGE identity."))?;
        sess.set_last_identity(identity);
    }
    Ok(inserted)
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
