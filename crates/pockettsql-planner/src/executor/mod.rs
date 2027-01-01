use pockettsql_types::Collation;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use ahash::{AHashMap as HashMap, AHashSet as HashSet};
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


mod agg_sort;
mod eval;
mod joins;

use agg_sort::*;
pub use eval::{eval_expr, eval_predicate};
use eval::*;
use joins::*;

pub type ExecRow = Vec<SqlValue>;

#[derive(Debug, Clone)]
pub(super) struct DynamicRangeFilter {
    pub(super) col_lower: String,
    pub(super) min_val: SqlValue,
    pub(super) max_val: SqlValue,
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

    pub fn comparison_collation(&self, left: &Expr, right: &Expr) -> Collation {
        self.collation_of(&[left, right])
    }

    /// A column gives its collation. Without one, the text has that of the
    /// database. One `nvarchar` value gives all of them its order.
    fn collation_of(&self, values: &[&Expr]) -> Collation {
        let mut found = None;
        let mut national = false;
        for value in values {
            self.add_text(value, &mut found, &mut national);
        }
        found.unwrap_or_else(Collation::of_database).with_national(national)
    }

    fn add_text(&self, expr: &Expr, found: &mut Option<Collation>, national: &mut bool) {
        let is_national = |ty: &SqlType| matches!(ty, SqlType::NChar(_) | SqlType::NVarChar(_));
        if let Some(slot) = self.resolve_slot(expr) {
            let column = &self.cols[slot];
            if column.sql_type.is_string() {
                found.get_or_insert(column.collation);
                *national |= is_national(&column.sql_type);
            }
            return;
        }
        match expr {
            Expr::String { is_unicode, .. } => *national |= is_unicode,
            Expr::Cast { expr, sql_type, .. } | Expr::Convert { expr, sql_type, .. } if sql_type.is_string() => {
                self.add_text(expr, found, &mut false);
                *national |= is_national(sql_type);
            }
            Expr::Case { when_clauses, else_clause, .. } => {
                for value in when_clauses.iter().map(|(_, value)| value).chain(else_clause.as_deref()) {
                    self.add_text(value, found, national);
                }
            }
            Expr::FunctionCall { name, args, .. } => {
                let is = |names: &[&str]| names.iter().any(|f| name.table_name().eq_ignore_ascii_case(f));
                let values = if is(&["COALESCE", "ISNULL"]) {
                    &args[..]
                } else if is(&["IIF"]) {
                    args.get(1..).unwrap_or_default()
                } else {
                    let input = pockettsql_binder::expr::text_source(expr);
                    if !std::ptr::eq(input, expr) {
                        self.add_text(input, found, national);
                    }
                    return;
                };
                for value in values {
                    if let FunctionArg::Expr(value) = value { self.add_text(value, found, national) }
                }
            }
            _ => {}
        }
    }

    pub fn aggregate_collation(&self, kind: &AggFuncKind) -> Collation {
        match kind {
            AggFuncKind::CountExpr(e) | AggFuncKind::CountDistinct(e)
            | AggFuncKind::Sum(e) | AggFuncKind::Avg(e)
            | AggFuncKind::Min(e) | AggFuncKind::Max(e) => self.col_collation(e),
            AggFuncKind::CombineAvg { sum_expr, .. } => self.col_collation(sum_expr),
            AggFuncKind::CountStar => Collation::default(),
        }
    }

    pub fn col_collation(&self, expr: &Expr) -> Collation {
        self.resolve_slot(expr).map_or_else(|| self.collation_of(&[expr]), |i| self.cols[i].collation)
    }

    pub fn len(&self) -> usize {
        self.cols.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cols.is_empty()
    }
}

#[derive(Debug, Clone)]
pub(super) struct VarsSnapshot {
    vars: HashMap<String, (SqlType, SqlValue)>,
    sys_vars: HashMap<String, (SqlType, SqlValue)>,
    db_name: String,
    user_name: String,
    compat: i32,
    server_level: i32,
    unmask: bool,
    /// An aggregate has read a NULL.
    nulls: std::sync::Arc<AtomicBool>,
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
    fn server_level(&self) -> i32 {
        self.server_level
    }
    fn current_database(&self) -> String {
        self.db_name.clone()
    }
}

