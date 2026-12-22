use std::collections::HashSet;

use pockettsql_binder::{
    BindContext, Clause, ScopeColumn, column_default, lower_in, bind_select, checked_assignment, lower_expr, sql_value_to_sqlite_param, sqlite_ident,
    sqlite_value_to_sql_value,
};
use pockettsql_catalog::TableMeta;
use pockettsql_parser::{
    Expr, MergeMatchedAction, MergeStmt, MergeWhen, QuerySpec, SelectItem,
    SelectStmt, SetExpr, TableFactor, TableRef, TriggerEvent,
};
use pockettsql_types::{ColumnMeta, ExecOutput, SqlError, SqlType, SqlValue};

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
            MergeWhen::NotMatchedByTarget { columns, values, .. } => {
                validate_write_columns(columns.iter())?;
                sess.validate_identity_insert(tgt_meta, columns)?;
                for (name, expr) in columns.iter().zip(values) {
                    let col = tgt_meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name))
                        .ok_or_else(|| SqlError::invalid_column(name))?;
                    col.validate_insert_value(matches!(expr, Expr::Default))?;
                }
            }
            MergeWhen::Matched { action, .. } | MergeWhen::NotMatchedBySource { action, .. } => {
                if let MergeMatchedAction::Update(sets) = action {
                    validate_write_columns(sets.iter().map(|(name, _)| name))?;
                    for (name, _) in sets {
                        tgt_meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name))
                            .ok_or_else(|| SqlError::invalid_column(name))?.validate_update()?;
                    }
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
    let mut transitions: Vec<_> = sess.merge_trigger_events(tgt_meta, action_events(m), direct_output, m.target_alias.as_deref().unwrap_or(&m.target.display()))?
        .into_iter().map(|event| TransitionRows { event, inserted: Vec::new(), deleted: Vec::new() }).collect();
    let key = tgt_meta.storage_rowid()?;
    let mut matched_rowids: HashSet<i64> = HashSet::new();
    // Freeze the join and action predicates before applying any mutation.
    // A source row cannot match a row inserted or changed by an earlier action.
    let mut modified = HashSet::new();
    let empty_src = vec![SqlValue::Null; src_cols.len()];
    let mut pending = Vec::new();

    let mut output = m.output.as_ref().map(|out| crate::transition_output::TransitionOutput::bind(
        sess, out, tgt_meta, Some((src_alias, src_cols, m)), None, None,
    )).transpose()?;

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
                                concat!(
                                    "The MERGE statement attempted to UPDATE or DELETE the same row more than once. ",
                                    "This happens when a target row matches more than one source row. ",
                                    "A MERGE statement cannot UPDATE/DELETE the same row of the target table multiple times. ",
                                    "Refine the ON clause to ensure a target row matches at most one source row, ",
                                    "or use the GROUP BY clause to group the source rows."
                                )));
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
    // The server checks references after the last row.
    sess.defer_foreign_keys(true)?;
    let mut stored = false;
    let applied = (|| {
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
        if let Some(out) = &mut output {
            let verb = match event {
                TriggerEvent::Insert => "INSERT",
                TriggerEvent::Update => "UPDATE",
                TriggerEvent::Delete => "DELETE",
            };
            out.push(sess, new.as_deref(), old.as_deref(), Some((source, verb)))?;
        }
        stored |= event != TriggerEvent::Delete;
        if let Some(rows) = transitions.iter_mut().find(|t| t.event == event) {
            rows.deleted.extend(old);
            rows.inserted.extend(new);
        }
    }
        sess.check_deferred_foreign_keys(stored)
    })();
    sess.defer_foreign_keys(false)?;
    applied?;
    sess.set_rowcount(affected);
    if let Some(out) = output {
        out.finish(sess, outputs)?;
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
        TableFactor::Nested(_) => String::new(),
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
        if matches!(expr, Expr::Default) {
            eval_proj.push(column_default(col, tgt_meta, &mut ctx)?.unwrap_or_else(|| "NULL".into()));
            target_col_indices.push(cidx);
            continue;
        }
        let be = lower_in(Clause::Set, expr, &mut ctx, &scope)?;
        eval_proj.push(checked_assignment(be, &col.sql_type, &tgt_meta.schema_name,
            &tgt_meta.table_name, &col.name, &mut ctx)?);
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
        return Err(SqlError::new(213, 16, 1, "Column name or number of supplied values does not match table definition."));
    }

    let (src_cte, params, scope) = build_single_source_row_cte(src_alias, src_cols, src_vals);
    let mut ctx = BindContext::new(sess.conn(), sess);
    ctx.params = params;
    let mut eval_proj = Vec::with_capacity(values.len());
    for (v, &index) in values.iter().zip(&target_cols) {
        let col = &tgt_meta.columns[index];
        if col.sql_type == SqlType::RowVersion && matches!(v, Expr::Default) {
            eval_proj.push("zeroblob(8)".into());
            continue;
        }
        if matches!(v, Expr::Default) {
            eval_proj.push(column_default(col, tgt_meta, &mut ctx)?.unwrap_or_else(|| "NULL".into()));
            continue;
        }
        let be = lower_in(Clause::Values, v, &mut ctx, &scope)?;
        eval_proj.push(checked_assignment(be, &col.sql_type, &tgt_meta.schema_name,
            &tgt_meta.table_name, &col.name, &mut ctx)?);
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
        let value = sess.identity_range(tgt_meta.object_id, id)?.at(0)?;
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
