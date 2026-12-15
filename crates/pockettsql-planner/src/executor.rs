use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};

use chrono::{DateTime, Datelike, NaiveDate};
use pockettsql_binder::{
    SessionVarsView, sql_value_to_sqlite_param, sqlite_ident, sqlite_value_to_sql_value,
};
use pockettsql_parser::{BinaryOp, Expr, FunctionArg, OrderByExpr, UnaryOp};
use pockettsql_types::{ColumnMeta, ResultSet, SqlDecimal, SqlError, SqlType, SqlValue};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params_from_iter};

use crate::key::SqlKey;
use crate::plan::{
    AggFuncKind, AggSpec, JoinOp, PhysicalPlan, PlannerConfig, RelScanSpec, RowColMeta,
};

pub type ExecRow = Vec<SqlValue>;

#[derive(Debug, Clone)]
struct DynamicRangeFilter {
    col_lower: String,
    min_val: SqlValue,
    max_val: SqlValue,
}

#[derive(Debug, Clone)]
pub struct RowSchema {
    cols: Vec<RowColMeta>,
}

impl RowSchema {
    pub fn from_vec(cols: Vec<RowColMeta>) -> Self {
        Self { cols }
    }

    pub fn resolve_slot(&self, expr: &Expr) -> Option<usize> {
        match expr {
            Expr::CompoundIdent(parts) if parts.len() == 2 => {
                let a = parts[0].to_ascii_lowercase();
                let c = parts[1].to_ascii_lowercase();
                if let Some(pos) = self
                    .cols
                    .iter()
                    .position(|m| m.alias_lower == a && m.col_lower == c)
                {
                    return Some(pos);
                }
                self.cols
                    .iter()
                    .position(|m| m.rel_idx == usize::MAX && m.col_lower == c)
            }
            Expr::Ident(name) | Expr::QuotedIdent(name) => {
                let low = name.to_ascii_lowercase();
                self.cols.iter().position(|m| m.col_lower == low)
            }
            _ => None,
        }
    }

    pub fn col_ci_as(&self, expr: &Expr) -> bool {
        self.resolve_slot(expr)
            .map(|i| self.cols[i].ci_as)
            .unwrap_or(true)
    }

    pub fn len(&self) -> usize {
        self.cols.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cols.is_empty()
    }
}

#[derive(Debug, Clone)]
struct VarsSnapshot {
    vars: HashMap<String, (SqlType, SqlValue)>,
    sys_vars: HashMap<String, (SqlType, SqlValue)>,
    db_name: String,
    user_name: String,
    compat: i32,
    unmask: bool,
}

impl SessionVarsView for VarsSnapshot {
    fn get_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
        self.vars.get(&name.to_ascii_lowercase()).cloned()
    }
    fn get_sys_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
        self.sys_vars.get(&name.to_ascii_lowercase()).cloned()
    }
    fn last_identity(&self) -> Option<i64> {
        None
    }
    fn last_catch_error(&self) -> Option<&SqlError> {
        None
    }
    fn current_user(&self) -> &str {
        &self.user_name
    }
    fn has_unmask(&self) -> bool {
        self.unmask
    }
    fn compat_level(&self) -> i32 {
        self.compat
    }
    fn current_database(&self) -> String {
        self.db_name.clone()
    }
}

fn collect_vars_from_expr(
    expr: &Expr,
    src: &dyn SessionVarsView,
    snap: &mut VarsSnapshot,
) {
    match expr {
        Expr::Var(n) => {
            let k = n.to_ascii_lowercase();
            if !snap.vars.contains_key(&k)
                && let Some(val) = src.get_var(n)
            {
                snap.vars.insert(k, val);
            }
        }
        Expr::SysVar(n) => {
            let k = n.to_ascii_lowercase();
            if !snap.sys_vars.contains_key(&k)
                && let Some(val) = src.get_sys_var(n)
            {
                snap.sys_vars.insert(k, val);
            }
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            collect_vars_from_expr(expr, src, snap);
        }
        Expr::Convert { expr, style, .. } => {
            collect_vars_from_expr(expr, src, snap);
            if let Some(s) = style {
                collect_vars_from_expr(s, src, snap);
            }
        }
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            collect_vars_from_expr(left, src, snap);
            collect_vars_from_expr(right, src, snap);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_vars_from_expr(expr, src, snap);
            collect_vars_from_expr(low, src, snap);
            collect_vars_from_expr(high, src, snap);
        }
        Expr::InList { expr, list, .. } => {
            collect_vars_from_expr(expr, src, snap);
            for item in list {
                collect_vars_from_expr(item, src, snap);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            collect_vars_from_expr(expr, src, snap);
            collect_vars_from_expr(pattern, src, snap);
            if let Some(e) = escape {
                collect_vars_from_expr(e, src, snap);
            }
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            if let Some(o) = operand {
                collect_vars_from_expr(o, src, snap);
            }
            for (w, t) in when_clauses {
                collect_vars_from_expr(w, src, snap);
                collect_vars_from_expr(t, src, snap);
            }
            if let Some(e) = else_clause {
                collect_vars_from_expr(e, src, snap);
            }
        }
        Expr::FunctionCall { args, .. } => {
            for a in args {
                if let FunctionArg::Expr(e) = a {
                    collect_vars_from_expr(e, src, snap);
                }
            }
        }
        _ => {}
    }
}

fn snapshot_vars(plan: &PhysicalPlan, vars: &dyn SessionVarsView) -> VarsSnapshot {
    let mut snap = VarsSnapshot {
        vars: HashMap::new(),
        sys_vars: HashMap::new(),
        db_name: vars.current_database(),
        user_name: vars.current_user().to_string(),
        compat: vars.compat_level(),
        unmask: vars.has_unmask(),
    };
    fn walk(p: &PhysicalPlan, src: &dyn SessionVarsView, snap: &mut VarsSnapshot) {
        match p {
            PhysicalPlan::SeqScan { rel, .. }
            | PhysicalPlan::ParallelSeqScan { rel, .. }
            | PhysicalPlan::IndexSeek { rel, .. } => {
                for f in &rel.base_filters {
                    collect_vars_from_expr(f, src, snap);
                }
            }
            PhysicalPlan::MinMaxIndexAgg { rel, targets, .. } => {
                for f in &rel.base_filters {
                    collect_vars_from_expr(f, src, snap);
                }
                for t in targets {
                    for (_, e) in &t.eq_preds {
                        collect_vars_from_expr(e, src, snap);
                    }
                }
            }
            PhysicalPlan::Filter { child, pred, .. } => {
                walk(child, src, snap);
                collect_vars_from_expr(pred, src, snap);
            }
            PhysicalPlan::HashJoin {
                left,
                right,
                eq_keys,
                extra_preds,
                ..
            } => {
                walk(left, src, snap);
                walk(right, src, snap);
                for (l, r) in eq_keys {
                    collect_vars_from_expr(l, src, snap);
                    collect_vars_from_expr(r, src, snap);
                }
                for e in extra_preds {
                    collect_vars_from_expr(e, src, snap);
                }
            }
            PhysicalPlan::MergeJoin {
                left,
                right,
                eq_keys,
                extra_preds,
                ..
            } => {
                walk(left, src, snap);
                walk(right, src, snap);
                for (l, r, _) in eq_keys {
                    collect_vars_from_expr(l, src, snap);
                    collect_vars_from_expr(r, src, snap);
                }
                for e in extra_preds {
                    collect_vars_from_expr(e, src, snap);
                }
            }
            PhysicalPlan::NestedLoopJoin {
                left,
                right,
                extra_preds,
                ..
            } => {
                walk(left, src, snap);
                walk(right, src, snap);
                for e in extra_preds {
                    collect_vars_from_expr(e, src, snap);
                }
            }
            PhysicalPlan::ParallelHashAggregate {
                child,
                group_by,
                aggs,
                having,
                ..
            } => {
                walk(child, src, snap);
                for (e, _) in group_by {
                    collect_vars_from_expr(e, src, snap);
                }
                for a in aggs {
                    match &a.kind {
                        AggFuncKind::CountExpr(e)
                        | AggFuncKind::CountDistinct(e)
                        | AggFuncKind::Sum(e)
                        | AggFuncKind::Avg(e)
                        | AggFuncKind::Min(e)
                        | AggFuncKind::Max(e) => collect_vars_from_expr(e, src, snap),
                        AggFuncKind::CombineAvg {
                            sum_expr,
                            count_expr,
                        } => {
                            collect_vars_from_expr(sum_expr, src, snap);
                            collect_vars_from_expr(count_expr, src, snap);
                        }
                        AggFuncKind::CountStar => {}
                    }
                }
                if let Some(h) = having {
                    collect_vars_from_expr(h, src, snap);
                }
            }
            PhysicalPlan::Memoize {
                child, cache_keys, ..
            } => {
                walk(child, src, snap);
                for k in cache_keys {
                    collect_vars_from_expr(k, src, snap);
                }
            }
            PhysicalPlan::Sort {
                child, order_by, ..
            }
            | PhysicalPlan::IncrementalSort {
                child, order_by, ..
            }
            | PhysicalPlan::TopNHeapSort {
                child, order_by, ..
            } => {
                walk(child, src, snap);
                for o in order_by {
                    collect_vars_from_expr(&o.expr, src, snap);
                }
            }
            PhysicalPlan::Limit { child, .. } | PhysicalPlan::Distinct { child, .. } => {
                walk(child, src, snap);
            }
            PhysicalPlan::Project { child, items, .. } => {
                walk(child, src, snap);
                for (e, _) in items {
                    collect_vars_from_expr(e, src, snap);
                }
            }
        }
    }
    walk(plan, vars, &mut snap);
    snap
}

/// Top-level plan executor returning the materialized `ResultSet`.
pub fn execute_plan(
    plan: &PhysicalPlan,
    conn: &Connection,
    vars: &dyn SessionVarsView,
    cfg: &PlannerConfig,
) -> Result<ResultSet, SqlError> {
    let vars_snap = snapshot_vars(plan, vars);
    match plan {
        PhysicalPlan::Project { child, items, .. } => {
            let child_schema = RowSchema::from_vec(child.output_schema());
            let child_rows = execute_node(child, conn, &vars_snap, cfg, None)?;
            let mut out_rows = Vec::with_capacity(child_rows.len());
            for r in &child_rows {
                let mut proj = Vec::with_capacity(items.len());
                for (expr, _) in items {
                    proj.push(eval_expr(expr, r, &child_schema, &vars_snap)?);
                }
                out_rows.push(proj);
            }
            let columns: Vec<ColumnMeta> = items.iter().map(|(_, cm)| cm.clone()).collect();
            Ok(ResultSet {
                columns,
                rows: out_rows,
            })
        }
        other => {
            let schema = other.output_schema();
            let rows = execute_node(other, conn, &vars_snap, cfg, None)?;
            let columns = schema
                .into_iter()
                .map(|m| ColumnMeta::new(m.col_name, m.sql_type, m.nullable, false))
                .collect();
            Ok(ResultSet { columns, rows })
        }
    }
}

fn execute_node(
    plan: &PhysicalPlan,
    conn: &Connection,
    vars: &VarsSnapshot,
    cfg: &PlannerConfig,
    dyn_range: Option<&DynamicRangeFilter>,
) -> Result<Vec<ExecRow>, SqlError> {
    match plan {
        PhysicalPlan::SeqScan { rel, pathkeys, .. } => {
            exec_seq_scan(rel, pathkeys, conn, vars, dyn_range)
        }
        PhysicalPlan::ParallelSeqScan { rel, workers, .. } => {
            exec_parallel_scan(rel, *workers, conn, vars, cfg, dyn_range)
        }
        PhysicalPlan::IndexSeek { rel, seek, .. } => exec_index_seek(rel, seek, conn, vars),
        PhysicalPlan::MinMaxIndexAgg { rel, targets, .. } => {
            exec_minmax_index_agg(rel, targets, conn, vars)
        }
        PhysicalPlan::Filter { child, pred, .. } => {
            let schema = RowSchema::from_vec(child.output_schema());
            let rows = execute_node(child, conn, vars, cfg, dyn_range)?;
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                if eval_predicate(pred, &r, &schema, vars)? {
                    out.push(r);
                }
            }
            Ok(out)
        }
        PhysicalPlan::HashJoin {
            left,
            right,
            join_type,
            eq_keys,
            extra_preds,
            build_right,
            inner_unique,
            parallel,
            workers,
            push_minmax,
            probe_mcv,
            ..
        } => exec_hash_join(
            left,
            right,
            *join_type,
            eq_keys,
            extra_preds,
            *build_right,
            *inner_unique,
            *parallel,
            *workers,
            *push_minmax,
            probe_mcv,
            conn,
            vars,
            cfg,
        ),
        PhysicalPlan::MergeJoin {
            left,
            right,
            join_type,
            eq_keys,
            extra_preds,
            inner_unique,
            ..
        } => exec_merge_join(
            left,
            right,
            *join_type,
            eq_keys,
            extra_preds,
            *inner_unique,
            conn,
            vars,
            cfg,
        ),
        PhysicalPlan::NestedLoopJoin {
            left,
            right,
            join_type,
            extra_preds,
            inner_unique,
            ..
        } => exec_nested_loop(
            left,
            right,
            *join_type,
            extra_preds,
            *inner_unique,
            conn,
            vars,
            cfg,
        ),
        PhysicalPlan::Memoize { child, .. } => execute_node(child, conn, vars, cfg, None),
        PhysicalPlan::ParallelHashAggregate {
            child,
            group_by,
            aggs,
            having,
            workers,
            ..
        } => exec_parallel_hash_agg(child, group_by, aggs, having.as_ref(), *workers, conn, vars, cfg),
        PhysicalPlan::Sort {
            child, order_by, ..
        } => {
            let schema = RowSchema::from_vec(child.output_schema());
            let rows = execute_node(child, conn, vars, cfg, None)?;
            exec_sort(rows, order_by, &schema, vars)
        }
        PhysicalPlan::IncrementalSort {
            child,
            presorted_keys,
            order_by,
            limit,
            offset,
            ..
        } => {
            let schema = RowSchema::from_vec(child.output_schema());
            let rows = execute_node(child, conn, vars, cfg, None)?;
            exec_incremental_sort(rows, *presorted_keys, order_by, *limit, *offset, &schema, vars)
        }
        PhysicalPlan::TopNHeapSort {
            child,
            order_by,
            limit,
            offset,
            ..
        } => {
            let schema = RowSchema::from_vec(child.output_schema());
            let rows = execute_node(child, conn, vars, cfg, None)?;
            exec_top_n_sort(rows, order_by, *limit, *offset, &schema, vars)
        }
        PhysicalPlan::Limit {
            child,
            limit,
            offset,
            ..
        } => {
            let rows = execute_node(child, conn, vars, cfg, None)?;
            let iter = rows.into_iter().skip(*offset);
            Ok(match limit {
                Some(l) => iter.take(*l).collect(),
                None => iter.collect(),
            })
        }
        PhysicalPlan::Distinct { child, .. } => {
            let schema = RowSchema::from_vec(child.output_schema());
            let rows = execute_node(child, conn, vars, cfg, None)?;
            let mut seen = HashSet::with_capacity(rows.len());
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                let key: Vec<SqlKey> = r
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        let ci = schema.cols.get(i).map(|c| c.ci_as).unwrap_or(true);
                        SqlKey::from_sql_value(v, ci)
                    })
                    .collect();
                if seen.insert(key) {
                    out.push(r);
                }
            }
            Ok(out)
        }
        PhysicalPlan::Project { child, items, .. } => {
            let child_schema = RowSchema::from_vec(child.output_schema());
            let rows = execute_node(child, conn, vars, cfg, None)?;
            let mut out = Vec::with_capacity(rows.len());
            for r in &rows {
                let mut proj = Vec::with_capacity(items.len());
                for (expr, _) in items {
                    proj.push(eval_expr(expr, r, &child_schema, vars)?);
                }
                out.push(proj);
            }
            Ok(out)
        }
    }
}