pub(super) fn collect_vars_from_expr(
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

pub(super) fn snapshot_vars(plan: &PhysicalPlan, vars: &dyn SessionVarsView) -> VarsSnapshot {
    let mut snap = VarsSnapshot {
        vars: HashMap::new(),
        sys_vars: HashMap::new(),
        db_name: vars.current_database(),
        user_name: vars.current_user().to_string(),
        compat: vars.compat_level(),
        server_level: vars.server_level(),
        nulls: std::sync::Arc::default(),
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
    let result = execute_with(plan, conn, &vars_snap, cfg);
    if vars_snap.nulls.load(AtomicOrdering::Relaxed) {
        vars.note_null_eliminated();
    }
    result
}

fn execute_with(plan: &PhysicalPlan, conn: &Connection, vars_snap: &VarsSnapshot, cfg: &PlannerConfig) -> Result<ResultSet, SqlError> {
    match plan {
        PhysicalPlan::Project { child, items, .. } => {
            let child_schema = RowSchema::from_vec(child.output_schema());
            let child_rows = execute_node(child, conn, vars_snap, cfg, None)?;
            let mut out_rows = Vec::with_capacity(child_rows.len());
            for r in &child_rows {
                let mut proj = Vec::with_capacity(items.len());
                for (expr, _) in items {
                    proj.push(eval_expr(expr, r, &child_schema, vars_snap)?);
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
            let rows = execute_node(other, conn, vars_snap, cfg, None)?;
            let columns = schema
                .into_iter()
                .map(|m| ColumnMeta::new(m.col_name, m.sql_type, m.nullable, false))
                .collect();
            Ok(ResultSet { columns, rows })
        }
    }
}

pub(super) fn execute_node(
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
                        let collation = schema.cols.get(i).map(|c| c.collation).unwrap_or_default();
                        SqlKey::from_sql_value(v, collation)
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

pub(super) fn translate_simple_sqlite_filter(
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

pub(super) fn scan_sqlite_conn(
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

pub(super) fn exec_seq_scan(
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

pub(super) fn exec_index_seek(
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

/// Every worker opens the database and reads its whole schema first, which
/// takes about as long for one object as a scan does for many rows.
fn outweighs_schema(conn: &Connection, rows: i128) -> bool {
    const ROWS_PER_OBJECT: i128 = 64;
    conn.prepare_cached("SELECT COUNT(*) FROM sqlite_schema").and_then(|mut s| s.query_row([], |r| r.get::<_, i64>(0)))
        .is_ok_and(|objects| rows >= i128::from(objects) * ROWS_PER_OBJECT)
}

pub(super) fn exec_parallel_scan(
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
    let Ok(key) = rel.table_meta.storage_rowid() else {
        return exec_seq_scan(rel, &[], conn, vars, dyn_range);
    };
    let bounds_sql = format!("SELECT MIN({key}), MAX({key}) FROM {phys_q}");
    let Ok((Some(min_id), Some(max_id))) = conn.query_row(&bounds_sql, [], |r| {
        Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?))
    }) else {
        // Without rowid table or empty table
        return exec_seq_scan(rel, &[], conn, vars, dyn_range);
    };

    let span = i128::from(max_id) - i128::from(min_id) + 1;
    if span < 512 || workers <= 1 {
        return exec_seq_scan(rel, &[], conn, vars, dyn_range);
    }

    let n_threads = workers.min(usize::try_from(span / 256).unwrap_or(usize::MAX)).max(1);
    if n_threads <= 1 || !outweighs_schema(conn, span) {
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
        "SELECT {} FROM {phys_q} WHERE {key} >= ?1 AND {key} <= ?2{extra_sql}",
        cols_sql.join(", ")
    );
    let schema = RowSchema::from_vec(rel.row_schema());

    // A signed rowid range can contain 2^64 entries. Compute endpoints
    // before narrowing so a final chunk ending at i64::MAX cannot wrap.
    let chunk_size = (span + n_threads as i128 - 1) / n_threads as i128;
    let mut ranges = Vec::with_capacity(n_threads);
    for t in 0..n_threads {
        let lo = i128::from(min_id) + (t as i128) * chunk_size;
        if lo > i128::from(max_id) {
            break;
        }
        let hi = (lo + chunk_size - 1).min(i128::from(max_id));
        let (Ok(lo), Ok(hi)) = (i64::try_from(lo), i64::try_from(hi)) else {
            return exec_seq_scan(rel, &[], conn, vars, dyn_range);
        };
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
                    unsafe {
                        let _ = rusqlite::ffi::sqlite3_db_config(
                            rconn.handle(),
                            rusqlite::ffi::SQLITE_DBCONFIG_LOOKASIDE,
                            std::ptr::null_mut::<std::ffi::c_void>(),
                            0 as std::ffi::c_int,
                            0 as std::ffi::c_int,
                        );
                    }
                    rconn.set_prepared_statement_cache_capacity(0);
                    let _ = rconn.execute_batch(
                        "PRAGMA mmap_size = 0; PRAGMA cache_size = -128; PRAGMA temp_store = MEMORY;",
                    );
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