fn translate_simple_sqlite_filter(
    rel: &RelScanSpec,
    vars: &dyn SessionVarsView,
    dyn_range: Option<&DynamicRangeFilter>,
) -> (Vec<String>, Vec<rusqlite::types::Value>) {
    let mut clauses = Vec::new();
    let mut bind_params = Vec::new();

    for f in &rel.base_filters {
        if let Expr::BinaryOp { op, left, right } = f
            && matches!(
                op,
                BinaryOp::Eq | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
            )
            && let Some((col_name, lit_expr, eff_op)) = match (
                crate::stats::extract_col_ref(left),
                crate::stats::extract_col_ref(right),
            ) {
                (Some((_, c)), None) => Some((c, right.as_ref(), *op)),
                (None, Some((_, c))) => {
                    let flipped = match op {
                        BinaryOp::Lt => BinaryOp::Gt,
                        BinaryOp::Le => BinaryOp::Ge,
                        BinaryOp::Gt => BinaryOp::Lt,
                        BinaryOp::Ge => BinaryOp::Le,
                        x => *x,
                    };
                    Some((c, left.as_ref(), flipped))
                }
                _ => None,
            }
            && let Some((col_meta, _)) = rel
                .table_meta
                .columns
                .iter()
                .enumerate()
                .find(|(_, c)| c.name.eq_ignore_ascii_case(&col_name))
                .map(|(i, c)| (c, i))
            && let Some(sql_val) = eval_pure_const(lit_expr, vars)
        {
            if matches!(
                col_meta.sql_type,
                SqlType::Bit
                    | SqlType::TinyInt
                    | SqlType::SmallInt
                    | SqlType::Int
                    | SqlType::BigInt
                    | SqlType::Float
                    | SqlType::Real
            ) {
                let op_str = match eff_op {
                    BinaryOp::Eq => "=",
                    BinaryOp::Lt => "<",
                    BinaryOp::Le => "<=",
                    BinaryOp::Gt => ">",
                    BinaryOp::Ge => ">=",
                    _ => "=",
                };
                clauses.push(format!("{} {op_str} ?", sqlite_ident(&col_meta.name)));
                bind_params.push(sql_value_to_sqlite_param(&sql_val));
            } else if matches!(col_meta.sql_type, SqlType::UniqueIdentifier)
                && eff_op == BinaryOp::Eq
                && let Some(guid_val) = coerce_to_guid(&sql_val)
            {
                clauses.push(format!("{} = ?", sqlite_ident(&col_meta.name)));
                bind_params.push(sql_value_to_sqlite_param(&guid_val));
            }
        }
    }

    if let Some(dr) = dyn_range
        && let Some(col_meta) = rel
            .table_meta
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(&dr.col_lower))
        && matches!(
            col_meta.sql_type,
            SqlType::Bit
                | SqlType::TinyInt
                | SqlType::SmallInt
                | SqlType::Int
                | SqlType::BigInt
                | SqlType::Float
                | SqlType::Real
        )
    {
        let col_q = sqlite_ident(&col_meta.name);
        clauses.push(format!("{col_q} >= ? AND {col_q} <= ?"));
        bind_params.push(sql_value_to_sqlite_param(&dr.min_val));
        bind_params.push(sql_value_to_sqlite_param(&dr.max_val));
    }

    (clauses, bind_params)
}

fn scan_sqlite_conn(
    conn: &Connection,
    sql: &str,
    params: &[rusqlite::types::Value],
    rel: &RelScanSpec,
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<Vec<ExecRow>, SqlError> {
    let mut stmt = conn
        .prepare_cached(sql)
        .map_err(|e| SqlError::internal(format!("planner scan prepare failed: {e}")))?;
    let mut rows = stmt
        .query(params_from_iter(params.iter()))
        .map_err(|e| SqlError::internal(format!("planner scan query failed: {e}")))?;
    let mut out = Vec::new();
    let n_cols = rel.needed_cols.len();
    while let Some(r) = rows
        .next()
        .map_err(|e| SqlError::internal(format!("planner scan row failed: {e}")))?
    {
        let mut row = Vec::with_capacity(n_cols);
        for (i, (_, ty, _, _)) in rel.needed_cols.iter().enumerate() {
            let vr = r
                .get_ref(i)
                .map_err(|e| SqlError::internal(format!("planner scan cell failed: {e}")))?;
            row.push(sqlite_value_to_sql_value(vr, ty)?);
        }
        let mut keep = true;
        for f in &rel.base_filters {
            if !eval_predicate(f, &row, schema, vars)? {
                keep = false;
                break;
            }
        }
        if keep {
            out.push(row);
        }
    }
    Ok(out)
}

fn exec_seq_scan(
    rel: &RelScanSpec,
    pathkeys: &[crate::plan::PathKey],
    conn: &Connection,
    vars: &dyn SessionVarsView,
    dyn_range: Option<&DynamicRangeFilter>,
) -> Result<Vec<ExecRow>, SqlError> {
    let schema = RowSchema::from_vec(rel.row_schema());
    let cols_sql: Vec<String> = rel
        .needed_cols
        .iter()
        .map(|(n, _, _, _)| sqlite_ident(n))
        .collect();
    let (where_clauses, params) = translate_simple_sqlite_filter(rel, vars, dyn_range);
    let where_str = if where_clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", where_clauses.join(" AND "))
    };
    let order_cols: Vec<String> = pathkeys
        .iter()
        .filter_map(|(_, col_low, asc)| {
            rel.table_meta
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(col_low))
                .map(|c| {
                    let dir = if *asc { "ASC" } else { "DESC" };
                    format!("{} {dir}", sqlite_ident(&c.name))
                })
        })
        .collect();
    let order_str = if order_cols.is_empty() {
        String::new()
    } else {
        format!(" ORDER BY {}", order_cols.join(", "))
    };
    let sql = format!(
        "SELECT {} FROM {}{where_str}{order_str}",
        cols_sql.join(", "),
        sqlite_ident(&rel.table_meta.physical_name)
    );
    scan_sqlite_conn(conn, &sql, &params, rel, &schema, vars)
}

fn exec_index_seek(
    rel: &RelScanSpec,
    seek: &crate::plan::IndexSeekSpec,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<Vec<ExecRow>, SqlError> {
    let schema = RowSchema::from_vec(rel.row_schema());
    let cols_sql: Vec<String> = rel
        .needed_cols
        .iter()
        .map(|(n, _, _, _)| sqlite_ident(n))
        .collect();

    let mut clauses = Vec::new();
    let mut params = Vec::new();

    for (col_low, val_expr) in &seek.eq_preds {
        if let Some(c) = rel
            .table_meta
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col_low))
            && let Some(sv) = eval_pure_const(val_expr, vars)
        {
            if matches!(
                c.sql_type,
                SqlType::Bit
                    | SqlType::TinyInt
                    | SqlType::SmallInt
                    | SqlType::Int
                    | SqlType::BigInt
                    | SqlType::Float
                    | SqlType::Real
            ) {
                clauses.push(format!("{} = ?", sqlite_ident(&c.name)));
                params.push(sql_value_to_sqlite_param(&sv));
            } else if matches!(c.sql_type, SqlType::UniqueIdentifier)
                && let Some(guid_val) = coerce_to_guid(&sv)
            {
                clauses.push(format!("{} = ?", sqlite_ident(&c.name)));
                params.push(sql_value_to_sqlite_param(&guid_val));
            }
        }
    }
    for (col_low, op, val_expr) in &seek.range_preds {
        if let Some(c) = rel
            .table_meta
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col_low))
            && matches!(
                c.sql_type,
                SqlType::Bit
                    | SqlType::TinyInt
                    | SqlType::SmallInt
                    | SqlType::Int
                    | SqlType::BigInt
                    | SqlType::Float
                    | SqlType::Real
            )
            && let Some(sv) = eval_pure_const(val_expr, vars)
        {
            let op_s = match op {
                BinaryOp::Lt => "<",
                BinaryOp::Le => "<=",
                BinaryOp::Gt => ">",
                BinaryOp::Ge => ">=",
                _ => "=",
            };
            clauses.push(format!("{} {op_s} ?", sqlite_ident(&c.name)));
            params.push(sql_value_to_sqlite_param(&sv));
        }
    }

    let where_str = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    let order_cols: Vec<String> = seek.key_cols.iter().map(|c| sqlite_ident(c)).collect();
    let order_str = if order_cols.is_empty() {
        String::new()
    } else {
        format!(" ORDER BY {}", order_cols.join(", "))
    };
    let sql = format!(
        "SELECT {} FROM {}{where_str}{order_str}",
        cols_sql.join(", "),
        sqlite_ident(&rel.table_meta.physical_name)
    );
    scan_sqlite_conn(conn, &sql, &params, rel, &schema, vars)
}

fn exec_parallel_scan(
    rel: &RelScanSpec,
    workers: usize,
    conn: &Connection,
    vars: &VarsSnapshot,
    cfg: &PlannerConfig,
    dyn_range: Option<&DynamicRangeFilter>,
) -> Result<Vec<ExecRow>, SqlError> {
    let Some(db_path) = cfg
        .parallel_db_path
        .as_ref()
        .filter(|_| cfg.allow_parallel_disk() && rel.table_meta.filegroup == "PRIMARY")
    else {
        return exec_seq_scan(rel, &[], conn, vars, dyn_range);
    };

    let phys_q = sqlite_ident(&rel.table_meta.physical_name);
    let bounds_sql = format!("SELECT MIN(_rowid_), MAX(_rowid_) FROM {phys_q}");
    let Ok((Some(min_id), Some(max_id))) = conn.query_row(&bounds_sql, [], |r| {
        Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?))
    }) else {
        // Without rowid table or empty table
        return exec_seq_scan(rel, &[], conn, vars, dyn_range);
    };

    let span = (max_id - min_id + 1).max(0);
    if span < 512 || workers <= 1 {
        return exec_seq_scan(rel, &[], conn, vars, dyn_range);
    }

    let n_threads = workers.min((span as usize) / 256).max(1);
    if n_threads <= 1 {
        return exec_seq_scan(rel, &[], conn, vars, dyn_range);
    }

    let cols_sql: Vec<String> = rel
        .needed_cols
        .iter()
        .map(|(n, _, _, _)| sqlite_ident(n))
        .collect();
    let (extra_where, extra_params) = translate_simple_sqlite_filter(rel, vars, dyn_range);
    let extra_sql = if extra_where.is_empty() {
        String::new()
    } else {
        format!(" AND {}", extra_where.join(" AND "))
    };
    let sql = format!(
        "SELECT {} FROM {phys_q} WHERE _rowid_ >= ?1 AND _rowid_ <= ?2{extra_sql}",
        cols_sql.join(", ")
    );
    let schema = RowSchema::from_vec(rel.row_schema());

    let chunk_size = (span + n_threads as i64 - 1) / n_threads as i64;
    let mut ranges = Vec::with_capacity(n_threads);
    for t in 0..n_threads {
        let lo = min_id + (t as i64) * chunk_size;
        if lo > max_id {
            break;
        }
        let hi = (lo + chunk_size - 1).min(max_id);
        ranges.push((lo, hi));
    }

    let results: Vec<Result<Vec<ExecRow>, SqlError>> = std::thread::scope(|s| {
        let handles: Vec<_> = ranges
            .into_iter()
            .map(|(lo, hi)| {
                let sql_ref = &sql;
                let extra_ref = &extra_params;
                let schema_ref = &schema;
                s.spawn(move || {
                    let rconn = Connection::open_with_flags(
                        db_path,
                        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    )
                    .map_err(|e| SqlError::internal(format!("parallel read open failed: {e}")))?;
                    let _ = rconn.execute_batch("PRAGMA mmap_size = 268435456; PRAGMA temp_store = MEMORY;");
                    let mut p = Vec::with_capacity(2 + extra_ref.len());
                    p.push(rusqlite::types::Value::Integer(lo));
                    p.push(rusqlite::types::Value::Integer(hi));
                    p.extend(extra_ref.iter().cloned());
                    scan_sqlite_conn(&rconn, sql_ref, &p, rel, schema_ref, vars)
                })
            })
            .collect();
        handles.into_iter().map(|h| {
            h.join().unwrap_or_else(|_| Err(SqlError::internal("parallel worker panicked")))
        }).collect()
    });

    let mut combined = Vec::new();
    for res in results {
        combined.extend(res?);
    }
    Ok(combined)
}

static SPILL_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempSpillDir(PathBuf);

impl TempSpillDir {
    fn new() -> Result<Self, SqlError> {
        let id = SPILL_DIR_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pockettsql_hash_spill_{}_{}",
            std::process::id(),
            id
        ));
        std::fs::create_dir_all(&dir).map_err(|e| SqlError::internal(e.to_string()))?;
        Ok(Self(dir))
    }
}

impl Drop for TempSpillDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn approx_value_bytes(v: &SqlValue) -> usize {
    match v {
        SqlValue::String(s) => 24 + s.len(),
        SqlValue::Binary(b) => 24 + b.len(),
        SqlValue::Variant { value, .. } => 40 + approx_value_bytes(value),
        _ => 24,
    }
}

fn approx_row_bytes(row: &[SqlValue]) -> usize {
    row.iter().map(approx_value_bytes).sum::<usize>() + 24
}

fn write_sql_value_bin(w: &mut impl Write, v: &SqlValue) -> std::io::Result<()> {
    match v {
        SqlValue::Null => w.write_all(&[0]),
        SqlValue::Bit(b) => w.write_all(&[1, u8::from(*b)]),
        SqlValue::TinyInt(x) => w.write_all(&[2, *x]),
        SqlValue::SmallInt(x) => {
            w.write_all(&[3])?;
            w.write_all(&x.to_le_bytes())
        }
        SqlValue::Int(x) => {
            w.write_all(&[4])?;
            w.write_all(&x.to_le_bytes())
        }
        SqlValue::BigInt(x) => {
            w.write_all(&[5])?;
            w.write_all(&x.to_le_bytes())
        }
        SqlValue::Real(x) => {
            w.write_all(&[6])?;
            w.write_all(&x.to_le_bytes())
        }
        SqlValue::Float(x) => {
            w.write_all(&[7])?;
            w.write_all(&x.to_le_bytes())
        }
        SqlValue::Decimal(d) => {
            w.write_all(&[8, d.scale])?;
            w.write_all(&d.unscaled.to_le_bytes())
        }
        SqlValue::String(s) => {
            let b = s.as_bytes();
            w.write_all(&[9])?;
            w.write_all(&(b.len() as u32).to_le_bytes())?;
            w.write_all(b)
        }
        SqlValue::Binary(b) => {
            w.write_all(&[10])?;
            w.write_all(&(b.len() as u32).to_le_bytes())?;
            w.write_all(b)
        }
        SqlValue::Guid(g) => {
            w.write_all(&[11])?;
            w.write_all(g)
        }
        SqlValue::Date(d) => {
            w.write_all(&[12])?;
            w.write_all(&d.num_days_from_ce().to_le_bytes())
        }
        SqlValue::DateTime2(dt) => {
            w.write_all(&[13])?;
            w.write_all(&dt.and_utc().timestamp().to_le_bytes())?;
            w.write_all(&dt.and_utc().timestamp_subsec_nanos().to_le_bytes())
        }
        SqlValue::DateTimeOffset { dt, offset_minutes } => {
            w.write_all(&[14])?;
            w.write_all(&dt.and_utc().timestamp().to_le_bytes())?;
            w.write_all(&dt.and_utc().timestamp_subsec_nanos().to_le_bytes())?;
            w.write_all(&offset_minutes.to_le_bytes())
        }
        SqlValue::Variant { value, .. } => {
            w.write_all(&[15])?;
            write_sql_value_bin(w, value)
        }
    }
}

fn read_sql_value_bin(r: &mut impl Read) -> std::io::Result<SqlValue> {
    let mut tag = [0u8; 1];
    r.read_exact(&mut tag)?;
    match tag[0] {
        0 => Ok(SqlValue::Null),
        1 => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            Ok(SqlValue::Bit(b[0] != 0))
        }
        2 => {
            let mut b = [0u8; 1];
            r.read_exact(&mut b)?;
            Ok(SqlValue::TinyInt(b[0]))
        }
        3 => {
            let mut b = [0u8; 2];
            r.read_exact(&mut b)?;
            Ok(SqlValue::SmallInt(i16::from_le_bytes(b)))
        }
        4 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b)?;
            Ok(SqlValue::Int(i32::from_le_bytes(b)))
        }
        5 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            Ok(SqlValue::BigInt(i64::from_le_bytes(b)))
        }
        6 => {
            let mut b = [0u8; 4];
            r.read_exact(&mut b)?;
            Ok(SqlValue::Real(f32::from_le_bytes(b)))
        }
        7 => {
            let mut b = [0u8; 8];
            r.read_exact(&mut b)?;
            Ok(SqlValue::Float(f64::from_le_bytes(b)))
        }
        8 => {
            let mut sc = [0u8; 1];
            let mut ub = [0u8; 16];
            r.read_exact(&mut sc)?;
            r.read_exact(&mut ub)?;
            Ok(SqlValue::Decimal(SqlDecimal {
                unscaled: i128::from_le_bytes(ub),
                scale: sc[0],
            }))
        }
        9 => {
            let mut lb = [0u8; 4];
            r.read_exact(&mut lb)?;
            let mut buf = vec![0u8; u32::from_le_bytes(lb) as usize];
            r.read_exact(&mut buf)?;
            Ok(SqlValue::String(
                String::from_utf8(buf).map_err(std::io::Error::other)?,
            ))
        }
        10 => {
            let mut lb = [0u8; 4];
            r.read_exact(&mut lb)?;
            let mut buf = vec![0u8; u32::from_le_bytes(lb) as usize];
            r.read_exact(&mut buf)?;
            Ok(SqlValue::Binary(buf))
        }
        11 => {
            let mut g = [0u8; 16];
            r.read_exact(&mut g)?;
            Ok(SqlValue::Guid(g))
        }
        12 => {
            let mut db = [0u8; 4];
            r.read_exact(&mut db)?;
            let d = NaiveDate::from_num_days_from_ce_opt(i32::from_le_bytes(db))
                .ok_or_else(|| std::io::Error::other("invalid spilled date"))?;
            Ok(SqlValue::Date(d))
        }
        13 => {
            let mut sb = [0u8; 8];
            let mut nb = [0u8; 4];
            r.read_exact(&mut sb)?;
            r.read_exact(&mut nb)?;
            let dt = DateTime::from_timestamp(i64::from_le_bytes(sb), u32::from_le_bytes(nb))
                .ok_or_else(|| std::io::Error::other("invalid spilled datetime2"))?
                .naive_utc();
            Ok(SqlValue::DateTime2(dt))
        }
        14 => {
            let mut sb = [0u8; 8];
            let mut nb = [0u8; 4];
            let mut ob = [0u8; 2];
            r.read_exact(&mut sb)?;
            r.read_exact(&mut nb)?;
            r.read_exact(&mut ob)?;
            let dt = DateTime::from_timestamp(i64::from_le_bytes(sb), u32::from_le_bytes(nb))
                .ok_or_else(|| std::io::Error::other("invalid spilled datetimeoffset"))?
                .naive_utc();
            Ok(SqlValue::DateTimeOffset {
                dt,
                offset_minutes: i16::from_le_bytes(ob),
            })
        }
        15 => {
            let value = read_sql_value_bin(r)?;
            let base_type = Box::new(value.default_type());
            Ok(SqlValue::Variant {
                base_type,
                value: Box::new(value),
            })
        }
        other => Err(std::io::Error::other(format!("unknown spill tag {other}"))),
    }
}

fn write_row_bin(w: &mut impl Write, row: &[SqlValue]) -> Result<(), SqlError> {
    (|| -> std::io::Result<()> {
        w.write_all(&(row.len() as u32).to_le_bytes())?;
        for v in row {
            write_sql_value_bin(w, v)?;
        }
        Ok(())
    })()
    .map_err(|e| SqlError::internal(format!("hash spill write failed: {e}")))
}

fn read_row_bin_opt(r: &mut impl Read) -> Result<Option<ExecRow>, SqlError> {
    let mut len_buf = [0u8; 4];
    match r.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(SqlError::internal(format!("hash spill read failed: {e}"))),
    }
    let cols = u32::from_le_bytes(len_buf) as usize;
    let mut row = Vec::with_capacity(cols);
    for _ in 0..cols {
        row.push(
            read_sql_value_bin(r)
                .map_err(|e| SqlError::internal(format!("hash spill read value failed: {e}")))?,
        );
    }
    Ok(Some(row))
}

fn partition_of_keys(keys: &[SqlKey], num_batches: usize) -> usize {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    keys.hash(&mut h);
    (h.finish() as usize) % num_batches
}

fn combine_hash_rows(p_row: &[SqlValue], b_row: &[SqlValue], build_right: bool) -> ExecRow {
    let mut combined = Vec::with_capacity(p_row.len() + b_row.len());
    if build_right {
        combined.extend(p_row.iter().cloned());
        combined.extend(b_row.iter().cloned());
    } else {
        combined.extend(b_row.iter().cloned());
        combined.extend(p_row.iter().cloned());
    }
    combined
}

fn make_unmatched_probe_row(
    p_row: &[SqlValue],
    join_type: JoinOp,
    build_right: bool,
    l_width: usize,
    r_width: usize,
) -> ExecRow {
    if join_type == JoinOp::Anti {
        return p_row.to_vec();
    }
    let null_build_len = if build_right { r_width } else { l_width };
    let mut combined = Vec::with_capacity(l_width + r_width);
    if build_right {
        combined.extend(p_row.iter().cloned());
        combined.resize(l_width + null_build_len, SqlValue::Null);
    } else {
        combined.resize(null_build_len, SqlValue::Null);
        combined.extend(p_row.iter().cloned());
    }
    combined
}

fn make_unmatched_build_row(
    b_row: ExecRow,
    build_right: bool,
    l_width: usize,
    r_width: usize,
) -> ExecRow {
    let null_probe_len = if build_right { l_width } else { r_width };
    let mut combined = Vec::with_capacity(l_width + r_width);
    if build_right {
        combined.resize(null_probe_len, SqlValue::Null);
        combined.extend(b_row);
    } else {
        combined.extend(b_row);
        combined.resize(l_width + null_probe_len, SqlValue::Null);
    }
    combined
}

type EvalJoinKeys = Option<(Vec<SqlKey>, Option<SqlValue>)>;

fn eval_join_keys_for_row(
    row: &[SqlValue],
    exprs: &[&Expr],
    ci_flags: &[bool],
    schema: &RowSchema,
    vars: &VarsSnapshot,
) -> Result<EvalJoinKeys, SqlError> {
    let mut keys = Vec::with_capacity(exprs.len());
    let mut first_val = None;
    for (ki, ex) in exprs.iter().enumerate() {
        let val = eval_expr(ex, row, schema, vars)?;
        let k = SqlKey::from_sql_value(&val, ci_flags[ki]);
        if k.is_null() {
            return Ok(None);
        }
        if ki == 0 {
            first_val = Some(val);
        }
        keys.push(k);
    }
    Ok(Some((keys, first_val)))
}

#[allow(clippy::too_many_arguments)]
fn exec_hash_join(
    left: &PhysicalPlan,
    right: &PhysicalPlan,
    join_type: JoinOp,
    eq_keys: &[(Expr, Expr)],
    extra_preds: &[Expr],
    build_right: bool,
    inner_unique: bool,
    parallel: bool,
    workers: usize,
    push_minmax: bool,
    probe_mcv: &[SqlKey],
    conn: &Connection,
    vars: &VarsSnapshot,
    cfg: &PlannerConfig,
) -> Result<Vec<ExecRow>, SqlError> {
    let l_schema = RowSchema::from_vec(left.output_schema());
    let r_schema = RowSchema::from_vec(right.output_schema());
    let l_width = l_schema.len();
    let r_width = r_schema.len();

    let mut out_meta = left.output_schema();
    out_meta.extend(right.output_schema());
    let out_schema = RowSchema::from_vec(out_meta);

    let (build_plan, probe_plan, build_schema, probe_schema) = if build_right {
        (right, left, &r_schema, &l_schema)
    } else {
        (left, right, &l_schema, &r_schema)
    };

    let build_rows = execute_node(build_plan, conn, vars, cfg, None)?;

    // Short-circuit Inner / Semi join if build side is empty!
    if matches!(join_type, JoinOp::Inner | JoinOp::Cross | JoinOp::Semi) && build_rows.is_empty()
    {
        return Ok(Vec::new());
    }

    let build_exprs: Vec<&Expr> = eq_keys
        .iter()
        .map(|(le, re)| if build_right { re } else { le })
        .collect();
    let probe_exprs: Vec<&Expr> = eq_keys
        .iter()
        .map(|(le, re)| if build_right { le } else { re })
        .collect();
    let build_ci: Vec<bool> = build_exprs.iter().map(|e| build_schema.col_ci_as(e)).collect();
    let probe_ci: Vec<bool> = probe_exprs.iter().map(|e| probe_schema.col_ci_as(e)).collect();

    let is_semi = join_type == JoinOp::Semi;
    let is_anti = matches!(join_type, JoinOp::Anti | JoinOp::AntiNullPad);
    let probe_unmatched_emits = match join_type {
        JoinOp::Left | JoinOp::Anti | JoinOp::AntiNullPad => build_right,
        JoinOp::Right => !build_right,
        JoinOp::Full => true,
        JoinOp::Inner | JoinOp::Cross | JoinOp::Semi => false,
    };
    let build_unmatched_emits = match join_type {
        JoinOp::Left => !build_right,
        JoinOp::Right => build_right,
        JoinOp::Full => true,
        JoinOp::Inner | JoinOp::Cross | JoinOp::Semi | JoinOp::Anti | JoinOp::AntiNullPad => {
            false
        }
    };

    // PG 19 `nodeHash.c` #12: Switch to Grace Hash multi-batch spill + MCV `skewBucket` if build exceeds `work_mem`
    let build_bytes: usize = build_rows.iter().map(|r| approx_row_bytes(r)).sum();
    let work_mem = cfg.effective_work_mem_bytes();
    if build_bytes > work_mem && build_rows.len() >= 16 {
        let spill_dir = TempSpillDir::new()?;
        let num_batches = ((build_bytes / work_mem).saturating_mul(2)).clamp(4, 64);
        let skew_keys: HashSet<SqlKey> = probe_mcv
            .iter()
            .filter(|k| !k.is_null())
            .cloned()
            .collect();

        let mut skew_build_rows: Vec<ExecRow> = Vec::new();
        let mut skew_map: HashMap<SqlKey, Vec<usize>> = HashMap::new();
        let mut null_build_rows: Vec<ExecRow> = Vec::new();
        let mut build_counts = vec![0usize; num_batches];
        let mut build_writers: Vec<Option<BufWriter<File>>> =
            (0..num_batches).map(|_| None).collect();
        let mut min_val_opt: Option<(SqlKey, SqlValue)> = None;
        let mut max_val_opt: Option<(SqlKey, SqlValue)> = None;

        for b_row in build_rows {
            let Some((keys, first_val)) =
                eval_join_keys_for_row(&b_row, &build_exprs, &build_ci, build_schema, vars)?
            else {
                if build_unmatched_emits {
                    null_build_rows.push(b_row);
                }
                continue;
            };
            if push_minmax && let Some(fv) = first_val {
                let fk = &keys[0];
                if min_val_opt.as_ref().is_none_or(|(mk, _)| fk < mk) {
                    min_val_opt = Some((fk.clone(), fv.clone()));
                }
                if max_val_opt.as_ref().is_none_or(|(xk, _)| fk > xk) {
                    max_val_opt = Some((fk.clone(), fv));
                }
            }
            if keys.len() == 1 && skew_keys.contains(&keys[0]) {
                let idx = skew_build_rows.len();
                skew_map.entry(keys[0].clone()).or_default().push(idx);
                skew_build_rows.push(b_row);
            } else {
                let b = partition_of_keys(&keys, num_batches);
                if build_writers[b].is_none() {
                    let f = File::create(spill_dir.0.join(format!("build_{b}.bin")))
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    build_writers[b] = Some(BufWriter::new(f));
                }
                if let Some(w) = &mut build_writers[b] {
                    write_row_bin(w, &b_row)?;
                    build_counts[b] += 1;
                }
            }
        }
        for w in build_writers.into_iter().flatten() {
            let mut w = w;
            w.flush().map_err(|e| SqlError::internal(e.to_string()))?;
        }

        let dyn_range = if push_minmax
            && let (Some((_, mn)), Some((_, mx)), Some(Expr::CompoundIdent(parts))) =
                (min_val_opt, max_val_opt, probe_exprs.first().copied())
        {
            parts.last().map(|col| DynamicRangeFilter {
                col_lower: col.to_ascii_lowercase(),
                min_val: mn,
                max_val: mx,
            })
        } else {
            None
        };

        let probe_rows = execute_node(probe_plan, conn, vars, cfg, dyn_range.as_ref())?;
        let mut skew_matched = if build_unmatched_emits {
            vec![false; skew_build_rows.len()]
        } else {
            Vec::new()
        };
        let mut out = Vec::new();
        let mut probe_counts = vec![0usize; num_batches];
        let mut probe_writers: Vec<Option<BufWriter<File>>> =
            (0..num_batches).map(|_| None).collect();

        for p_row in probe_rows {
            let Some((p_keys, _)) =
                eval_join_keys_for_row(&p_row, &probe_exprs, &probe_ci, probe_schema, vars)?
            else {
                if probe_unmatched_emits {
                    out.push(make_unmatched_probe_row(
                        &p_row,
                        join_type,
                        build_right,
                        l_width,
                        r_width,
                    ));
                }
                continue;
            };

            if p_keys.len() == 1 && skew_keys.contains(&p_keys[0]) {
                let mut matched_any = false;
                if let Some(b_indices) = skew_map.get(&p_keys[0]) {
                    for &b_idx in b_indices {
                        let combined = combine_hash_rows(&p_row, &skew_build_rows[b_idx], build_right);
                        let mut pred_ok = true;
                        for ep in extra_preds {
                            if !eval_predicate(ep, &combined, &out_schema, vars)? {
                                pred_ok = false;
                                break;
                            }
                        }
                        if pred_ok {
                            matched_any = true;
                            if build_unmatched_emits {
                                skew_matched[b_idx] = true;
                            }
                            if is_semi {
                                out.push(p_row.clone());
                                break;
                            } else if is_anti {
                                break;
                            } else {
                                out.push(combined);
                                if inner_unique {
                                    break;
                                }
                            }
                        }
                    }
                }
                if !matched_any && probe_unmatched_emits {
                    out.push(make_unmatched_probe_row(
                        &p_row,
                        join_type,
                        build_right,
                        l_width,
                        r_width,
                    ));
                }
            } else {
                let b = partition_of_keys(&p_keys, num_batches);
                if build_counts[b] == 0 {
                    if probe_unmatched_emits {
                        out.push(make_unmatched_probe_row(
                            &p_row,
                            join_type,
                            build_right,
                            l_width,
                            r_width,
                        ));
                    }
                } else {
                    if probe_writers[b].is_none() {
                        let f = File::create(spill_dir.0.join(format!("probe_{b}.bin")))
                            .map_err(|e| SqlError::internal(e.to_string()))?;
                        probe_writers[b] = Some(BufWriter::new(f));
                    }
                    if let Some(w) = &mut probe_writers[b] {
                        write_row_bin(w, &p_row)?;
                        probe_counts[b] += 1;
                    }
                }
            }
        }
        for w in probe_writers.into_iter().flatten() {
            let mut w = w;
            w.flush().map_err(|e| SqlError::internal(e.to_string()))?;
        }

        // Probe spilled batches one partition at a time inside `work_mem`
        for b in 0..num_batches {
            if build_counts[b] == 0 {
                continue;
            }
            let b_file = File::open(spill_dir.0.join(format!("build_{b}.bin")))
                .map_err(|e| SqlError::internal(e.to_string()))?;
            let mut b_reader = BufReader::new(b_file);
            let mut b_rows = Vec::with_capacity(build_counts[b]);
            while let Some(r) = read_row_bin_opt(&mut b_reader)? {
                b_rows.push(r);
            }

            if probe_counts[b] == 0 {
                if build_unmatched_emits {
                    for br in b_rows {
                        out.push(make_unmatched_build_row(br, build_right, l_width, r_width));
                    }
                }
                continue;
            }

            let mut b_map: HashMap<Vec<SqlKey>, Vec<usize>> = HashMap::with_capacity(b_rows.len());
            for (idx, br) in b_rows.iter().enumerate() {
                if let Some((keys, _)) =
                    eval_join_keys_for_row(br, &build_exprs, &build_ci, build_schema, vars)?
                {
                    b_map.entry(keys).or_default().push(idx);
                }
            }
            let mut b_matched = if build_unmatched_emits {
                vec![false; b_rows.len()]
            } else {
                Vec::new()
            };

            let p_file = File::open(spill_dir.0.join(format!("probe_{b}.bin")))
                .map_err(|e| SqlError::internal(e.to_string()))?;
            let mut p_reader = BufReader::new(p_file);
            while let Some(p_row) = read_row_bin_opt(&mut p_reader)? {
                let mut matched_any = false;
                if let Some((p_keys, _)) =
                    eval_join_keys_for_row(&p_row, &probe_exprs, &probe_ci, probe_schema, vars)?
                    && let Some(b_indices) = b_map.get(&p_keys)
                {
                    for &b_idx in b_indices {
                        let combined = combine_hash_rows(&p_row, &b_rows[b_idx], build_right);
                        let mut pred_ok = true;
                        for ep in extra_preds {
                            if !eval_predicate(ep, &combined, &out_schema, vars)? {
                                pred_ok = false;
                                break;
                            }
                        }
                        if pred_ok {
                            matched_any = true;
                            if build_unmatched_emits {
                                b_matched[b_idx] = true;
                            }
                            if is_semi {
                                out.push(p_row.clone());
                                break;
                            } else if is_anti {
                                break;
                            } else {
                                out.push(combined);
                                if inner_unique {
                                    break;
                                }
                            }
                        }
                    }
                }
                if !matched_any && probe_unmatched_emits {
                    out.push(make_unmatched_probe_row(
                        &p_row,
                        join_type,
                        build_right,
                        l_width,
                        r_width,
                    ));
                }
            }

            if build_unmatched_emits {
                for (b_idx, br) in b_rows.into_iter().enumerate() {
                    if !b_matched[b_idx] {
                        out.push(make_unmatched_build_row(br, build_right, l_width, r_width));
                    }
                }
            }
        }

        if build_unmatched_emits {
            for (b_idx, br) in skew_build_rows.into_iter().enumerate() {
                if !skew_matched[b_idx] {
                    out.push(make_unmatched_build_row(br, build_right, l_width, r_width));
                }
            }
            for br in null_build_rows {
                out.push(make_unmatched_build_row(br, build_right, l_width, r_width));
            }
        }
        return Ok(out);
    }

    // Zero-overhead in-memory Hash Join fast path
    let mut map: HashMap<Vec<SqlKey>, Vec<usize>> = HashMap::with_capacity(build_rows.len());
    let mut min_val_opt: Option<(SqlKey, SqlValue)> = None;
    let mut max_val_opt: Option<(SqlKey, SqlValue)> = None;

    for (idx, row) in build_rows.iter().enumerate() {
        let Some((keys, first_val)) =
            eval_join_keys_for_row(row, &build_exprs, &build_ci, build_schema, vars)?
        else {
            continue;
        };
        if push_minmax && let Some(fv) = first_val {
            let fk = &keys[0];
            if min_val_opt.as_ref().is_none_or(|(mk, _)| fk < mk) {
                min_val_opt = Some((fk.clone(), fv.clone()));
            }
            if max_val_opt.as_ref().is_none_or(|(xk, _)| fk > xk) {
                max_val_opt = Some((fk.clone(), fv));
            }
        }
        map.entry(keys).or_default().push(idx);
    }

    let dyn_range = if push_minmax
        && let (Some((_, mn)), Some((_, mx)), Some(Expr::CompoundIdent(parts))) =
            (min_val_opt, max_val_opt, probe_exprs.first().copied())
    {
        parts.last().map(|col| DynamicRangeFilter {
            col_lower: col.to_ascii_lowercase(),
            min_val: mn,
            max_val: mx,
        })
    } else {
        None
    };

    let probe_rows = execute_node(probe_plan, conn, vars, cfg, dyn_range.as_ref())?;

    let build_matched: Vec<AtomicBool> = if build_unmatched_emits {
        (0..build_rows.len()).map(|_| AtomicBool::new(false)).collect()
    } else {
        Vec::new()
    };

    let probe_chunk = |chunk: &[ExecRow]| -> Result<Vec<ExecRow>, SqlError> {
        let mut local = Vec::with_capacity(chunk.len());

        for p_row in chunk {
            let mut matched_any = false;
            if let Some((p_keys, _)) =
                eval_join_keys_for_row(p_row, &probe_exprs, &probe_ci, probe_schema, vars)?
                && let Some(b_indices) = map.get(&p_keys)
            {
                for &b_idx in b_indices {
                    let combined = combine_hash_rows(p_row, &build_rows[b_idx], build_right);
                    let mut pred_ok = true;
                    for ep in extra_preds {
                        if !eval_predicate(ep, &combined, &out_schema, vars)? {
                            pred_ok = false;
                            break;
                        }
                    }
                    if pred_ok {
                        matched_any = true;
                        if build_unmatched_emits {
                            build_matched[b_idx].store(true, AtomicOrdering::Relaxed);
                        }
                        if is_semi {
                            local.push(p_row.clone());
                            break;
                        } else if is_anti {
                            break;
                        } else {
                            local.push(combined);
                            if inner_unique {
                                break;
                            }
                        }
                    }
                }
            }

            if !matched_any && probe_unmatched_emits {
                local.push(make_unmatched_probe_row(
                    p_row,
                    join_type,
                    build_right,
                    l_width,
                    r_width,
                ));
            }
        }
        Ok(local)
    };

    let mut out = if parallel && probe_rows.len() >= 1024 && workers > 1 {
        let chunk_sz = probe_rows.len().div_ceil(workers);
        let parts: Vec<Result<Vec<ExecRow>, SqlError>> = std::thread::scope(|s| {
            let handles: Vec<_> = probe_rows
                .chunks(chunk_sz)
                .map(|ch| s.spawn(|| probe_chunk(ch)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(SqlError::internal("hash join worker panicked")))
                })
                .collect()
        });
        let mut all = Vec::new();
        for p in parts {
            all.extend(p?);
        }
        all
    } else {
        probe_chunk(&probe_rows)?
    };

    if build_unmatched_emits {
        for (b_idx, b_row) in build_rows.into_iter().enumerate() {
            if !build_matched[b_idx].load(AtomicOrdering::Relaxed) {
                out.push(make_unmatched_build_row(b_row, build_right, l_width, r_width));
            }
        }
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn exec_merge_join(
    left: &PhysicalPlan,
    right: &PhysicalPlan,
    join_type: JoinOp,
    eq_keys: &[(Expr, Expr, bool)],
    extra_preds: &[Expr],
    inner_unique: bool,
    conn: &Connection,
    vars: &VarsSnapshot,
    cfg: &PlannerConfig,
) -> Result<Vec<ExecRow>, SqlError> {
    let l_schema = RowSchema::from_vec(left.output_schema());
    let r_schema = RowSchema::from_vec(right.output_schema());
    let l_width = l_schema.len();
    let r_width = r_schema.len();
    let mut out_meta = left.output_schema();
    out_meta.extend(right.output_schema());
    let out_schema = RowSchema::from_vec(out_meta);

    let l_rows = execute_node(left, conn, vars, cfg, None)?;
    let r_rows = execute_node(right, conn, vars, cfg, None)?;

    let extract_keys = |rows: &[ExecRow], schema: &RowSchema, is_left: bool| -> Result<Vec<Option<Vec<SqlKey>>>, SqlError> {
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let mut ks = Vec::with_capacity(eq_keys.len());
            let mut has_null = false;
            for (le, re, _) in eq_keys {
                let ex = if is_left { le } else { re };
                let ci = schema.col_ci_as(ex);
                let val = eval_expr(ex, row, schema, vars)?;
                let k = SqlKey::from_sql_value(&val, ci);
                if k.is_null() {
                    has_null = true;
                    break;
                }
                ks.push(k);
            }
            out.push(if has_null { None } else { Some(ks) });
        }
        Ok(out)
    };

    let l_keys = extract_keys(&l_rows, &l_schema, true)?;
    let r_keys = extract_keys(&r_rows, &r_schema, false)?;

    let is_semi = join_type == JoinOp::Semi;
    let is_anti = matches!(join_type, JoinOp::Anti | JoinOp::AntiNullPad);
    let emit_left_null = matches!(
        join_type,
        JoinOp::Left | JoinOp::Full | JoinOp::Anti | JoinOp::AntiNullPad
    );
    let emit_right_null = matches!(join_type, JoinOp::Right | JoinOp::Full);

    let push_unmatched_left = |out: &mut Vec<ExecRow>, l_row: &ExecRow| {
        if join_type == JoinOp::Anti {
            out.push(l_row.clone());
        } else if emit_left_null {
            let mut combined = l_row.clone();
            combined.resize(l_width + r_width, SqlValue::Null);
            out.push(combined);
        }
    };

    let cmp_key_vecs = |a: &[SqlKey], b: &[SqlKey]| -> Ordering {
        for (i, (ka, kb)) in a.iter().zip(b.iter()).enumerate() {
            let asc = eq_keys.get(i).map(|t| t.2).unwrap_or(true);
            let ord = if asc { ka.cmp(kb) } else { ka.cmp(kb).reverse() };
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    };

    let mut out = Vec::new();
    let mut li = 0usize;
    let mut ri = 0usize;

    // NULLs sort first in ascending SQL order and never equate
    while li < l_rows.len() && l_keys[li].is_none() {
        push_unmatched_left(&mut out, &l_rows[li]);
        li += 1;
    }
    while ri < r_rows.len() && r_keys[ri].is_none() {
        if emit_right_null {
            let mut combined = vec![SqlValue::Null; l_width];
            combined.extend(r_rows[ri].iter().cloned());
            out.push(combined);
        }
        ri += 1;
    }

    while li < l_rows.len() && ri < r_rows.len() {
        let Some(lk) = &l_keys[li] else {
            push_unmatched_left(&mut out, &l_rows[li]);
            li += 1;
            continue;
        };
        let Some(rk) = &r_keys[ri] else {
            if emit_right_null {
                let mut combined = vec![SqlValue::Null; l_width];
                combined.extend(r_rows[ri].iter().cloned());
                out.push(combined);
            }
            ri += 1;
            continue;
        };

        match cmp_key_vecs(lk, rk) {
            Ordering::Less => {
                push_unmatched_left(&mut out, &l_rows[li]);
                li += 1;
            }
            Ordering::Greater => {
                if emit_right_null {
                    let mut combined = vec![SqlValue::Null; l_width];
                    combined.extend(r_rows[ri].iter().cloned());
                    out.push(combined);
                }
                ri += 1;
            }
            Ordering::Equal => {
                let mut l_end = li + 1;
                while l_end < l_rows.len()
                    && l_keys[l_end]
                        .as_ref()
                        .is_some_and(|k| cmp_key_vecs(k, lk) == Ordering::Equal)
                {
                    l_end += 1;
                }
                let mut r_end = ri + 1;
                while r_end < r_rows.len()
                    && r_keys[r_end]
                        .as_ref()
                        .is_some_and(|k| cmp_key_vecs(k, rk) == Ordering::Equal)
                {
                    r_end += 1;
                }

                let mut r_matched = vec![false; r_end - ri];
                for l_row in l_rows.iter().take(l_end).skip(li) {
                    let mut l_any = false;
                    for (r_off, r_pos) in (ri..r_end).enumerate() {
                        let mut combined = Vec::with_capacity(l_width + r_width);
                        combined.extend(l_row.iter().cloned());
                        combined.extend(r_rows[r_pos].iter().cloned());
                        let mut ok = true;
                        for ep in extra_preds {
                            if !eval_predicate(ep, &combined, &out_schema, vars)? {
                                ok = false;
                                break;
                            }
                        }
                        if ok {
                            l_any = true;
                            r_matched[r_off] = true;
                            if is_semi {
                                out.push(l_row.clone());
                                break;
                            } else if is_anti {
                                break;
                            } else {
                                out.push(combined);
                                if inner_unique {
                                    break;
                                }
                            }
                        }
                    }
                    if !l_any {
                        push_unmatched_left(&mut out, l_row);
                    }
                }
                if emit_right_null {
                    for (r_off, r_pos) in (ri..r_end).enumerate() {
                        if !r_matched[r_off] {
                            let mut combined = vec![SqlValue::Null; l_width];
                            combined.extend(r_rows[r_pos].iter().cloned());
                            out.push(combined);
                        }
                    }
                }
                li = l_end;
                ri = r_end;
            }
        }
    }

    while li < l_rows.len() {
        push_unmatched_left(&mut out, &l_rows[li]);
        li += 1;
    }
    while ri < r_rows.len() {
        if emit_right_null {
            let mut combined = vec![SqlValue::Null; l_width];
            combined.extend(r_rows[ri].iter().cloned());
            out.push(combined);
        }
        ri += 1;
    }

    Ok(out)
}

struct MemoizeLru {
    map: HashMap<Vec<SqlKey>, (u64, Vec<ExecRow>)>,
    tick: u64,
    max_entries: usize,
}

impl MemoizeLru {
    fn new(max_entries: usize) -> Self {
        Self {
            map: HashMap::with_capacity(max_entries.min(4096)),
            tick: 0,
            max_entries: max_entries.max(16),
        }
    }

    fn get(&mut self, k: &[SqlKey]) -> Option<&[ExecRow]> {
        self.tick += 1;
        let t = self.tick;
        if let Some(entry) = self.map.get_mut(k) {
            entry.0 = t;
            Some(&entry.1)
        } else {
            None
        }
    }

    fn insert(&mut self, k: Vec<SqlKey>, rows: Vec<ExecRow>) {
        if self.map.len() >= self.max_entries
            && !self.map.contains_key(&k)
            && let Some(evict_k) = self
                .map
                .iter()
                .min_by_key(|(_, (t, _))| *t)
                .map(|(ek, _)| ek.clone())
        {
            self.map.remove(&evict_k);
        }
        self.tick += 1;
        self.map.insert(k, (self.tick, rows));
    }
}

#[allow(clippy::too_many_arguments)]
fn exec_nested_loop_memoize(
    left: &PhysicalPlan,
    memo_child: &PhysicalPlan,
    cache_keys: &[Expr],
    inner_keys: &[String],
    max_entries: usize,
    join_type: JoinOp,
    extra_preds: &[Expr],
    inner_unique: bool,
    conn: &Connection,
    vars: &VarsSnapshot,
    cfg: &PlannerConfig,
) -> Result<Vec<ExecRow>, SqlError> {
    let l_schema = RowSchema::from_vec(left.output_schema());
    let r_schema = RowSchema::from_vec(memo_child.output_schema());
    let l_width = l_schema.len();
    let r_width = r_schema.len();
    let mut out_meta = left.output_schema();
    out_meta.extend(memo_child.output_schema());
    let out_schema = RowSchema::from_vec(out_meta);

    let l_rows = execute_node(left, conn, vars, cfg, None)?;
    let key_ci: Vec<bool> = cache_keys.iter().map(|e| l_schema.col_ci_as(e)).collect();

    // Check if inner can be probed directly via parameterized SQLite point lookup (exact integer keys)
    let int_scan_spec: Option<(&RelScanSpec, String, Vec<rusqlite::types::Value>)> = match memo_child {
        PhysicalPlan::SeqScan { rel, .. } | PhysicalPlan::IndexSeek { rel, .. } => {
            let all_int_cols: Option<Vec<String>> = inner_keys
                .iter()
                .map(|ik| {
                    rel.table_meta
                        .columns
                        .iter()
                        .find(|c| {
                            c.name.eq_ignore_ascii_case(ik)
                                && matches!(
                                    c.sql_type,
                                    SqlType::Bit
                                        | SqlType::TinyInt
                                        | SqlType::SmallInt
                                        | SqlType::Int
                                        | SqlType::BigInt
                                )
                        })
                        .map(|c| c.name.clone())
                })
                .collect();
            all_int_cols.map(|cols| {
                let select_cols: Vec<String> = rel
                    .needed_cols
                    .iter()
                    .map(|(n, _, _, _)| sqlite_ident(n))
                    .collect();
                let (mut base_clauses, base_params) = translate_simple_sqlite_filter(rel, vars, None);
                for c in cols {
                    base_clauses.push(format!("{} = ?", sqlite_ident(&c)));
                }
                let sql = format!(
                    "SELECT {} FROM {} WHERE {}",
                    select_cols.join(", "),
                    sqlite_ident(&rel.table_meta.physical_name),
                    base_clauses.join(" AND ")
                );
                (rel, sql, base_params)
            })
        }
        _ => None,
    };

    // Pre-index fallback map when inner key is non-integer or child isn't a direct base scan
    let mut fallback_index: Option<HashMap<Vec<SqlKey>, Vec<ExecRow>>> = None;
    let mut cache = MemoizeLru::new(max_entries);

    let is_semi = join_type == JoinOp::Semi;
    let is_anti = matches!(join_type, JoinOp::Anti | JoinOp::AntiNullPad);
    let emit_left_null = matches!(
        join_type,
        JoinOp::Left | JoinOp::Anti | JoinOp::AntiNullPad
    );

    let mut out = Vec::new();
    for l_row in &l_rows {
        let mut l_vals = Vec::with_capacity(cache_keys.len());
        let mut l_keys = Vec::with_capacity(cache_keys.len());
        let mut has_null = false;
        for (ki, ex) in cache_keys.iter().enumerate() {
            let v = eval_expr(ex, l_row, &l_schema, vars)?;
            let k = SqlKey::from_sql_value(&v, key_ci[ki]);
            if k.is_null() {
                has_null = true;
                break;
            }
            l_vals.push(v);
            l_keys.push(k);
        }

        let matched_rows: Vec<ExecRow> = if has_null {
            Vec::new()
        } else if let Some(cached) = cache.get(&l_keys) {
            cached.to_vec()
        } else {
            let fetched = if let Some((rel, sql, base_params)) = &int_scan_spec
                && l_vals.iter().all(|v| {
                    matches!(
                        v,
                        SqlValue::Bit(_)
                            | SqlValue::TinyInt(_)
                            | SqlValue::SmallInt(_)
                            | SqlValue::Int(_)
                            | SqlValue::BigInt(_)
                    )
                })
            {
                let mut params = base_params.clone();
                for v in &l_vals {
                    params.push(sql_value_to_sqlite_param(v));
                }
                scan_sqlite_conn(conn, sql, &params, rel, &r_schema, vars)?
            } else {
                let idx_map = match &fallback_index {
                    Some(m) => m,
                    None => {
                        let all_r = execute_node(memo_child, conn, vars, cfg, None)?;
                        let r_key_slots: Vec<(usize, bool)> = inner_keys
                            .iter()
                            .filter_map(|ik| {
                                let low = ik.to_ascii_lowercase();
                                r_schema
                                    .cols
                                    .iter()
                                    .position(|m| m.col_lower == low)
                                    .map(|s| (s, r_schema.cols[s].ci_as))
                            })
                            .collect();
                        let mut built: HashMap<Vec<SqlKey>, Vec<ExecRow>> = HashMap::new();
                        for r in all_r {
                            let mut rk = Vec::with_capacity(r_key_slots.len());
                            let mut ok = r_key_slots.len() == inner_keys.len();
                            for &(slot, ci) in &r_key_slots {
                                let k = SqlKey::from_sql_value(&r[slot], ci);
                                if k.is_null() {
                                    ok = false;
                                    break;
                                }
                                rk.push(k);
                            }
                            if ok {
                                built.entry(rk).or_default().push(r);
                            }
                        }
                        fallback_index = Some(built);
                        fallback_index.as_ref().expect("just initialized")
                    }
                };
                idx_map.get(&l_keys).cloned().unwrap_or_default()
            };
            cache.insert(l_keys, fetched.clone());
            fetched
        };

        let mut any = false;
        for r_row in &matched_rows {
            let mut combined = Vec::with_capacity(l_width + r_width);
            combined.extend(l_row.iter().cloned());
            combined.extend(r_row.iter().cloned());
            let mut ok = true;
            for p in extra_preds {
                if !eval_predicate(p, &combined, &out_schema, vars)? {
                    ok = false;
                    break;
                }
            }
            if ok {
                any = true;
                if is_semi {
                    out.push(l_row.clone());
                    break;
                } else if is_anti {
                    break;
                } else {
                    out.push(combined);
                    if inner_unique {
                        break;
                    }
                }
            }
        }
        if !any && emit_left_null {
            if join_type == JoinOp::Anti {
                out.push(l_row.clone());
            } else {
                let mut combined = l_row.clone();
                combined.resize(l_width + r_width, SqlValue::Null);
                out.push(combined);
            }
        }
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn exec_nested_loop(
    left: &PhysicalPlan,
    right: &PhysicalPlan,
    join_type: JoinOp,
    extra_preds: &[Expr],
    inner_unique: bool,
    conn: &Connection,
    vars: &VarsSnapshot,
    cfg: &PlannerConfig,
) -> Result<Vec<ExecRow>, SqlError> {
    if let PhysicalPlan::Memoize {
        child,
        cache_keys,
        inner_keys,
        max_entries,
        ..
    } = right
    {
        return exec_nested_loop_memoize(
            left,
            child,
            cache_keys,
            inner_keys,
            *max_entries,
            join_type,
            extra_preds,
            inner_unique,
            conn,
            vars,
            cfg,
        );
    }
    let l_schema = RowSchema::from_vec(left.output_schema());
    let r_schema = RowSchema::from_vec(right.output_schema());
    let l_width = l_schema.len();
    let r_width = r_schema.len();
    let mut out_meta = left.output_schema();
    out_meta.extend(right.output_schema());
    let out_schema = RowSchema::from_vec(out_meta);

    let l_rows = execute_node(left, conn, vars, cfg, None)?;
    let r_rows = execute_node(right, conn, vars, cfg, None)?;

    let is_semi = join_type == JoinOp::Semi;
    let is_anti = matches!(join_type, JoinOp::Anti | JoinOp::AntiNullPad);
    let emit_left_null = matches!(
        join_type,
        JoinOp::Left | JoinOp::Full | JoinOp::Anti | JoinOp::AntiNullPad
    );
    let emit_right_null = matches!(join_type, JoinOp::Right | JoinOp::Full);
    let mut r_matched = if emit_right_null {
        vec![false; r_rows.len()]
    } else {
        Vec::new()
    };

    let mut out = Vec::new();
    for l_row in &l_rows {
        let mut any = false;
        for (ri, r_row) in r_rows.iter().enumerate() {
            let mut combined = Vec::with_capacity(l_width + r_width);
            combined.extend(l_row.iter().cloned());
            combined.extend(r_row.iter().cloned());
            let mut ok = true;
            for p in extra_preds {
                if !eval_predicate(p, &combined, &out_schema, vars)? {
                    ok = false;
                    break;
                }
            }
            if ok {
                any = true;
                if emit_right_null {
                    r_matched[ri] = true;
                }
                if is_semi {
                    out.push(l_row.clone());
                    break;
                } else if is_anti {
                    break;
                } else {
                    out.push(combined);
                    if inner_unique {
                        break;
                    }
                }
            }
        }
        if !any && emit_left_null {
            if join_type == JoinOp::Anti {
                out.push(l_row.clone());
            } else {
                let mut combined = l_row.clone();
                combined.resize(l_width + r_width, SqlValue::Null);
                out.push(combined);
            }
        }
    }

    if emit_right_null {
        for (ri, r_row) in r_rows.into_iter().enumerate() {
            if !r_matched[ri] {
                let mut combined = vec![SqlValue::Null; l_width];
                combined.extend(r_row);
                out.push(combined);
            }
        }
    }

    Ok(out)
}

fn exec_minmax_index_agg(
    rel: &RelScanSpec,
    targets: &[crate::plan::MinMaxTarget],
    conn: &Connection,
    vars: &VarsSnapshot,
) -> Result<Vec<ExecRow>, SqlError> {
    let phys_q = sqlite_ident(&rel.table_meta.physical_name);
    let mut row = Vec::with_capacity(targets.len());

    for t in targets {
        let col_q = sqlite_ident(&t.col_name);
        let dir = if t.is_max { "DESC" } else { "ASC" };
        let mut clauses = vec![format!("{col_q} IS NOT NULL")];
        let mut params = Vec::new();
        for (eq_col, eq_expr) in &t.eq_preds {
            if let Some(cm) = rel
                .table_meta
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(eq_col))
                && let Some(sv) = eval_pure_const(eq_expr, vars)
            {
                clauses.push(format!("{} = ?", sqlite_ident(&cm.name)));
                params.push(sql_value_to_sqlite_param(&sv));
            }
        }
        let sql = format!(
            "SELECT {col_q} FROM {phys_q} WHERE {} ORDER BY {col_q} {dir} LIMIT 1",
            clauses.join(" AND ")
        );
        let mut stmt = conn
            .prepare_cached(&sql)
            .map_err(|e| SqlError::internal(format!("MinMaxIndexAgg prepare failed: {e}")))?;
        let val_opt: Option<SqlValue> = stmt
            .query_row(params_from_iter(params.iter()), |r| {
                let vr = r.get_ref(0)?;
                sqlite_value_to_sql_value(vr, &t.sql_type)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })
            .optional()
            .map_err(|e| SqlError::internal(format!("MinMaxIndexAgg query failed: {e}")))?;
        row.push(val_opt.unwrap_or(SqlValue::Null));
    }

    Ok(vec![row])
}

#[derive(Debug, Clone)]
enum PartialAccum {
    Count(i64),
    CountDistinct(HashSet<SqlKey>),
    Sum(Option<f64>, bool, i128), // (float_acc, is_int, int_acc)
    Avg { sum_f: f64, sum_i: i128, count: i64, is_int: bool, is_dec: bool },
    Min(Option<(SqlKey, SqlValue)>),
    Max(Option<(SqlKey, SqlValue)>),
}

impl PartialAccum {
    fn new(kind: &AggFuncKind, ty: &SqlType) -> Self {
        match kind {
            AggFuncKind::CountStar | AggFuncKind::CountExpr(_) => PartialAccum::Count(0),
            AggFuncKind::CountDistinct(_) => PartialAccum::CountDistinct(HashSet::new()),
            AggFuncKind::Sum(_) => PartialAccum::Sum(None, ty.is_integer(), 0),
            AggFuncKind::Avg(_) | AggFuncKind::CombineAvg { .. } => PartialAccum::Avg {
                sum_f: 0.0,
                sum_i: 0,
                count: 0,
                is_int: ty.is_integer(),
                is_dec: ty.is_decimal(),
            },
            AggFuncKind::Min(_) => PartialAccum::Min(None),
            AggFuncKind::Max(_) => PartialAccum::Max(None),
        }
    }

    fn update(&mut self, val: &SqlValue, ci_as: bool) {
        match self {
            PartialAccum::Count(c) => {
                if !val.is_null() {
                    *c += 1;
                }
            }
            PartialAccum::CountDistinct(set) => {
                if !val.is_null() {
                    set.insert(SqlKey::from_sql_value(val, ci_as));
                }
            }
            PartialAccum::Sum(f_opt, is_int, i_acc) => {
                if val.is_null() {
                    return;
                }
                if *is_int && let Some(iv) = sql_as_i128(val) {
                    *i_acc = i_acc.saturating_add(iv);
                    *f_opt = Some(*i_acc as f64);
                } else if let Some(fv) = sql_as_f64(val) {
                    *is_int = false;
                    *f_opt = Some(f_opt.unwrap_or(0.0) + fv);
                }
            }
            PartialAccum::Avg {
                sum_f,
                sum_i,
                count,
                is_int,
                ..
            } => {
                if val.is_null() {
                    return;
                }
                *count += 1;
                if *is_int && let Some(iv) = sql_as_i128(val) {
                    *sum_i = sum_i.saturating_add(iv);
                    *sum_f += iv as f64;
                } else if let Some(fv) = sql_as_f64(val) {
                    *is_int = false;
                    *sum_f += fv;
                }
            }
            PartialAccum::Min(cur) => {
                if val.is_null() {
                    return;
                }
                let k = SqlKey::from_sql_value(val, ci_as);
                if cur.as_ref().is_none_or(|(ck, _)| &k < ck) {
                    *cur = Some((k, val.clone()));
                }
            }
            PartialAccum::Max(cur) => {
                if val.is_null() {
                    return;
                }
                let k = SqlKey::from_sql_value(val, ci_as);
                if cur.as_ref().is_none_or(|(ck, _)| &k > ck) {
                    *cur = Some((k, val.clone()));
                }
            }
        }
    }

    fn merge(&mut self, other: Self) {
        match (self, other) {
            (PartialAccum::Count(a), PartialAccum::Count(b)) => *a += b,
            (PartialAccum::CountDistinct(a), PartialAccum::CountDistinct(b)) => a.extend(b),
            (
                PartialAccum::Sum(fa, isa, ia),
                PartialAccum::Sum(fb, isb, ib),
            ) => {
                if fb.is_none() {
                    return;
                }
                if fa.is_none() {
                    *fa = fb;
                    *isa = isb;
                    *ia = ib;
                } else if *isa && isb {
                    *ia = ia.saturating_add(ib);
                    *fa = Some(*ia as f64);
                } else {
                    *isa = false;
                    *fa = Some(fa.unwrap_or(0.0) + fb.unwrap_or(0.0));
                }
            }
            (
                PartialAccum::Avg {
                    sum_f: sfa,
                    sum_i: sia,
                    count: ca,
                    is_int: isa,
                    ..
                },
                PartialAccum::Avg {
                    sum_f: sfb,
                    sum_i: sib,
                    count: cb,
                    is_int: isb,
                    ..
                },
            ) => {
                *ca += cb;
                *sfa += sfb;
                *isa = *isa && isb;
                *sia = sia.saturating_add(sib);
            }
            (PartialAccum::Min(ca), PartialAccum::Min(cb)) => {
                if let Some((kb, vb)) = cb
                    && ca.as_ref().is_none_or(|(ka, _)| &kb < ka)
                {
                    *ca = Some((kb, vb));
                }
            }
            (PartialAccum::Max(ca), PartialAccum::Max(cb)) => {
                if let Some((kb, vb)) = cb
                    && ca.as_ref().is_none_or(|(ka, _)| &kb > ka)
                {
                    *ca = Some((kb, vb));
                }
            }
            _ => {}
        }
    }

    fn finalize(self, out_type: &SqlType) -> SqlValue {
        match self {
            PartialAccum::Count(c) => match out_type {
                SqlType::BigInt => SqlValue::BigInt(c),
                _ => SqlValue::Int(c as i32),
            },
            PartialAccum::CountDistinct(set) => {
                let c = set.len() as i64;
                match out_type {
                    SqlType::BigInt => SqlValue::BigInt(c),
                    _ => SqlValue::Int(c as i32),
                }
            }
            PartialAccum::Sum(f_opt, is_int, i_acc) => {
                let Some(f_val) = f_opt else {
                    return SqlValue::Null;
                };
                if is_int {
                    match out_type {
                        SqlType::BigInt => SqlValue::BigInt(i_acc as i64),
                        _ if i_acc >= i32::MIN as i128 && i_acc <= i32::MAX as i128 => {
                            SqlValue::Int(i_acc as i32)
                        }
                        _ => SqlValue::BigInt(i_acc as i64),
                    }
                } else if let SqlType::Decimal { scale, .. } = out_type {
                    let s = (*scale).min(SqlDecimal::MAX_PRECISION);
                    let unscaled = (f_val * 10f64.powi(s as i32)).round() as i128;
                    SqlValue::Decimal(SqlDecimal { unscaled, scale: s })
                } else {
                    SqlValue::Float(f_val)
                }
            }
            PartialAccum::Avg {
                sum_f,
                sum_i,
                count,
                is_int,
                is_dec,
            } => {
                if count == 0 {
                    return SqlValue::Null;
                }
                if is_int {
                    let avg_i = sum_i / (count as i128);
                    match out_type {
                        SqlType::BigInt => SqlValue::BigInt(avg_i as i64),
                        _ => SqlValue::Int(avg_i as i32),
                    }
                } else if is_dec || out_type.is_decimal() {
                    let scale = match out_type {
                        SqlType::Decimal { scale, .. } => (*scale).min(SqlDecimal::MAX_PRECISION),
                        _ => 6,
                    };
                    let unscaled = ((sum_f / count as f64) * 10f64.powi(scale as i32)).round() as i128;
                    SqlValue::Decimal(SqlDecimal { unscaled, scale })
                } else {
                    SqlValue::Float(sum_f / count as f64)
                }
            }
            PartialAccum::Min(v) | PartialAccum::Max(v) => {
                v.map(|(_, sv)| sv).unwrap_or(SqlValue::Null)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn exec_parallel_hash_agg(
    child: &PhysicalPlan,
    group_by: &[(Expr, RowColMeta)],
    aggs: &[AggSpec],
    having: Option<&Expr>,
    workers: usize,
    conn: &Connection,
    vars: &VarsSnapshot,
    cfg: &PlannerConfig,
) -> Result<Vec<ExecRow>, SqlError> {
    let in_schema = RowSchema::from_vec(child.output_schema());
    let rows = execute_node(child, conn, vars, cfg, None)?;

    let gb_ci: Vec<bool> = group_by
        .iter()
        .map(|(ex, m)| {
            if let Some(slot) = in_schema.resolve_slot(ex) {
                in_schema.cols[slot].ci_as
            } else {
                m.ci_as
            }
        })
        .collect();
    let agg_ci: Vec<bool> = aggs
        .iter()
        .map(|a| match &a.kind {
            AggFuncKind::CountExpr(e)
            | AggFuncKind::CountDistinct(e)
            | AggFuncKind::Sum(e)
            | AggFuncKind::Avg(e)
            | AggFuncKind::Min(e)
            | AggFuncKind::Max(e) => in_schema.col_ci_as(e),
            AggFuncKind::CombineAvg { sum_expr, .. } => in_schema.col_ci_as(sum_expr),
            AggFuncKind::CountStar => true,
        })
        .collect();

    type AggMap = HashMap<Vec<SqlKey>, (Vec<SqlValue>, Vec<PartialAccum>)>;

    let agg_chunk = |chunk: &[ExecRow]| -> Result<AggMap, SqlError> {
        let mut map: AggMap = HashMap::new();
        for row in chunk {
            let mut key = Vec::with_capacity(group_by.len());
            let mut gb_vals = Vec::with_capacity(group_by.len());
            for (gi, (ex, _)) in group_by.iter().enumerate() {
                let v = eval_expr(ex, row, &in_schema, vars)?;
                key.push(SqlKey::from_sql_value(&v, gb_ci[gi]));
                gb_vals.push(v);
            }
            let entry = map.entry(key).or_insert_with(|| {
                let accums = aggs
                    .iter()
                    .map(|a| PartialAccum::new(&a.kind, &a.sql_type))
                    .collect();
                (gb_vals, accums)
            });
            for (ai, agg) in aggs.iter().enumerate() {
                match &agg.kind {
                    AggFuncKind::CountStar => {
                        if let PartialAccum::Count(c) = &mut entry.1[ai] {
                            *c += 1;
                        }
                    }
                    AggFuncKind::CombineAvg {
                        sum_expr,
                        count_expr,
                    } => {
                        let sv = eval_expr(sum_expr, row, &in_schema, vars)?;
                        let cv = eval_expr(count_expr, row, &in_schema, vars)?;
                        let c = sql_as_i128(&cv).unwrap_or(0) as i64;
                        if c > 0
                            && !sv.is_null()
                            && let PartialAccum::Avg {
                                sum_f,
                                sum_i,
                                count,
                                is_int,
                                ..
                            } = &mut entry.1[ai]
                        {
                            *count += c;
                            if *is_int && let Some(iv) = sql_as_i128(&sv) {
                                *sum_i = sum_i.saturating_add(iv);
                                *sum_f += iv as f64;
                            } else if let Some(fv) = sql_as_f64(&sv) {
                                *is_int = false;
                                *sum_f += fv;
                            }
                        }
                    }
                    AggFuncKind::CountExpr(e)
                    | AggFuncKind::CountDistinct(e)
                    | AggFuncKind::Sum(e)
                    | AggFuncKind::Avg(e)
                    | AggFuncKind::Min(e)
                    | AggFuncKind::Max(e) => {
                        let v = eval_expr(e, row, &in_schema, vars)?;
                        entry.1[ai].update(&v, agg_ci[ai]);
                    }
                }
            }
        }
        Ok(map)
    };

    // Phase 1: Parallel Partial Aggregation
    let mut final_map: AggMap = if workers > 1 && rows.len() >= 2048 {
        let chunk_sz = rows.len().div_ceil(workers);
            let partial_maps: Vec<Result<_, SqlError>> = std::thread::scope(|s| {
                let handles: Vec<_> = rows.chunks(chunk_sz).map(|ch| s.spawn(|| agg_chunk(ch))).collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .unwrap_or_else(|_| Err(SqlError::internal("agg worker panicked")))
                    })
                    .collect()
            });
            // Phase 2: Merge partial states
            let mut merged: HashMap<Vec<SqlKey>, (Vec<SqlValue>, Vec<PartialAccum>)> = HashMap::new();
            for p_res in partial_maps {
                for (k, (gvals, accs)) in p_res? {
                    match merged.entry(k) {
                        std::collections::hash_map::Entry::Vacant(v) => {
                            v.insert((gvals, accs));
                        }
                        std::collections::hash_map::Entry::Occupied(mut occ) => {
                            let target_accs = &mut occ.get_mut().1;
                            for (dst, src) in target_accs.iter_mut().zip(accs.into_iter()) {
                                dst.merge(src);
                            }
                        }
                    }
                }
            }
            merged
        } else {
            agg_chunk(&rows)?
        };

    // Global aggregate on empty input must still emit 1 row unless HAVING filters it out
    if final_map.is_empty() && group_by.is_empty() {
        let accs = aggs
            .iter()
            .map(|a| PartialAccum::new(&a.kind, &a.sql_type))
            .collect();
        final_map.insert(Vec::new(), (Vec::new(), accs));
    }

    let mut out_schema_cols: Vec<RowColMeta> = group_by.iter().map(|(_, m)| m.clone()).collect();
    for a in aggs {
        out_schema_cols.push(RowColMeta {
            rel_idx: usize::MAX,
            alias_lower: String::new(),
            col_name: a.key.clone(),
            col_lower: a.key.to_ascii_lowercase(),
            sql_type: a.sql_type.clone(),
            nullable: a.nullable,
            ci_as: true,
        });
    }
    let out_schema = RowSchema::from_vec(out_schema_cols);

    let mut out_rows = Vec::with_capacity(final_map.len());
    for (_, (mut gvals, accs)) in final_map {
        for (acc, spec) in accs.into_iter().zip(aggs.iter()) {
            gvals.push(acc.finalize(&spec.sql_type));
        }
        if let Some(h) = having
            && !eval_predicate(h, &gvals, &out_schema, vars)?
        {
            continue;
        }
        out_rows.push(gvals);
    }

    Ok(out_rows)
}

fn extract_sort_keys(
    rows: &[ExecRow],
    order_by: &[OrderByExpr],
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<Vec<Vec<SqlKey>>, SqlError> {
    let ci_flags: Vec<bool> = order_by.iter().map(|ob| schema.col_ci_as(&ob.expr)).collect();
    let mut keys = Vec::with_capacity(rows.len());
    for row in rows {
        let mut ks = Vec::with_capacity(order_by.len());
        for (i, ob) in order_by.iter().enumerate() {
            let v = eval_expr(&ob.expr, row, schema, vars)?;
            ks.push(SqlKey::from_sql_value(&v, ci_flags[i]));
        }
        keys.push(ks);
    }
    Ok(keys)
}

fn cmp_sort_key_slices(a: &[SqlKey], b: &[SqlKey], order_by: &[OrderByExpr]) -> Ordering {
    for (i, ob) in order_by.iter().enumerate() {
        let ord = if ob.asc {
            a[i].cmp(&b[i])
        } else {
            a[i].cmp(&b[i]).reverse()
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

fn exec_sort(
    rows: Vec<ExecRow>,
    order_by: &[OrderByExpr],
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<Vec<ExecRow>, SqlError> {
    if rows.len() <= 1 || order_by.is_empty() {
        return Ok(rows);
    }
    let keys = extract_sort_keys(&rows, order_by, schema, vars)?;
    let mut indexed: Vec<(usize, Vec<SqlKey>)> = keys.into_iter().enumerate().collect();
    indexed.sort_by(|a, b| cmp_sort_key_slices(&a.1, &b.1, order_by).then_with(|| a.0.cmp(&b.0)));

    let mut opt_rows: Vec<Option<ExecRow>> = rows.into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(indexed.len());
    for (idx, _) in indexed {
        if let Some(r) = opt_rows[idx].take() {
            out.push(r);
        }
    }
    Ok(out)
}

/// PG 19 `nodeIncrementalSort.c` #13: Group-wise sort over presorted leading prefix keys with early limit stop.
fn exec_incremental_sort(
    rows: Vec<ExecRow>,
    presorted_keys: usize,
    order_by: &[OrderByExpr],
    limit: Option<usize>,
    offset: usize,
    schema: &RowSchema,
    vars: &VarsSnapshot,
) -> Result<Vec<ExecRow>, SqlError> {
    let p = presorted_keys.min(order_by.len());
    if p == 0 || p >= order_by.len() {
        let sorted = exec_sort(rows, order_by, schema, vars)?;
        let iter = sorted.into_iter().skip(offset);
        return Ok(match limit {
            Some(l) => iter.take(l).collect(),
            None => iter.collect(),
        });
    }
    let prefix_exprs = &order_by[..p];
    let suffix_exprs = &order_by[p..];
    let prefix_ci: Vec<bool> = prefix_exprs
        .iter()
        .map(|ob| schema.col_ci_as(&ob.expr))
        .collect();

    let mut out = Vec::new();
    let mut skipped = 0usize;
    let mut cur_key: Option<Vec<SqlKey>> = None;
    let mut group_buf: Vec<ExecRow> = Vec::new();

    let mut flush_group = |buf: Vec<ExecRow>| -> Result<bool, SqlError> {
        if buf.is_empty() {
            return Ok(false);
        }
        let sorted_grp = exec_sort(buf, suffix_exprs, schema, vars)?;
        for r in sorted_grp {
            if skipped < offset {
                skipped += 1;
                continue;
            }
            out.push(r);
            if let Some(lim) = limit
                && out.len() >= lim
            {
                return Ok(true);
            }
        }
        Ok(false)
    };

    for row in rows {
        let mut pkey = Vec::with_capacity(p);
        for (i, ob) in prefix_exprs.iter().enumerate() {
            let v = eval_expr(&ob.expr, &row, schema, vars)?;
            pkey.push(SqlKey::from_sql_value(&v, prefix_ci[i]));
        }
        if cur_key.as_ref().is_some_and(|ck| ck != &pkey) {
            let stop = flush_group(std::mem::take(&mut group_buf))?;
            if stop {
                return Ok(out);
            }
        }
        cur_key = Some(pkey);
        group_buf.push(row);
    }
    let _ = flush_group(group_buf)?;
    Ok(out)
}

struct TopNItem<'a> {
    seq: usize,
    keys: Vec<SqlKey>,
    row: ExecRow,
    order_by: &'a [OrderByExpr],
}

impl PartialEq for TopNItem<'_> {
    fn eq(&self, other: &Self) -> bool {
        cmp_sort_key_slices(&self.keys, &other.keys, self.order_by) == Ordering::Equal
            && self.seq == other.seq
    }
}
impl Eq for TopNItem<'_> {}
impl PartialOrd for TopNItem<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TopNItem<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        // Max-heap by (sort_key, seq) so peek() is the worst element to evict!
        cmp_sort_key_slices(&self.keys, &other.keys, self.order_by)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

fn exec_top_n_sort(
    rows: Vec<ExecRow>,
    order_by: &[OrderByExpr],
    limit: usize,
    offset: usize,
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<Vec<ExecRow>, SqlError> {
    let keep = limit.saturating_add(offset);
    if keep == 0 || rows.is_empty() {
        return Ok(Vec::new());
    }
    if keep >= rows.len() {
        let sorted = exec_sort(rows, order_by, schema, vars)?;
        return Ok(sorted.into_iter().skip(offset).take(limit).collect());
    }

    let ci_flags: Vec<bool> = order_by.iter().map(|ob| schema.col_ci_as(&ob.expr)).collect();
    let mut heap: BinaryHeap<TopNItem<'_>> = BinaryHeap::with_capacity(keep + 1);

    for (seq, row) in rows.into_iter().enumerate() {
        let mut keys = Vec::with_capacity(order_by.len());
        for (i, ob) in order_by.iter().enumerate() {
            let v = eval_expr(&ob.expr, &row, schema, vars)?;
            keys.push(SqlKey::from_sql_value(&v, ci_flags[i]));
        }
        let item = TopNItem {
            seq,
            keys,
            row,
            order_by,
        };
        if heap.len() < keep {
            heap.push(item);
        } else if let Some(top) = heap.peek()
            && item < *top
        {
            heap.pop();
            heap.push(item);
        }
    }

    let sorted = heap.into_sorted_vec();
    Ok(sorted
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|i| i.row)
        .collect())
}

// ============================================================================
// Pure-Rust Expression Evaluator
// ============================================================================

fn sql_as_i128(v: &SqlValue) -> Option<i128> {
    match v {
        SqlValue::Bit(b) => Some(if *b { 1 } else { 0 }),
        SqlValue::TinyInt(x) => Some(*x as i128),
        SqlValue::SmallInt(x) => Some(*x as i128),
        SqlValue::Int(x) => Some(*x as i128),
        SqlValue::BigInt(x) => Some(*x as i128),
        SqlValue::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Some(0)
            } else {
                t.parse::<i128>().ok()
            }
        }
        SqlValue::Variant { value, .. } => sql_as_i128(value),
        _ => None,
    }
}

fn sql_as_f64(v: &SqlValue) -> Option<f64> {
    match v {
        SqlValue::Bit(b) => Some(if *b { 1.0 } else { 0.0 }),
        SqlValue::TinyInt(x) => Some(*x as f64),
        SqlValue::SmallInt(x) => Some(*x as f64),
        SqlValue::Int(x) => Some(*x as f64),
        SqlValue::BigInt(x) => Some(*x as f64),
        SqlValue::Real(x) => Some(*x as f64),
        SqlValue::Float(x) => Some(*x),
        SqlValue::Decimal(d) => Some((d.unscaled as f64) / 10f64.powi(d.scale as i32)),
        SqlValue::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Some(0.0)
            } else {
                t.parse::<f64>().ok()
            }
        }
        SqlValue::Variant { value, .. } => sql_as_f64(value),
        _ => None,
    }
}

fn sql_as_string(v: &SqlValue) -> String {
    match v {
        SqlValue::Null => String::new(),
        SqlValue::String(s) => s.clone(),
        SqlValue::Bit(b) => if *b { "1".into() } else { "0".into() },
        SqlValue::TinyInt(x) => x.to_string(),
        SqlValue::SmallInt(x) => x.to_string(),
        SqlValue::Int(x) => x.to_string(),
        SqlValue::BigInt(x) => x.to_string(),
        SqlValue::Real(x) => x.to_string(),
        SqlValue::Float(x) => x.to_string(),
        SqlValue::Decimal(d) => d.to_string(),
        SqlValue::Date(d) => d.format("%Y-%m-%d").to_string(),
        SqlValue::DateTime2(dt) => dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        SqlValue::DateTimeOffset { dt, offset_minutes } => format!(
            "{} {:+03}:{:02}",
            dt.format("%Y-%m-%d %H:%M:%S%.3f"),
            offset_minutes / 60,
            offset_minutes.abs() % 60
        ),
        SqlValue::Guid(g) => pockettsql_types::format_guid_upper(g),
        SqlValue::Binary(b) => format!("0x{}B", b.len()),
        SqlValue::Variant { value, .. } => sql_as_string(value),
    }
}

fn eval_pure_const(expr: &Expr, vars: &dyn SessionVarsView) -> Option<SqlValue> {
    let empty_schema = RowSchema::from_vec(Vec::new());
    eval_expr(expr, &[], &empty_schema, vars).ok()
}

pub fn eval_predicate(
    expr: &Expr,
    row: &[SqlValue],
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<bool, SqlError> {
    match eval_expr(expr, row, schema, vars)? {
        SqlValue::Bit(b) => Ok(b),
        SqlValue::Int(i) => Ok(i != 0),
        SqlValue::BigInt(i) => Ok(i != 0),
        SqlValue::Null => Ok(false),
        other => Ok(sql_as_i128(&other).is_some_and(|v| v != 0)),
    }
}

pub fn eval_expr(
    expr: &Expr,
    row: &[SqlValue],
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<SqlValue, SqlError> {
    if matches!(expr, Expr::Ident(_) | Expr::CompoundIdent(_))
        && let Some(slot) = schema.resolve_slot(expr)
    {
        return Ok(row[slot].clone());
    }
    if let Expr::QuotedIdent(s) = expr {
        if !vars.quoted_identifier() {
            return Ok(SqlValue::String(s.clone()));
        }
        if let Some(slot) = schema.resolve_slot(expr) {
            return Ok(row[slot].clone());
        }
    }

    match expr {
        Expr::Null => Ok(SqlValue::Null),
        Expr::Bool(b) => Ok(SqlValue::Bit(*b)),
        Expr::Int(s) => {
            if let Ok(i) = s.parse::<i32>() {
                Ok(SqlValue::Int(i))
            } else if let Ok(b) = s.parse::<i64>() {
                Ok(SqlValue::BigInt(b))
            } else if let Ok(f) = s.parse::<f64>() {
                Ok(SqlValue::Float(f))
            } else {
                Err(SqlError::internal(format!("invalid int literal: {s}")))
            }
        }
        Expr::Float(s) => {
            if let Ok(d) = s.parse::<f64>() {
                Ok(SqlValue::Float(d))
            } else {
                Err(SqlError::internal(format!("invalid float literal: {s}")))
            }
        }
        Expr::String { value, .. } => Ok(SqlValue::String(value.clone())),
        Expr::Binary(b) => Ok(SqlValue::Binary(b.clone())),
        Expr::Var(name) => Ok(vars.get_var(name).map(|(_, v)| v).unwrap_or(SqlValue::Null)),
        Expr::SysVar(name) => Ok(vars.get_sys_var(name).map(|(_, v)| v).unwrap_or(SqlValue::Null)),
        Expr::Unary { op, expr } => {
            let v = eval_expr(expr, row, schema, vars)?;
            if v.is_null() {
                return Ok(SqlValue::Null);
            }
            match op {
                UnaryOp::Plus => Ok(v),
                UnaryOp::Minus => match v {
                    SqlValue::TinyInt(x) => Ok(SqlValue::Int(-(x as i32))),
                    SqlValue::SmallInt(x) => Ok(SqlValue::SmallInt(-x)),
                    SqlValue::Int(x) => Ok(SqlValue::Int(-x)),
                    SqlValue::BigInt(x) => Ok(SqlValue::BigInt(-x)),
                    SqlValue::Real(x) => Ok(SqlValue::Real(-x)),
                    SqlValue::Float(x) => Ok(SqlValue::Float(-x)),
                    SqlValue::Decimal(d) => Ok(SqlValue::Decimal(SqlDecimal {
                        unscaled: -d.unscaled,
                        scale: d.scale,
                    })),
                    _ => Err(SqlError::internal("invalid unary minus operand")),
                },
                UnaryOp::Not => match v {
                    SqlValue::Bit(b) => Ok(SqlValue::Bit(!b)),
                    other => Ok(SqlValue::Bit(sql_as_i128(&other).is_none_or(|x| x == 0))),
                },
                UnaryOp::BitNot => {
                    if let Some(i) = sql_as_i128(&v) {
                        Ok(SqlValue::BigInt(!(i as i64)))
                    } else {
                        Ok(SqlValue::Null)
                    }
                }
            }
        }
        Expr::BinaryOp { op, left, right } => match op {
            BinaryOp::And => {
                let lv = eval_expr(left, row, schema, vars)?;
                let lb = match lv {
                    SqlValue::Bit(b) => Some(b),
                    SqlValue::Null => None,
                    _ => sql_as_i128(&lv).map(|x| x != 0),
                };
                if lb == Some(false) {
                    return Ok(SqlValue::Bit(false));
                }
                let rv = eval_expr(right, row, schema, vars)?;
                let rb = match rv {
                    SqlValue::Bit(b) => Some(b),
                    SqlValue::Null => None,
                    _ => sql_as_i128(&rv).map(|x| x != 0),
                };
                match (lb, rb) {
                    (Some(true), Some(true)) => Ok(SqlValue::Bit(true)),
                    (_, Some(false)) => Ok(SqlValue::Bit(false)),
                    _ => Ok(SqlValue::Null),
                }
            }
            BinaryOp::Or => {
                let lv = eval_expr(left, row, schema, vars)?;
                let lb = match lv {
                    SqlValue::Bit(b) => Some(b),
                    SqlValue::Null => None,
                    _ => sql_as_i128(&lv).map(|x| x != 0),
                };
                if lb == Some(true) {
                    return Ok(SqlValue::Bit(true));
                }
                let rv = eval_expr(right, row, schema, vars)?;
                let rb = match rv {
                    SqlValue::Bit(b) => Some(b),
                    SqlValue::Null => None,
                    _ => sql_as_i128(&rv).map(|x| x != 0),
                };
                match (lb, rb) {
                    (Some(false), Some(false)) => Ok(SqlValue::Bit(false)),
                    (_, Some(true)) => Ok(SqlValue::Bit(true)),
                    _ => Ok(SqlValue::Null),
                }
            }
            BinaryOp::Eq | BinaryOp::Neq | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                let lv = eval_expr(left, row, schema, vars)?;
                let rv = eval_expr(right, row, schema, vars)?;
                if lv.is_null() || rv.is_null() {
                    return Ok(SqlValue::Null);
                }
                let ci = schema.col_ci_as(left) && schema.col_ci_as(right);
                let ord = compare_sql_values(&lv, &rv, ci)?;
                let res = match op {
                    BinaryOp::Eq => ord == Ordering::Equal,
                    BinaryOp::Neq => ord != Ordering::Equal,
                    BinaryOp::Lt => ord == Ordering::Less,
                    BinaryOp::Le => ord != Ordering::Greater,
                    BinaryOp::Gt => ord == Ordering::Greater,
                    BinaryOp::Ge => ord != Ordering::Less,
                    _ => false,
                };
                Ok(SqlValue::Bit(res))
            }
            BinaryOp::Concat => {
                let lv = eval_expr(left, row, schema, vars)?;
                let rv = eval_expr(right, row, schema, vars)?;
                if lv.is_null() || rv.is_null() {
                    Ok(SqlValue::Null)
                } else {
                    Ok(SqlValue::String(format!(
                        "{}{}",
                        sql_as_string(&lv),
                        sql_as_string(&rv)
                    )))
                }
            }
            BinaryOp::Add
            | BinaryOp::Sub
            | BinaryOp::Mul
            | BinaryOp::Div
            | BinaryOp::Mod
            | BinaryOp::BitAnd
            | BinaryOp::BitOr
            | BinaryOp::BitXor => {
                let lv = eval_expr(left, row, schema, vars)?;
                let rv = eval_expr(right, row, schema, vars)?;
                if lv.is_null() || rv.is_null() {
                    return Ok(SqlValue::Null);
                }
                if *op == BinaryOp::Add
                    && (matches!(lv, SqlValue::String(_)) || matches!(rv, SqlValue::String(_)))
                    && let (SqlValue::String(a), SqlValue::String(b)) = (&lv, &rv)
                {
                    return Ok(SqlValue::String(format!("{a}{b}")));
                }
                let suppress_div0 =
                    vars.arithignore() || (!vars.arithabort() && !vars.ansi_warnings());
                eval_numeric_binop(*op, &lv, &rv, suppress_div0)
            }
        },
        Expr::IsNull { expr, negated } => {
            let v = eval_expr(expr, row, schema, vars)?;
            Ok(SqlValue::Bit(if *negated { !v.is_null() } else { v.is_null() }))
        }
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => {
            let lv = eval_expr(left, row, schema, vars)?;
            let rv = eval_expr(right, row, schema, vars)?;
            let same = match (lv.is_null(), rv.is_null()) {
                (true, true) => true,
                (true, false) | (false, true) => false,
                (false, false) => {
                    let ci = schema.col_ci_as(left) && schema.col_ci_as(right);
                    compare_sql_values(&lv, &rv, ci)? == Ordering::Equal
                }
            };
            Ok(SqlValue::Bit(if *negated { same } else { !same }))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = eval_expr(expr, row, schema, vars)?;
            let l = eval_expr(low, row, schema, vars)?;
            let h = eval_expr(high, row, schema, vars)?;
            if v.is_null() || l.is_null() || h.is_null() {
                return Ok(SqlValue::Null);
            }
            let ci = schema.col_ci_as(expr);
            let inside = compare_sql_values(&v, &l, ci)? != Ordering::Less
                && compare_sql_values(&v, &h, ci)? != Ordering::Greater;
            Ok(SqlValue::Bit(if *negated { !inside } else { inside }))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let v = eval_expr(expr, row, schema, vars)?;
            if v.is_null() {
                return Ok(SqlValue::Null);
            }
            let ci = schema.col_ci_as(expr);
            let mut saw_null = false;
            for item in list {
                let iv = eval_expr(item, row, schema, vars)?;
                if iv.is_null() {
                    saw_null = true;
                } else if compare_sql_values(&v, &iv, ci)? == Ordering::Equal {
                    return Ok(SqlValue::Bit(!*negated));
                }
            }
            if saw_null {
                Ok(SqlValue::Null)
            } else {
                Ok(SqlValue::Bit(*negated))
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            negated,
        } => {
            let v = eval_expr(expr, row, schema, vars)?;
            let p = eval_expr(pattern, row, schema, vars)?;
            if v.is_null() || p.is_null() {
                return Ok(SqlValue::Null);
            }
            let esc = match escape {
                Some(e) => {
                    let ev = eval_expr(e, row, schema, vars)?;
                    sql_as_string(&ev).chars().next()
                }
                None => None,
            };
            let s_val = sql_as_string(&v);
            let p_val = sql_as_string(&p);
            let matched = if schema.col_ci_as(expr) {
                tsql_like(&s_val.to_lowercase(), &p_val.to_lowercase(), esc)
            } else {
                tsql_like(&s_val, &p_val, esc)
            };
            Ok(SqlValue::Bit(if *negated { !matched } else { matched }))
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            if let Some(op_expr) = operand {
                let ov = eval_expr(op_expr, row, schema, vars)?;
                if !ov.is_null() {
                    let ci = schema.col_ci_as(op_expr);
                    for (w, t) in when_clauses {
                        let wv = eval_expr(w, row, schema, vars)?;
                        if !wv.is_null() && compare_sql_values(&ov, &wv, ci)? == Ordering::Equal {
                            return eval_expr(t, row, schema, vars);
                        }
                    }
                }
            } else {
                for (w, t) in when_clauses {
                    if eval_predicate(w, row, schema, vars)? {
                        return eval_expr(t, row, schema, vars);
                    }
                }
            }
            match else_clause {
                Some(el) => eval_expr(el, row, schema, vars),
                None => Ok(SqlValue::Null),
            }
        }
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        }
        | Expr::Convert {
            expr,
            sql_type,
            is_try,
            ..
        } => {
            let v = eval_expr(expr, row, schema, vars)?;
            if v.is_null() {
                return Ok(SqlValue::Null);
            }
            match cast_sql_value(&v, sql_type) {
                Ok(res) => Ok(res),
                Err(_) if *is_try => Ok(SqlValue::Null),
                Err(e) => Err(e),
            }
        }
        Expr::FunctionCall { name, args, .. } => {
            eval_scalar_function(&name.table_name().to_ascii_uppercase(), args, row, schema, vars)
        }
        other => Err(SqlError::internal(format!(
            "unsupported planner expression: {other:?}"
        ))),
    }
}

fn eval_numeric_binop(
    op: BinaryOp,
    lv: &SqlValue,
    rv: &SqlValue,
    suppress_div0: bool,
) -> Result<SqlValue, SqlError> {
    if matches!(op, BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor) {
        let li = sql_as_i128(lv).ok_or_else(|| SqlError::internal("bitwise operand not int"))? as i64;
        let ri = sql_as_i128(rv).ok_or_else(|| SqlError::internal("bitwise operand not int"))? as i64;
        return Ok(SqlValue::BigInt(match op {
            BinaryOp::BitAnd => li & ri,
            BinaryOp::BitOr => li | ri,
            BinaryOp::BitXor => li ^ ri,
            _ => unreachable!(),
        }));
    }

    if let (Some(li), Some(ri)) = (sql_as_i128(lv), sql_as_i128(rv)) {
        if matches!(op, BinaryOp::Div | BinaryOp::Mod) && ri == 0 {
            if suppress_div0 {
                return Ok(SqlValue::Null);
            }
            return Err(SqlError::new(
                8134,
                16,
                1,
                "Divide by zero error encountered.",
            ));
        }
        let res = match op {
            BinaryOp::Add => li.wrapping_add(ri),
            BinaryOp::Sub => li.wrapping_sub(ri),
            BinaryOp::Mul => li.wrapping_mul(ri),
            BinaryOp::Div => li / ri,
            BinaryOp::Mod => li % ri,
            _ => unreachable!(),
        };
        return if matches!(lv, SqlValue::BigInt(_))
            || matches!(rv, SqlValue::BigInt(_))
            || res < i32::MIN as i128
            || res > i32::MAX as i128
        {
            Ok(SqlValue::BigInt(res as i64))
        } else {
            Ok(SqlValue::Int(res as i32))
        };
    }

    if let (Some(lf), Some(rf)) = (sql_as_f64(lv), sql_as_f64(rv)) {
        if matches!(op, BinaryOp::Div | BinaryOp::Mod) && rf == 0.0 {
            if suppress_div0 {
                return Ok(SqlValue::Null);
            }
            return Err(SqlError::new(
                8134,
                16,
                1,
                "Divide by zero error encountered.",
            ));
        }
        let res = match op {
            BinaryOp::Add => lf + rf,
            BinaryOp::Sub => lf - rf,
            BinaryOp::Mul => lf * rf,
            BinaryOp::Div => lf / rf,
            BinaryOp::Mod => lf % rf,
            _ => unreachable!(),
        };
        if let SqlValue::Decimal(d) = lv {
            let unscaled = (res * 10f64.powi(d.scale as i32)).round() as i128;
            return Ok(SqlValue::Decimal(SqlDecimal {
                unscaled,
                scale: d.scale,
            }));
        }
        if let SqlValue::Decimal(d) = rv {
            let unscaled = (res * 10f64.powi(d.scale as i32)).round() as i128;
            return Ok(SqlValue::Decimal(SqlDecimal {
                unscaled,
                scale: d.scale,
            }));
        }
        return Ok(SqlValue::Float(res));
    }

    Err(SqlError::internal("incompatible numeric operands"))
}

fn unwrap_variant_ref(mut v: &SqlValue) -> &SqlValue {
    while let SqlValue::Variant { value, .. } = v {
        v = value.as_ref();
    }
    v
}

fn coerce_to_guid(v: &SqlValue) -> Option<SqlValue> {
    match unwrap_variant_ref(v) {
        SqlValue::Guid(g) => Some(SqlValue::Guid(*g)),
        SqlValue::String(s) => pockettsql_types::parse_guid_str(s).ok().map(SqlValue::Guid),
        SqlValue::Binary(b) if b.len() == 16 => {
            let mut arr = [0u8; 16];
            arr.copy_from_slice(b);
            Some(SqlValue::Guid(arr))
        }
        _ => None,
    }
}

fn coerce_string_for_target(str_val: &SqlValue, target: &SqlValue) -> Result<SqlValue, SqlError> {
    let target_u = unwrap_variant_ref(target);
    let s_raw = match unwrap_variant_ref(str_val) {
        SqlValue::String(s) => s.as_str(),
        other => return Ok(other.clone()),
    };
    match target_u {
        SqlValue::Guid(_) => cast_sql_value(str_val, &SqlType::UniqueIdentifier),
        SqlValue::DateTimeOffset { .. } => cast_sql_value(str_val, &SqlType::DateTimeOffset(7)),
        SqlValue::DateTime2(_) => cast_sql_value(str_val, &SqlType::DateTime2(7)),
        SqlValue::Date(_) => cast_sql_value(str_val, &SqlType::Date),
        SqlValue::Bit(_) => cast_sql_value(str_val, &SqlType::Bit),
        SqlValue::TinyInt(_)
        | SqlValue::SmallInt(_)
        | SqlValue::Int(_)
        | SqlValue::BigInt(_) => {
            let t = s_raw.trim();
            if t.contains('.') || t.contains('e') || t.contains('E') {
                cast_sql_value(str_val, &SqlType::Float)
            } else {
                cast_sql_value(str_val, &SqlType::BigInt)
                    .or_else(|_| cast_sql_value(str_val, &SqlType::Float))
            }
        }
        SqlValue::Decimal(_) => {
            let t = s_raw.trim();
            if t.contains('e') || t.contains('E') {
                cast_sql_value(str_val, &SqlType::Float)
            } else {
                cast_sql_value(
                    str_val,
                    &SqlType::Decimal {
                        precision: 38,
                        scale: 10,
                    },
                )
            }
        }
        SqlValue::Real(_) | SqlValue::Float(_) => cast_sql_value(str_val, &SqlType::Float),
        _ => Ok(str_val.clone()),
    }
}

fn compare_sql_values(lv: &SqlValue, rv: &SqlValue, ci: bool) -> Result<Ordering, SqlError> {
    let lu = unwrap_variant_ref(lv);
    let ru = unwrap_variant_ref(rv);
    match (lu, ru) {
        (SqlValue::String(_), other) if !matches!(other, SqlValue::String(_) | SqlValue::Null) => {
            let coerced = coerce_string_for_target(lu, other)?;
            Ok(SqlKey::from_sql_value(&coerced, ci).cmp(&SqlKey::from_sql_value(other, ci)))
        }
        (other, SqlValue::String(_)) if !matches!(other, SqlValue::String(_) | SqlValue::Null) => {
            let coerced = coerce_string_for_target(ru, other)?;
            Ok(SqlKey::from_sql_value(other, ci).cmp(&SqlKey::from_sql_value(&coerced, ci)))
        }
        _ => Ok(SqlKey::from_sql_value(lu, ci).cmp(&SqlKey::from_sql_value(ru, ci))),
    }
}

fn cast_sql_value(v: &SqlValue, ty: &SqlType) -> Result<SqlValue, SqlError> {
    match ty {
        SqlType::Bit => {
            if let Some(i) = sql_as_i128(v) {
                Ok(SqlValue::Bit(i != 0))
            } else {
                Ok(SqlValue::Bit(sql_as_string(v).trim().eq_ignore_ascii_case("true")))
            }
        }
        SqlType::TinyInt => sql_as_i128(v)
            .or_else(|| sql_as_f64(v).map(|f| f.trunc() as i128))
            .map(|i| SqlValue::TinyInt(i as u8))
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::SmallInt => sql_as_i128(v)
            .or_else(|| sql_as_f64(v).map(|f| f.trunc() as i128))
            .map(|i| SqlValue::SmallInt(i as i16))
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::Int => sql_as_i128(v)
            .or_else(|| sql_as_f64(v).map(|f| f.trunc() as i128))
            .map(|i| SqlValue::Int(i as i32))
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::BigInt => sql_as_i128(v)
            .or_else(|| sql_as_f64(v).map(|f| f.trunc() as i128))
            .map(|i| SqlValue::BigInt(i as i64))
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::Real => sql_as_f64(v)
            .map(|f| SqlValue::Real(f as f32))
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::Float => sql_as_f64(v)
            .map(SqlValue::Float)
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::Decimal { scale, .. } => sql_as_f64(v)
            .map(|f| {
                let s = (*scale).min(SqlDecimal::MAX_PRECISION);
                let u = (f * 10f64.powi(s as i32)).round() as i128;
                SqlValue::Decimal(SqlDecimal { unscaled: u, scale: s })
            })
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::Money | SqlType::SmallMoney => sql_as_f64(v)
            .map(|f| {
                let s = 4u8;
                let u = (f * 10_000.0).round() as i128;
                SqlValue::Decimal(SqlDecimal { unscaled: u, scale: s })
            })
            .ok_or_else(|| SqlError::internal("cast error")),
        SqlType::Date => match v {
            SqlValue::Date(d) => Ok(SqlValue::Date(*d)),
            SqlValue::DateTime2(dt) => Ok(SqlValue::Date(dt.date())),
            SqlValue::DateTimeOffset { dt, .. } => Ok(SqlValue::Date(dt.date())),
            SqlValue::TinyInt(_)
            | SqlValue::SmallInt(_)
            | SqlValue::Int(_)
            | SqlValue::BigInt(_)
            | SqlValue::Real(_)
            | SqlValue::Float(_)
            | SqlValue::Decimal(_) => {
                let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
                let days = sql_as_i128(v)
                    .or_else(|| sql_as_f64(v).map(|f| f.trunc() as i128))
                    .unwrap_or(0) as i64;
                let delta = chrono::Duration::try_days(days)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'date' column caused an overflow."))?;
                epoch
                    .checked_add_signed(delta)
                    .map(SqlValue::Date)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'date' column caused an overflow."))
            }
            SqlValue::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(SqlValue::Date(
                        chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
                    ))
                } else {
                    pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                        .map(|(dt, _)| SqlValue::Date(dt.date()))
                        .ok_or_else(|| SqlError::conversion_failed(s, "date"))
                }
            }
            _ => Err(SqlError::internal("cast error to date")),
        },
        SqlType::DateTime | SqlType::SmallDateTime | SqlType::DateTime2(_) => match v {
            SqlValue::Date(d) => Ok(SqlValue::DateTime2(d.and_hms_opt(0, 0, 0).unwrap())),
            SqlValue::DateTime2(dt) => Ok(SqlValue::DateTime2(*dt)),
            SqlValue::DateTimeOffset { dt, .. } => Ok(SqlValue::DateTime2(*dt)),
            SqlValue::TinyInt(_)
            | SqlValue::SmallInt(_)
            | SqlValue::Int(_)
            | SqlValue::BigInt(_)
            | SqlValue::Real(_)
            | SqlValue::Float(_)
            | SqlValue::Decimal(_) => {
                let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap();
                let ms = sql_as_f64(v)
                    .map(|f| f * 86_400_000.0)
                    .filter(|f| f.is_finite() && *f >= (i64::MIN as f64) && *f <= (i64::MAX as f64))
                    .map(|f| f.round() as i64)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'datetime' column caused an overflow."))?;
                let delta = chrono::Duration::try_milliseconds(ms)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'datetime' column caused an overflow."))?;
                epoch
                    .checked_add_signed(delta)
                    .map(SqlValue::DateTime2)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'datetime' column caused an overflow."))
            }
            SqlValue::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(SqlValue::DateTime2(
                        chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                            .unwrap()
                            .and_hms_opt(0, 0, 0)
                            .unwrap(),
                    ))
                } else {
                    pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                        .map(|(dt, _)| SqlValue::DateTime2(dt))
                        .ok_or_else(|| SqlError::conversion_failed(s, "datetime"))
                }
            }
            _ => Err(SqlError::internal("cast error to datetime")),
        },
        SqlType::DateTimeOffset(_) => match v {
            SqlValue::Date(d) => Ok(SqlValue::DateTimeOffset {
                dt: d.and_hms_opt(0, 0, 0).unwrap(),
                offset_minutes: 0,
            }),
            SqlValue::DateTime2(dt) => Ok(SqlValue::DateTimeOffset {
                dt: *dt,
                offset_minutes: 0,
            }),
            SqlValue::DateTimeOffset { dt, offset_minutes } => Ok(SqlValue::DateTimeOffset {
                dt: *dt,
                offset_minutes: *offset_minutes,
            }),
            SqlValue::TinyInt(_)
            | SqlValue::SmallInt(_)
            | SqlValue::Int(_)
            | SqlValue::BigInt(_)
            | SqlValue::Real(_)
            | SqlValue::Float(_)
            | SqlValue::Decimal(_) => {
                let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap();
                let ms = sql_as_f64(v)
                    .map(|f| f * 86_400_000.0)
                    .filter(|f| f.is_finite() && *f >= (i64::MIN as f64) && *f <= (i64::MAX as f64))
                    .map(|f| f.round() as i64)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'datetimeoffset' column caused an overflow."))?;
                let delta = chrono::Duration::try_milliseconds(ms)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'datetimeoffset' column caused an overflow."))?;
                let dt = epoch
                    .checked_add_signed(delta)
                    .ok_or_else(|| SqlError::new(517, 16, 1, "Adding a value to a 'datetimeoffset' column caused an overflow."))?;
                Ok(SqlValue::DateTimeOffset {
                    dt,
                    offset_minutes: 0,
                })
            }
            SqlValue::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(SqlValue::DateTimeOffset {
                        dt: chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                            .unwrap()
                            .and_hms_opt(0, 0, 0)
                            .unwrap(),
                        offset_minutes: 0,
                    })
                } else {
                    pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                        .map(|(dt, offset_minutes)| SqlValue::DateTimeOffset { dt, offset_minutes })
                        .ok_or_else(|| SqlError::conversion_failed(s, "datetimeoffset"))
                }
            }
            _ => Err(SqlError::internal("cast error to datetimeoffset")),
        },
        SqlType::Time(scale) => {
            let dt = match v {
                SqlValue::DateTime2(dt) => *dt,
                SqlValue::DateTimeOffset { dt, .. } => *dt,
                SqlValue::String(s) => {
                    let t = s.trim();
                    if t.is_empty() {
                        chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                            .unwrap()
                            .and_hms_opt(0, 0, 0)
                            .unwrap()
                    } else {
                        pockettsql_catalog::tz::parse_datetimeoffset_any(t)
                            .map(|(dt, _)| dt)
                            .ok_or_else(|| SqlError::conversion_failed(s, "time"))?
                    }
                }
                _ => return Err(SqlError::internal("cast error to time")),
            };
            let fmt = if *scale == 0 { "%H:%M:%S" } else { "%H:%M:%S%.3f" };
            Ok(SqlValue::String(dt.format(fmt).to_string()))
        }
        SqlType::UniqueIdentifier => match v {
            SqlValue::Guid(g) => Ok(SqlValue::Guid(*g)),
            SqlValue::String(s) => pockettsql_types::parse_guid_str(s).map(SqlValue::Guid),
            SqlValue::Binary(b) if b.len() == 16 => {
                let mut arr = [0u8; 16];
                arr.copy_from_slice(b);
                Ok(SqlValue::Guid(arr))
            }
            _ => Err(SqlError::internal("cast error to uniqueidentifier")),
        },
        SqlType::Char(_)
        | SqlType::VarChar(_)
        | SqlType::NChar(_)
        | SqlType::NVarChar(_) => Ok(SqlValue::String(sql_as_string(v))),
        _ => Err(SqlError::internal("unsupported planner cast target")),
    }
}

fn eval_scalar_function(
    fn_upper: &str,
    args: &[FunctionArg],
    row: &[SqlValue],
    schema: &RowSchema,
    vars: &dyn SessionVarsView,
) -> Result<SqlValue, SqlError> {
    let mut vals = Vec::with_capacity(args.len());
    for a in args {
        match a {
            FunctionArg::Star => vals.push(SqlValue::Int(1)),
            FunctionArg::Expr(e) => vals.push(eval_expr(e, row, schema, vars)?),
        }
    }

    match fn_upper {
        "COALESCE" => Ok(vals.into_iter().find(|v| !v.is_null()).unwrap_or(SqlValue::Null)),
        "ISNULL" => {
            if vals.len() >= 2 && !vals[0].is_null() {
                Ok(vals[0].clone())
            } else if vals.len() >= 2 {
                Ok(vals[1].clone())
            } else {
                Ok(SqlValue::Null)
            }
        }
        "NULLIF" => {
            if vals.len() >= 2
                && !vals[0].is_null()
                && !vals[1].is_null()
                && SqlKey::from_sql_value(&vals[0], true) == SqlKey::from_sql_value(&vals[1], true)
            {
                Ok(SqlValue::Null)
            } else {
                Ok(vals.into_iter().next().unwrap_or(SqlValue::Null))
            }
        }
        "IIF" => {
            if let Some(FunctionArg::Expr(cond_e)) = args.first()
                && vals.len() >= 3
            {
                if eval_predicate(cond_e, row, schema, vars)? {
                    Ok(vals[1].clone())
                } else {
                    Ok(vals[2].clone())
                }
            } else {
                Ok(SqlValue::Null)
            }
        }
        "LEN" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::Int(sql_as_string(v).trim_end_matches(' ').chars().count() as i32)),
            _ => Ok(SqlValue::Null),
        },
        "DATALENGTH" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::Int(sql_as_string(v).len() as i32)),
            _ => Ok(SqlValue::Null),
        },
        "UPPER" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::String(sql_as_string(v).to_uppercase())),
            _ => Ok(SqlValue::Null),
        },
        "LOWER" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::String(sql_as_string(v).to_lowercase())),
            _ => Ok(SqlValue::Null),
        },
        "TRIM" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::String(sql_as_string(v).trim().to_string())),
            _ => Ok(SqlValue::Null),
        },
        "LTRIM" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::String(sql_as_string(v).trim_start().to_string())),
            _ => Ok(SqlValue::Null),
        },
        "RTRIM" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::String(sql_as_string(v).trim_end().to_string())),
            _ => Ok(SqlValue::Null),
        },
        "LEFT" => {
            if vals.len() >= 2 && !vals[0].is_null() && !vals[1].is_null() {
                let s = sql_as_string(&vals[0]);
                let n = sql_as_i128(&vals[1]).unwrap_or(0).max(0) as usize;
                Ok(SqlValue::String(s.chars().take(n).collect()))
            } else {
                Ok(SqlValue::Null)
            }
        }
        "RIGHT" => {
            if vals.len() >= 2 && !vals[0].is_null() && !vals[1].is_null() {
                let s = sql_as_string(&vals[0]);
                let n = sql_as_i128(&vals[1]).unwrap_or(0).max(0) as usize;
                let total = s.chars().count();
                Ok(SqlValue::String(s.chars().skip(total.saturating_sub(n)).collect()))
            } else {
                Ok(SqlValue::Null)
            }
        }
        "SUBSTRING" => {
            if vals.len() >= 3 && !vals[0].is_null() && !vals[1].is_null() && !vals[2].is_null() {
                let s = sql_as_string(&vals[0]);
                let start_1 = sql_as_i128(&vals[1]).unwrap_or(1);
                let len = sql_as_i128(&vals[2]).unwrap_or(0).max(0);
                let zero_idx = (start_1 - 1).max(0) as usize;
                let eff_len = (len - (1 - start_1).max(0)).max(0) as usize;
                Ok(SqlValue::String(s.chars().skip(zero_idx).take(eff_len).collect()))
            } else {
                Ok(SqlValue::Null)
            }
        }
        "REPLACE" => {
            if vals.len() >= 3 && !vals[0].is_null() && !vals[1].is_null() && !vals[2].is_null() {
                Ok(SqlValue::String(
                    sql_as_string(&vals[0]).replace(&sql_as_string(&vals[1]), &sql_as_string(&vals[2])),
                ))
            } else {
                Ok(SqlValue::Null)
            }
        }
        "CHARINDEX" => {
            if vals.len() >= 2 && !vals[0].is_null() && !vals[1].is_null() {
                let needle = sql_as_string(&vals[0]).to_lowercase();
                let hay = sql_as_string(&vals[1]).to_lowercase();
                let start = vals
                    .get(2)
                    .and_then(sql_as_i128)
                    .map(|x| (x - 1).max(0) as usize)
                    .unwrap_or(0);
                let sub: String = hay.chars().skip(start).collect();
                if let Some(byte_idx) = sub.find(&needle) {
                    let char_off = sub[..byte_idx].chars().count();
                    Ok(SqlValue::Int((start + char_off + 1) as i32))
                } else {
                    Ok(SqlValue::Int(0))
                }
            } else {
                Ok(SqlValue::Null)
            }
        }
        "CONCAT" => {
            let mut s = String::new();
            for v in vals {
                if !v.is_null() {
                    s.push_str(&sql_as_string(&v));
                }
            }
            Ok(SqlValue::String(s))
        }
        "CONCAT_WS" => {
            let Some(sep_val) = vals.first() else {
                return Ok(SqlValue::String(String::new()));
            };
            if sep_val.is_null() {
                return Ok(SqlValue::Null);
            }
            let sep = sql_as_string(sep_val);
            let parts: Vec<String> = vals
                .iter()
                .skip(1)
                .filter(|v| !v.is_null())
                .map(sql_as_string)
                .collect();
            Ok(SqlValue::String(parts.join(&sep)))
        }
        "ABS" => match vals.first() {
            Some(SqlValue::Int(x)) => Ok(SqlValue::Int(x.abs())),
            Some(SqlValue::BigInt(x)) => Ok(SqlValue::BigInt(x.abs())),
            Some(SqlValue::Decimal(d)) => Ok(SqlValue::Decimal(SqlDecimal {
                unscaled: d.unscaled.abs(),
                scale: d.scale,
            })),
            Some(v) if !v.is_null() => Ok(SqlValue::Float(sql_as_f64(v).unwrap_or(0.0).abs())),
            _ => Ok(SqlValue::Null),
        },
        "FLOOR" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::Float(sql_as_f64(v).unwrap_or(0.0).floor())),
            _ => Ok(SqlValue::Null),
        },
        "CEILING" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::Float(sql_as_f64(v).unwrap_or(0.0).ceil())),
            _ => Ok(SqlValue::Null),
        },
        "ROUND" => {
            if vals.len() >= 2 && !vals[0].is_null() && !vals[1].is_null() {
                let x = sql_as_f64(&vals[0]).unwrap_or(0.0);
                let digits = sql_as_i128(&vals[1]).unwrap_or(0) as i32;
                let factor = 10f64.powi(digits);
                Ok(SqlValue::Float((x * factor).round() / factor))
            } else {
                Ok(SqlValue::Null)
            }
        }
        "SIGN" => match vals.first() {
            Some(v) if !v.is_null() => {
                let f = sql_as_f64(v).unwrap_or(0.0);
                Ok(SqlValue::Int(if f > 0.0 { 1 } else if f < 0.0 { -1 } else { 0 }))
            }
            _ => Ok(SqlValue::Null),
        },
        "POWER" => {
            if vals.len() >= 2 && !vals[0].is_null() && !vals[1].is_null() {
                let a = sql_as_f64(&vals[0]).unwrap_or(0.0);
                let b = sql_as_f64(&vals[1]).unwrap_or(0.0);
                Ok(SqlValue::Float(a.powf(b)))
            } else {
                Ok(SqlValue::Null)
            }
        }
        "SQRT" => match vals.first() {
            Some(v) if !v.is_null() => Ok(SqlValue::Float(sql_as_f64(v).unwrap_or(0.0).sqrt())),
            _ => Ok(SqlValue::Null),
        },
        "YEAR" => match vals.first() {
            Some(SqlValue::Date(d)) => Ok(SqlValue::Int(d.year())),
            Some(SqlValue::DateTime2(dt)) => Ok(SqlValue::Int(dt.year())),
            Some(SqlValue::DateTimeOffset { dt, .. }) => Ok(SqlValue::Int(dt.year())),
            Some(SqlValue::Null) | None => Ok(SqlValue::Null),
            Some(other) => {
                let s = sql_as_string(other);
                if let Ok(d) = chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
                    Ok(SqlValue::Int(d.year()))
                } else {
                    Ok(SqlValue::Null)
                }
            }
        },
        "MONTH" => match vals.first() {
            Some(SqlValue::Date(d)) => Ok(SqlValue::Int(d.month() as i32)),
            Some(SqlValue::DateTime2(dt)) => Ok(SqlValue::Int(dt.month() as i32)),
            Some(SqlValue::DateTimeOffset { dt, .. }) => Ok(SqlValue::Int(dt.month() as i32)),
            Some(SqlValue::Null) | None => Ok(SqlValue::Null),
            Some(other) => {
                let s = sql_as_string(other);
                if let Ok(d) = chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
                    Ok(SqlValue::Int(d.month() as i32))
                } else {
                    Ok(SqlValue::Null)
                }
            }
        },
        "DAY" => match vals.first() {
            Some(SqlValue::Date(d)) => Ok(SqlValue::Int(d.day() as i32)),
            Some(SqlValue::DateTime2(dt)) => Ok(SqlValue::Int(dt.day() as i32)),
            Some(SqlValue::DateTimeOffset { dt, .. }) => Ok(SqlValue::Int(dt.day() as i32)),
            Some(SqlValue::Null) | None => Ok(SqlValue::Null),
            Some(other) => {
                let s = sql_as_string(other);
                if let Ok(d) = chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d") {
                    Ok(SqlValue::Int(d.day() as i32))
                } else {
                    Ok(SqlValue::Null)
                }
            }
        },
        _ => Err(SqlError::internal(format!(
            "unsupported planner scalar function: {fn_upper}"
        ))),
    }
}

fn tsql_like(text: &str, pattern: &str, escape: Option<char>) -> bool {
    let tc: Vec<char> = text.chars().collect();
    let pc: Vec<char> = pattern.chars().collect();
    tsql_like_rec(&tc, &pc, escape)
}

fn tsql_like_rec(t: &[char], p: &[char], esc: Option<char>) -> bool {
    let mut ti = 0usize;
    let mut pi = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() {
            if esc == Some(p[pi]) && pi + 1 < p.len() {
                if t[ti] == p[pi + 1] {
                    ti += 1;
                    pi += 2;
                    continue;
                }
            } else if p[pi] == '%' {
                star_pi = Some(pi);
                pi += 1;
                star_ti = ti;
                continue;
            } else if p[pi] == '_' || p[pi] == t[ti] {
                ti += 1;
                pi += 1;
                continue;
            }
        }
        if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}
