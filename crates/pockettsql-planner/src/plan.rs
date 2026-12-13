use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use pockettsql_binder::{SessionVarsView, sqlite_ident};
use pockettsql_catalog::{IndexMeta, TableMeta, load_table_indexes};
use pockettsql_parser::{
    BinaryOp, Expr, FunctionArg, JoinHint, JoinType, OrderByExpr, SelectItem,
    SelectStmt, SetExpr, TableFactor, UnaryOp,
};
use pockettsql_types::{ColumnMeta, SqlError, SqlType, SqlValue};
use rusqlite::Connection;

use crate::equiv::{EquivMember, EquivalenceSet};
use crate::executor::execute_plan;
use crate::rewrite::{combine_conjuncts, rewrite_select, split_conjuncts};
use crate::stats::{
    TableStats, col_is_ci_as, estimate_join_selectivity, estimate_predicate_selectivity,
    extract_col_ref, load_or_estimate_table_stats,
};

const SEQ_PAGE_COST: f64 = 1.0;
const RANDOM_PAGE_COST: f64 = 4.0;
const CPU_TUPLE_COST: f64 = 0.01;
const CPU_INDEX_TUPLE_COST: f64 = 0.005;
const CPU_OPERATOR_COST: f64 = 0.0025;
const PARALLEL_SETUP_COST: f64 = 200.0;
const PARALLEL_TUPLE_COST: f64 = 0.002;
const PARALLEL_SCAN_MIN_ROWS: f64 = 4096.0;

#[derive(Debug, Clone, Default)]
pub struct PlannerConfig {
    pub parallel_db_path: Option<PathBuf>,
    pub maxdop: usize,
    pub trancount: i32,
    pub force_for_showplan: bool,
}

impl PlannerConfig {
    pub fn effective_workers(&self) -> usize {
        let cores = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(4)
            .clamp(1, 8);
        if self.maxdop > 0 {
            self.maxdop.clamp(1, 16)
        } else {
            cores
        }
    }

    pub fn allow_parallel_disk(&self) -> bool {
        self.trancount == 0 && self.parallel_db_path.is_some() && self.maxdop != 1
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Cost {
    pub startup: f64,
    pub total: f64,
    pub rows: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinOp {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

impl JoinOp {
    pub fn as_str(self) -> &'static str {
        match self {
            JoinOp::Inner => "Inner Join",
            JoinOp::Left => "Left Outer Join",
            JoinOp::Right => "Right Outer Join",
            JoinOp::Full => "Full Outer Join",
            JoinOp::Cross => "Cross Join",
        }
    }
}

/// Physical slot descriptor inside intermediate execution tuples.
#[derive(Debug, Clone)]
pub struct RowColMeta {
    pub rel_idx: usize,
    pub alias_lower: String,
    pub col_name: String,
    pub col_lower: String,
    pub sql_type: SqlType,
    pub nullable: bool,
    pub ci_as: bool,
}

#[derive(Debug, Clone)]
pub struct IndexSeekSpec {
    pub index_name: String,
    pub key_cols: Vec<String>,
    pub eq_preds: Vec<(String, Expr)>,
    pub range_preds: Vec<(String, BinaryOp, Expr)>,
}

#[derive(Debug, Clone)]
pub struct RelScanSpec {
    pub rel_idx: usize,
    pub table_meta: TableMeta,
    pub alias: String,
    pub alias_lower: String,
    pub display_name: String,
    pub stats: TableStats,
    pub indexes: Vec<IndexMeta>,
    /// Columns materialized from SQLite for this relation (`col_name`, `sql_type`, `nullable`, `ci_as`).
    pub needed_cols: Vec<(String, SqlType, bool, bool)>,
    /// Derived-table column rename mapping if flattened from `TableFactor::Derived`
    /// (`outer_col_lower -> inner_table_col_name`).
    pub col_alias_map: HashMap<String, String>,
    pub base_filters: Vec<Expr>,
    pub selectivity: f64,
}

impl RelScanSpec {
    pub fn row_schema(&self) -> Vec<RowColMeta> {
        self.needed_cols
            .iter()
            .map(|(name, ty, nullable, ci_as)| RowColMeta {
                rel_idx: self.rel_idx,
                alias_lower: self.alias_lower.clone(),
                col_name: name.clone(),
                col_lower: name.to_ascii_lowercase(),
                sql_type: ty.clone(),
                nullable: *nullable,
                ci_as: *ci_as,
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AggFuncKind {
    CountStar,
    CountExpr(Expr),
    CountDistinct(Expr),
    Sum(Expr),
    Avg(Expr),
    Min(Expr),
    Max(Expr),
}

#[derive(Debug, Clone)]
pub struct AggSpec {
    pub key: String,
    pub kind: AggFuncKind,
    pub sql_type: SqlType,
    pub nullable: bool,
}

pub type PathKey = (usize, String, bool); // (rel_idx, col_lower, asc)

#[derive(Debug, Clone)]
pub enum PhysicalPlan {
    SeqScan {
        rel: RelScanSpec,
        est_rows: f64,
        cost: Cost,
        pathkeys: Vec<PathKey>,
    },
    ParallelSeqScan {
        rel: RelScanSpec,
        workers: usize,
        est_rows: f64,
        cost: Cost,
    },
    IndexSeek {
        rel: RelScanSpec,
        seek: IndexSeekSpec,
        est_rows: f64,
        cost: Cost,
        pathkeys: Vec<PathKey>,
    },
    Filter {
        child: Box<PhysicalPlan>,
        pred: Expr,
        est_rows: f64,
        cost: Cost,
    },
    HashJoin {
        left: Box<PhysicalPlan>,
        right: Box<PhysicalPlan>,
        join_type: JoinOp,
        /// Hash equi-join key expressions aligned with `left` and `right` schemas.
        eq_keys: Vec<(Expr, Expr)>,
        extra_preds: Vec<Expr>,
        /// True if `right` is the build side; false if `left` is the build side.
        build_right: bool,
        parallel: bool,
        workers: usize,
        push_minmax: bool,
        est_rows: f64,
        cost: Cost,
    },
    MergeJoin {
        left: Box<PhysicalPlan>,
        right: Box<PhysicalPlan>,
        join_type: JoinOp,
        eq_keys: Vec<(Expr, Expr, bool)>,
        extra_preds: Vec<Expr>,
        est_rows: f64,
        cost: Cost,
        pathkeys: Vec<PathKey>,
    },
    NestedLoopJoin {
        left: Box<PhysicalPlan>,
        right: Box<PhysicalPlan>,
        join_type: JoinOp,
        extra_preds: Vec<Expr>,
        est_rows: f64,
        cost: Cost,
    },
    ParallelHashAggregate {
        child: Box<PhysicalPlan>,
        group_by: Vec<(Expr, RowColMeta)>,
        aggs: Vec<AggSpec>,
        having: Option<Expr>,
        workers: usize,
        est_rows: f64,
        cost: Cost,
    },
    Sort {
        child: Box<PhysicalPlan>,
        order_by: Vec<OrderByExpr>,
        est_rows: f64,
        cost: Cost,
    },
    TopNHeapSort {
        child: Box<PhysicalPlan>,
        order_by: Vec<OrderByExpr>,
        limit: usize,
        offset: usize,
        est_rows: f64,
        cost: Cost,
    },
    Limit {
        child: Box<PhysicalPlan>,
        limit: Option<usize>,
        offset: usize,
        est_rows: f64,
        cost: Cost,
    },
    Distinct {
        child: Box<PhysicalPlan>,
        est_rows: f64,
        cost: Cost,
    },
    Project {
        child: Box<PhysicalPlan>,
        items: Vec<(Expr, ColumnMeta)>,
        est_rows: f64,
        cost: Cost,
    },
}

impl PhysicalPlan {
    pub fn cost(&self) -> Cost {
        match self {
            PhysicalPlan::SeqScan { cost, .. }
            | PhysicalPlan::ParallelSeqScan { cost, .. }
            | PhysicalPlan::IndexSeek { cost, .. }
            | PhysicalPlan::Filter { cost, .. }
            | PhysicalPlan::HashJoin { cost, .. }
            | PhysicalPlan::MergeJoin { cost, .. }
            | PhysicalPlan::NestedLoopJoin { cost, .. }
            | PhysicalPlan::ParallelHashAggregate { cost, .. }
            | PhysicalPlan::Sort { cost, .. }
            | PhysicalPlan::TopNHeapSort { cost, .. }
            | PhysicalPlan::Limit { cost, .. }
            | PhysicalPlan::Distinct { cost, .. }
            | PhysicalPlan::Project { cost, .. } => *cost,
        }
    }

    pub fn est_rows(&self) -> f64 {
        match self {
            PhysicalPlan::SeqScan { est_rows, .. }
            | PhysicalPlan::ParallelSeqScan { est_rows, .. }
            | PhysicalPlan::IndexSeek { est_rows, .. }
            | PhysicalPlan::Filter { est_rows, .. }
            | PhysicalPlan::HashJoin { est_rows, .. }
            | PhysicalPlan::MergeJoin { est_rows, .. }
            | PhysicalPlan::NestedLoopJoin { est_rows, .. }
            | PhysicalPlan::ParallelHashAggregate { est_rows, .. }
            | PhysicalPlan::Sort { est_rows, .. }
            | PhysicalPlan::TopNHeapSort { est_rows, .. }
            | PhysicalPlan::Limit { est_rows, .. }
            | PhysicalPlan::Distinct { est_rows, .. }
            | PhysicalPlan::Project { est_rows, .. } => *est_rows,
        }
    }

    pub fn pathkeys(&self) -> &[PathKey] {
        match self {
            PhysicalPlan::SeqScan { pathkeys, .. }
            | PhysicalPlan::IndexSeek { pathkeys, .. }
            | PhysicalPlan::MergeJoin { pathkeys, .. } => pathkeys,
            PhysicalPlan::Filter { child, .. } | PhysicalPlan::Limit { child, .. } => {
                child.pathkeys()
            }
            _ => &[],
        }
    }

    pub fn output_schema(&self) -> Vec<RowColMeta> {
        match self {
            PhysicalPlan::SeqScan { rel, .. }
            | PhysicalPlan::ParallelSeqScan { rel, .. }
            | PhysicalPlan::IndexSeek { rel, .. } => rel.row_schema(),
            PhysicalPlan::Filter { child, .. }
            | PhysicalPlan::Sort { child, .. }
            | PhysicalPlan::TopNHeapSort { child, .. }
            | PhysicalPlan::Limit { child, .. }
            | PhysicalPlan::Distinct { child, .. } => child.output_schema(),
            PhysicalPlan::HashJoin { left, right, .. }
            | PhysicalPlan::MergeJoin { left, right, .. }
            | PhysicalPlan::NestedLoopJoin { left, right, .. } => {
                let mut s = left.output_schema();
                s.extend(right.output_schema());
                s
            }
            PhysicalPlan::ParallelHashAggregate {
                group_by, aggs, ..
            } => {
                let mut s: Vec<RowColMeta> = group_by.iter().map(|(_, m)| m.clone()).collect();
                for agg in aggs {
                    s.push(RowColMeta {
                        rel_idx: usize::MAX,
                        alias_lower: String::new(),
                        col_name: agg.key.clone(),
                        col_lower: agg.key.to_ascii_lowercase(),
                        sql_type: agg.sql_type.clone(),
                        nullable: agg.nullable,
                        ci_as: true,
                    });
                }
                s
            }
            PhysicalPlan::Project { items, .. } => items
                .iter()
                .map(|(_, cm)| RowColMeta {
                    rel_idx: usize::MAX,
                    alias_lower: String::new(),
                    col_name: cm.name.clone(),
                    col_lower: cm.name.to_ascii_lowercase(),
                    sql_type: cm.sql_type.clone(),
                    nullable: cm.nullable,
                    ci_as: true,
                })
                .collect(),
        }
    }
}

fn pathkeys_satisfy(have: &[PathKey], need: &[PathKey]) -> bool {
    if need.is_empty() {
        return true;
    }
    if have.len() < need.len() {
        return false;
    }
    have.iter()
        .zip(need.iter())
        .all(|(h, n)| h.0 == n.0 && h.1 == n.1 && h.2 == n.2)
}

/// Keeps Pareto-optimal physical paths: cheapest unsorted path + cheapest per distinct pathkeys.
fn add_path(paths: &mut Vec<PhysicalPlan>, candidate: PhysicalPlan) {
    let cand_cost = candidate.cost().total;
    let cand_pk = candidate.pathkeys().to_vec();

    // Dominated by an existing path with identical or empty pathkeys?
    let mut i = 0;
    let mut dominated = false;
    while i < paths.len() {
        let ex_cost = paths[i].cost().total;
        let ex_pk = paths[i].pathkeys();
        let ex_covers_cand = ex_pk == cand_pk.as_slice()
            || (cand_pk.is_empty() && !ex_pk.is_empty())
            || pathkeys_satisfy(ex_pk, &cand_pk);
        if ex_covers_cand && ex_cost <= cand_cost * 1.0001 {
            dominated = true;
            break;
        }
        let cand_covers_ex = (cand_pk.as_slice() == ex_pk) || pathkeys_satisfy(&cand_pk, ex_pk);
        if cand_covers_ex && cand_cost < ex_cost {
            paths.remove(i);
            continue;
        }
        i += 1;
    }
    if !dominated {
        paths.push(candidate);
    }
}

pub fn expr_is_supported(expr: &Expr) -> bool {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::String { .. }
        | Expr::Binary(_)
        | Expr::Var(_)
        | Expr::SysVar(_)
        | Expr::Ident(_) => true,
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
            expr_is_supported(expr)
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
                    | "SUBSTRING"
                    | "LEFT"
                    | "RIGHT"
                    | "REPLACE"
                    | "CHARINDEX"
                    | "CONCAT"
                    | "CONCAT_WS"
                    | "ABS"
                    | "ROUND"
                    | "FLOOR"
                    | "CEILING"
                    | "SIGN"
                    | "POWER"
                    | "SQRT"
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

fn expr_contains_agg(expr: &Expr) -> bool {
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
struct ExtractedRel {
    table_meta: TableMeta,
    alias: String,
    col_alias_map: HashMap<String, String>,
    derived_where: Option<Expr>,
}

fn extract_rel_from_factor(
    factor: &TableFactor,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Option<ExtractedRel> {
    match factor {
        TableFactor::Table {
            name,
            system_time,
            alias,
            ..
        } => {
            if system_time.is_some() || name.parts.len() > 2 {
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
            if has_rls || has_crypto {
                return None;
            }
            if !vars.has_unmask() && meta.columns.iter().any(|c| c.masking_function.is_some()) {
                return None;
            }
            if meta.columns.iter().any(|c| {
                matches!(
                    c.sql_type,
                    SqlType::Xml | SqlType::HierarchyId | SqlType::Geography | SqlType::Geometry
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
        TableFactor::Derived { query, alias } => {
            if !query.ctes.is_empty()
                || !query.order_by.is_empty()
                || query.offset.is_some()
                || query.fetch.is_some()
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
            let inner_ext = extract_rel_from_factor(&inner_q.from[0].factor, conn, vars)?;
            let mut col_alias_map = HashMap::new();
            for item in &inner_q.projection {
                match item {
                    SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {}
                    SelectItem::Expr { expr, alias: out_a } => {
                        let (_, orig_col) = extract_col_ref(expr)?;
                        let target_col = orig_col.to_ascii_lowercase();
                        let out_name = out_a.as_deref().unwrap_or(&orig_col).to_ascii_lowercase();
                        col_alias_map.insert(out_name, target_col);
                    }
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

fn qualify_unqualified_or_rebind_alias(
    expr: &Expr,
    old_alias_lower: &str,
    new_alias: &str,
    col_map: &HashMap<String, String>,
) -> Expr {
    match expr {
        Expr::Ident(col) => {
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
fn resolve_and_canonicalize_expr(
    expr: &Expr,
    rels: &[RelScanSpec],
    referenced_cols: &mut [HashSet<String>],
) -> Option<Expr> {
    match expr {
        Expr::Null
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::String { .. }
        | Expr::Binary(_)
        | Expr::Var(_)
        | Expr::SysVar(_) => Some(expr.clone()),
        Expr::Ident(col) => {
            let col_low = col.to_ascii_lowercase();
            let mut found: Option<(usize, String)> = None;
            for (i, r) in rels.iter().enumerate() {
                let phys_col = r
                    .col_alias_map
                    .get(&col_low)
                    .map(|s| s.as_str())
                    .unwrap_or(&col_low);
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
                if r.alias_lower == alias_part || r.table_meta.table_name.eq_ignore_ascii_case(&alias_part) {
                    let phys = r
                        .col_alias_map
                        .get(&col_part)
                        .map(|s| s.as_str())
                        .unwrap_or(&col_part);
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
            Some(Expr::Case {
                operand: op,
                when_clauses: wc,
                else_clause: el,
            })
        }
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        } => Some(Expr::Cast {
            expr: Box::new(resolve_and_canonicalize_expr(expr, rels, referenced_cols)?),
            sql_type: sql_type.clone(),
            is_try: *is_try,
        }),
        Expr::Convert {
            sql_type,
            expr,
            style,
            is_try,
        } => Some(Expr::Convert {
            sql_type: sql_type.clone(),
            expr: Box::new(resolve_and_canonicalize_expr(expr, rels, referenced_cols)?),
            style: match style {
                Some(s) => Some(Box::new(resolve_and_canonicalize_expr(
                    s,
                    rels,
                    referenced_cols,
                )?)),
                None => None,
            },
            is_try: *is_try,
        }),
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

fn collect_expr_rel_indices(expr: &Expr, rels: &[RelScanSpec], out: &mut HashSet<usize>) {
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

fn is_const_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Null | Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::String { .. } | Expr::Var(_) => true,
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::Convert { expr, .. } => {
            is_const_literal(expr)
        }
        _ => false,
    }
}

fn infer_expr_type(expr: &Expr, rels: &[RelScanSpec]) -> (SqlType, bool) {
    match expr {
        Expr::Null => (SqlType::Int, true),
        Expr::Bool(_) => (SqlType::Bit, false),
        Expr::Int(s) => {
            if s.parse::<i32>().is_ok() {
                (SqlType::Int, false)
            } else {
                (SqlType::BigInt, false)
            }
        }
        Expr::Float(_) => (SqlType::Float, false),
        Expr::String { is_unicode, .. } => (
            if *is_unicode {
                SqlType::NVarChar(None)
            } else {
                SqlType::VarChar(None)
            },
            false,
        ),
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            if let Some(r) = rels.iter().find(|r| r.alias_lower == parts[0])
                && let Some(c) = r
                    .table_meta
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&parts[1]))
            {
                return (c.sql_type.clone(), c.nullable);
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
                "COUNT" => (SqlType::Int, false),
                "COUNT_BIG" => (SqlType::BigInt, false),
                "SUM" | "MIN" | "MAX" => {
                    if let Some(FunctionArg::Expr(e)) = args.first() {
                        let (t, _) = infer_expr_type(e, rels);
                        (t, true)
                    } else {
                        (SqlType::Int, true)
                    }
                }
                "AVG" => {
                    if let Some(FunctionArg::Expr(e)) = args.first() {
                        let (t, _) = infer_expr_type(e, rels);
                        if t.is_integer() {
                            (t, true)
                        } else if t.is_decimal() {
                            (
                                SqlType::Decimal {
                                    precision: 38,
                                    scale: 6,
                                },
                                true,
                            )
                        } else {
                            (SqlType::Float, true)
                        }
                    } else {
                        (SqlType::Int, true)
                    }
                }
                "LEN" | "DATALENGTH" | "CHARINDEX" | "YEAR" | "MONTH" | "DAY" | "SIGN" => {
                    (SqlType::Int, true)
                }
                "UPPER" | "LOWER" | "TRIM" | "LTRIM" | "RTRIM" | "SUBSTRING" | "LEFT" | "RIGHT"
                | "REPLACE" | "CONCAT" | "CONCAT_WS" => (SqlType::NVarChar(None), true),
                "ABS" | "FLOOR" | "CEILING" | "ROUND" => {
                    if let Some(FunctionArg::Expr(e)) = args.first() {
                        infer_expr_type(e, rels)
                    } else {
                        (SqlType::Float, true)
                    }
                }
                "POWER" | "SQRT" => (SqlType::Float, true),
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
            if let Some((_, t)) = when_clauses.first() {
                infer_expr_type(t, rels)
            } else if let Some(e) = else_clause {
                infer_expr_type(e, rels)
            } else {
                (SqlType::NVarChar(None), true)
            }
        }
        _ => (SqlType::NVarChar(None), true),
    }
}

/// Replaces aggregate calls inside `expr` with `CompoundIdent([agg_key])` / `Ident(agg_key)`
/// while registering unique `AggSpec` descriptors.
fn rewrite_expr_with_aggs(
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

#[derive(Debug, Clone)]
struct JoinEdge {
    right_rel: usize,
    join_op: JoinOp,
    hint: Option<JoinHint>,
    eq_keys: Vec<(usize, String, usize, String)>, // (rel_a, col_a, rel_b, col_b)
    extra_preds: Vec<Expr>,
}

fn eval_const_usize(expr: &Expr, vars: &dyn SessionVarsView) -> Option<usize> {
    match expr {
        Expr::Int(s) => s.parse::<usize>().ok(),
        Expr::Var(v) => match vars.get_var(v)?.1 {
            SqlValue::Int(i) if i >= 0 => Some(i as usize),
            SqlValue::BigInt(i) if i >= 0 => Some(i as usize),
            SqlValue::SmallInt(i) if i >= 0 => Some(i as usize),
            SqlValue::TinyInt(i) => Some(i as usize),
            _ => None,
        },
        _ => None,
    }
}

fn build_single_rel_paths(
    rel: &RelScanSpec,
    vars: &dyn SessionVarsView,
    cfg: &PlannerConfig,
) -> Vec<PhysicalPlan> {
    let total_rows = (rel.stats.row_count as f64).max(1.0);
    let pages = (rel.stats.page_count as f64).max(1.0);
    let est_rows = (total_rows * rel.selectivity).max(1.0);

    let mut paths = Vec::new();

    // 1. Sequential Scan
    let seq_cost = Cost {
        startup: 0.0,
        total: pages * SEQ_PAGE_COST + total_rows * CPU_TUPLE_COST + est_rows * CPU_OPERATOR_COST,
        rows: est_rows,
    };
    paths.push(PhysicalPlan::SeqScan {
        rel: rel.clone(),
        est_rows,
        cost: seq_cost,
        pathkeys: Vec::new(),
    });

    // 2. Parallel Sequential Scan (only when on-disk WAL + trancount == 0 + enough rows or MAXDOP > 1)
    let workers = cfg.effective_workers();
    let par_threshold = if cfg.maxdop > 1 { 512.0 } else { PARALLEL_SCAN_MIN_ROWS };
    if cfg.allow_parallel_disk() && workers > 1 && total_rows >= par_threshold {
        let par_factor = (workers as f64).min(6.0) * 0.85;
        let par_cost = Cost {
            startup: PARALLEL_SETUP_COST,
            total: PARALLEL_SETUP_COST
                + (pages * SEQ_PAGE_COST + total_rows * CPU_TUPLE_COST) / par_factor
                + est_rows * PARALLEL_TUPLE_COST,
            rows: est_rows,
        };
        add_path(
            &mut paths,
            PhysicalPlan::ParallelSeqScan {
                rel: rel.clone(),
                workers,
                est_rows,
                cost: par_cost,
            },
        );
    }

    // 3. Index Seek candidates
    let mut alias_set = HashSet::new();
    alias_set.insert(rel.alias_lower.clone());

    for idx in &rel.indexes {
        if idx.columns.is_empty() {
            continue;
        }
        let mut eq_preds = Vec::new();
        let mut range_preds = Vec::new();
        let mut matched_exprs = Vec::new();

        for key_col in &idx.columns {
            let key_low = key_col.to_ascii_lowercase();
            let mut found_eq = false;
            for f in &rel.base_filters {
                if let Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left,
                    right,
                } = f
                {
                    if let Some((_, c)) = extract_col_ref(left)
                        && c.eq_ignore_ascii_case(&key_low)
                        && is_const_literal(right)
                    {
                        eq_preds.push((key_low.clone(), right.as_ref().clone()));
                        matched_exprs.push(f.clone());
                        found_eq = true;
                        break;
                    } else if let Some((_, c)) = extract_col_ref(right)
                        && c.eq_ignore_ascii_case(&key_low)
                        && is_const_literal(left)
                    {
                        eq_preds.push((key_low.clone(), left.as_ref().clone()));
                        matched_exprs.push(f.clone());
                        found_eq = true;
                        break;
                    }
                }
            }
            if !found_eq {
                // Check trailing range on this prefix column
                for f in &rel.base_filters {
                    if let Expr::BinaryOp { op, left, right } = f
                        && matches!(
                            op,
                            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
                        )
                    {
                        if let Some((_, c)) = extract_col_ref(left)
                            && c.eq_ignore_ascii_case(&key_low)
                            && is_const_literal(right)
                        {
                            range_preds.push((key_low.clone(), *op, right.as_ref().clone()));
                            matched_exprs.push(f.clone());
                        } else if let Some((_, c)) = extract_col_ref(right)
                            && c.eq_ignore_ascii_case(&key_low)
                            && is_const_literal(left)
                        {
                            let flipped = match op {
                                BinaryOp::Lt => BinaryOp::Gt,
                                BinaryOp::Le => BinaryOp::Ge,
                                BinaryOp::Gt => BinaryOp::Lt,
                                BinaryOp::Ge => BinaryOp::Le,
                                x => *x,
                            };
                            range_preds.push((key_low.clone(), flipped, left.as_ref().clone()));
                            matched_exprs.push(f.clone());
                        }
                    }
                }
                break;
            }
        }

        // Also allow PK/unique index sorted path scan for ORDER BY / MergeJoin sort elision!
        let mut idx_sel = 1.0;
        for m in &matched_exprs {
            idx_sel *= estimate_predicate_selectivity(m, &alias_set, &rel.stats, vars);
        }
        let seek_rows = if !matched_exprs.is_empty() {
            (total_rows * idx_sel).max(1.0)
        } else {
            total_rows
        };

        let sqlite_ordered = idx.columns.iter().all(|c_name| {
            rel.table_meta
                .columns
                .iter()
                .find(|cm| cm.name.eq_ignore_ascii_case(c_name))
                .is_some_and(|cm| {
                    matches!(
                        cm.sql_type,
                        SqlType::Bit
                            | SqlType::TinyInt
                            | SqlType::SmallInt
                            | SqlType::Int
                            | SqlType::BigInt
                            | SqlType::Real
                            | SqlType::Float
                            | SqlType::Date
                            | SqlType::DateTime
                            | SqlType::DateTime2(_)
                    )
                })
        });
        let pathkeys: Vec<PathKey> = if sqlite_ordered {
            idx.columns
                .iter()
                .map(|c| (rel.rel_idx, c.to_ascii_lowercase(), true))
                .collect()
        } else {
            Vec::new()
        };

        if !matched_exprs.is_empty() {
            let io_pages = if seek_rows <= 4.0 {
                0.25 * seek_rows
            } else {
                (seek_rows * 0.25).max(1.0).min(pages)
            };
            let cost = Cost {
                startup: 0.0,
                total: RANDOM_PAGE_COST * io_pages
                    + seek_rows * (CPU_INDEX_TUPLE_COST + CPU_TUPLE_COST),
                rows: est_rows,
            };
            add_path(
                &mut paths,
                PhysicalPlan::IndexSeek {
                    rel: rel.clone(),
                    seek: IndexSeekSpec {
                        index_name: idx.name.clone(),
                        key_cols: idx.columns.clone(),
                        eq_preds,
                        range_preds,
                    },
                    est_rows,
                    cost,
                    pathkeys,
                },
            );
        } else if !rel.needed_cols.is_empty() && !pathkeys.is_empty() {
            // Unfiltered ordered index scan (only useful when ORDER BY / MergeJoin needs pathkeys)
            let cost = Cost {
                startup: RANDOM_PAGE_COST,
                total: pages * RANDOM_PAGE_COST * 1.1 + total_rows * CPU_TUPLE_COST,
                rows: est_rows,
            };
            add_path(
                &mut paths,
                PhysicalPlan::SeqScan {
                    rel: rel.clone(),
                    est_rows,
                    cost,
                    pathkeys,
                },
            );
        }
    }

    paths
}

fn find_col_stats<'a>(
    rels: &'a [RelScanSpec],
    rel_idx: usize,
    col_lower: &str,
) -> Option<&'a crate::stats::ColumnStats> {
    rels.get(rel_idx).and_then(|r| r.stats.column(col_lower))
}

type MaskEqResult = (Vec<(Expr, Expr)>, Vec<(usize, String, usize, String)>);
type RawJoinSpec = (usize, usize, JoinOp, Option<JoinHint>, Option<Expr>);

fn mask_eq_keys(
    left_mask: usize,
    right_mask: usize,
    all_eqs: &[(usize, String, usize, String)],
    rels: &[RelScanSpec],
) -> MaskEqResult {
    let mut exprs = Vec::new();
    let mut pairs = Vec::new();
    let mut seen = HashSet::new();

    for (ra, ca, rb, cb) in all_eqs {
        let a_in_l = (left_mask & (1 << ra)) != 0;
        let b_in_l = (left_mask & (1 << rb)) != 0;
        let a_in_r = (right_mask & (1 << ra)) != 0;
        let b_in_r = (right_mask & (1 << rb)) != 0;

        if a_in_l && b_in_r {
            let key = (*ra, ca.clone(), *rb, cb.clone());
            if seen.insert(key) {
                let le = Expr::CompoundIdent(vec![rels[*ra].alias_lower.clone(), ca.clone()]);
                let re = Expr::CompoundIdent(vec![rels[*rb].alias_lower.clone(), cb.clone()]);
                exprs.push((le, re));
                pairs.push((*ra, ca.clone(), *rb, cb.clone()));
            }
        } else if b_in_l && a_in_r {
            let key = (*rb, cb.clone(), *ra, ca.clone());
            if seen.insert(key) {
                let le = Expr::CompoundIdent(vec![rels[*rb].alias_lower.clone(), cb.clone()]);
                let re = Expr::CompoundIdent(vec![rels[*ra].alias_lower.clone(), ca.clone()]);
                exprs.push((le, re));
                pairs.push((*rb, cb.clone(), *ra, ca.clone()));
            }
        }
    }
    (exprs, pairs)
}

fn estimate_join_pair_rows(
    left_rows: f64,
    right_rows: f64,
    join_op: JoinOp,
    pairs: &[(usize, String, usize, String)],
    rels: &[RelScanSpec],
) -> f64 {
    if pairs.is_empty() {
        return (left_rows * right_rows).max(1.0);
    }
    let mut sel = 1.0;
    for (ra, ca, rb, cb) in pairs {
        let s = estimate_join_selectivity(
            left_rows,
            find_col_stats(rels, *ra, ca),
            right_rows,
            find_col_stats(rels, *rb, cb),
        );
        sel *= s;
    }
    let inner_est = (left_rows * right_rows * sel).max(1.0);
    match join_op {
        JoinOp::Inner | JoinOp::Cross => inner_est,
        JoinOp::Left => inner_est.max(left_rows),
        JoinOp::Right => inner_est.max(right_rows),
        JoinOp::Full => inner_est.max(left_rows + right_rows * 0.5),
    }
}

#[allow(clippy::too_many_arguments)]
fn generate_join_candidates(
    left: &PhysicalPlan,
    right: &PhysicalPlan,
    join_op: JoinOp,
    hint: Option<JoinHint>,
    eq_exprs: &[(Expr, Expr)],
    eq_pairs: &[(usize, String, usize, String)],
    extra_preds: &[Expr],
    est_rows: f64,
    rels: &[RelScanSpec],
    cfg: &PlannerConfig,
) -> Vec<PhysicalPlan> {
    let mut candidates = Vec::new();
    let lc = left.cost();
    let rc = right.cost();
    let l_rows = lc.rows.max(1.0);
    let r_rows = rc.rows.max(1.0);
    let workers = cfg.effective_workers();

    let allow_hash = hint.is_none() || hint == Some(JoinHint::Hash);
    let allow_merge = hint.is_none() || hint == Some(JoinHint::Merge);
    let allow_loop = hint.is_none() || hint == Some(JoinHint::Loop);

    // 1. HashJoin (when equi-join keys exist)
    if allow_hash && !eq_exprs.is_empty() {
        let build_right = match join_op {
            JoinOp::Inner => r_rows <= l_rows,
            JoinOp::Left => true,   // build right, stream/probe left
            JoinOp::Right => false, // build left, stream/probe right
            JoinOp::Full => r_rows <= l_rows,
            JoinOp::Cross => r_rows <= l_rows,
        };
        let (build_c, probe_c) = if build_right { (rc, lc) } else { (lc, rc) };
        let par_probe = cfg.allow_parallel_disk() && workers > 1 && probe_c.rows >= 1024.0;
        let startup = build_c.total + build_c.rows * CPU_OPERATOR_COST * 2.0;
        let probe_cpu = if par_probe {
            (probe_c.rows * CPU_TUPLE_COST) / (workers as f64).min(4.0)
        } else {
            probe_c.rows * CPU_TUPLE_COST
        };
        let total = startup + probe_c.total + probe_cpu + est_rows * CPU_TUPLE_COST;
        let push_minmax = eq_exprs.len() == 1
            && matches!(join_op, JoinOp::Inner)
            && ((build_right
                && matches!(left, PhysicalPlan::SeqScan { .. } | PhysicalPlan::ParallelSeqScan { .. }))
                || (!build_right
                    && matches!(right, PhysicalPlan::SeqScan { .. } | PhysicalPlan::ParallelSeqScan { .. })));
        let _ = rels;
        candidates.push(PhysicalPlan::HashJoin {
            left: Box::new(left.clone()),
            right: Box::new(right.clone()),
            join_type: join_op,
            eq_keys: eq_exprs.to_vec(),
            extra_preds: extra_preds.to_vec(),
            build_right,
            parallel: par_probe,
            workers,
            push_minmax,
            est_rows,
            cost: Cost {
                startup,
                total,
                rows: est_rows,
            },
        });
    }

    // 2. MergeJoin (when equi-join keys exist)
    if allow_merge && !eq_exprs.is_empty() {
        let l_need: Vec<PathKey> = eq_pairs.iter().map(|(ra, ca, _, _)| (*ra, ca.clone(), true)).collect();
        let r_need: Vec<PathKey> = eq_pairs.iter().map(|(_, _, rb, cb)| (*rb, cb.clone(), true)).collect();

        let (l_child, l_cost) = if pathkeys_satisfy(left.pathkeys(), &l_need) {
            (left.clone(), lc)
        } else {
            let cmp_cost = l_rows * l_rows.log2().max(1.0) * CPU_OPERATOR_COST * 2.0;
            let c = Cost {
                startup: lc.total + cmp_cost,
                total: lc.total + cmp_cost + l_rows * CPU_TUPLE_COST,
                rows: l_rows,
            };
            let ob = eq_exprs
                .iter()
                .map(|(le, _)| OrderByExpr {
                    expr: le.clone(),
                    asc: true,
                })
                .collect();
            (
                PhysicalPlan::Sort {
                    child: Box::new(left.clone()),
                    order_by: ob,
                    est_rows: l_rows,
                    cost: c,
                },
                c,
            )
        };

        let (r_child, r_cost) = if pathkeys_satisfy(right.pathkeys(), &r_need) {
            (right.clone(), rc)
        } else {
            let cmp_cost = r_rows * r_rows.log2().max(1.0) * CPU_OPERATOR_COST * 2.0;
            let c = Cost {
                startup: rc.total + cmp_cost,
                total: rc.total + cmp_cost + r_rows * CPU_TUPLE_COST,
                rows: r_rows,
            };
            let ob = eq_exprs
                .iter()
                .map(|(_, re)| OrderByExpr {
                    expr: re.clone(),
                    asc: true,
                })
                .collect();
            (
                PhysicalPlan::Sort {
                    child: Box::new(right.clone()),
                    order_by: ob,
                    est_rows: r_rows,
                    cost: c,
                },
                c,
            )
        };

        let merge_startup = l_cost.startup.max(r_cost.startup);
        let merge_total =
            l_cost.total + r_cost.total + (l_rows + r_rows) * CPU_TUPLE_COST + est_rows * CPU_TUPLE_COST;
        let out_pathkeys = if matches!(join_op, JoinOp::Inner | JoinOp::Left) {
            l_need
        } else {
            Vec::new()
        };
        let eq_triples = eq_exprs
            .iter()
            .map(|(l, r)| (l.clone(), r.clone(), true))
            .collect();
        candidates.push(PhysicalPlan::MergeJoin {
            left: Box::new(l_child),
            right: Box::new(r_child),
            join_type: join_op,
            eq_keys: eq_triples,
            extra_preds: extra_preds.to_vec(),
            est_rows,
            cost: Cost {
                startup: merge_startup,
                total: merge_total,
                rows: est_rows,
            },
            pathkeys: out_pathkeys,
        });
    }

    // 3. NestedLoopJoin (always supported fallback, plus Cartesian / explicit LOOP hint)
    if allow_loop || eq_exprs.is_empty() {
        let mut all_preds = extra_preds.to_vec();
        for (l, r) in eq_exprs {
            all_preds.push(Expr::BinaryOp {
                op: BinaryOp::Eq,
                left: Box::new(l.clone()),
                right: Box::new(r.clone()),
            });
        }
        // Index-backed loop approximation vs full quadratic scan
        let inner_probe_cost = if matches!(right, PhysicalPlan::IndexSeek { .. }) && l_rows <= 5000.0
        {
            l_rows * (r_rows.log2().max(1.0) * RANDOM_PAGE_COST * 0.25 + CPU_TUPLE_COST)
        } else {
            l_rows * (r_rows * CPU_OPERATOR_COST + rc.total * 0.1)
        };
        let total = lc.total + rc.startup + inner_probe_cost + est_rows * CPU_TUPLE_COST;
        candidates.push(PhysicalPlan::NestedLoopJoin {
            left: Box::new(left.clone()),
            right: Box::new(right.clone()),
            join_type: join_op,
            extra_preds: all_preds,
            est_rows,
            cost: Cost {
                startup: lc.startup + rc.startup,
                total,
                rows: est_rows,
            },
        });
    }

    candidates
}

fn expand_select_items(
    projection: &[SelectItem],
    rels: &[RelScanSpec],
    has_agg_or_gb: bool,
    group_by_exprs: &[Expr],
    aggs: &mut Vec<AggSpec>,
    referenced_cols: &mut [HashSet<String>],
) -> Option<Vec<(Expr, ColumnMeta)>> {
    let mut items = Vec::new();
    for item in projection {
        match item {
            SelectItem::Wildcard => {
                if has_agg_or_gb {
                    return None;
                }
                for (i, r) in rels.iter().enumerate() {
                    for c in &r.table_meta.columns {
                        if c.is_computed {
                            continue;
                        }
                        let col_low = c.name.to_ascii_lowercase();
                        referenced_cols[i].insert(col_low.clone());
                        let expr = Expr::CompoundIdent(vec![r.alias_lower.clone(), col_low]);
                        items.push((
                            expr,
                            ColumnMeta::new(c.name.clone(), c.sql_type.clone(), c.nullable, c.is_identity),
                        ));
                    }
                }
            }
            SelectItem::QualifiedWildcard(obj) => {
                if has_agg_or_gb {
                    return None;
                }
                let q = obj.table_name().to_ascii_lowercase();
                let (i, r) = rels
                    .iter()
                    .enumerate()
                    .find(|(_, r)| r.alias_lower == q || r.table_meta.table_name.eq_ignore_ascii_case(&q))?;
                for c in &r.table_meta.columns {
                    if c.is_computed {
                        continue;
                    }
                    let col_low = c.name.to_ascii_lowercase();
                    referenced_cols[i].insert(col_low.clone());
                    let expr = Expr::CompoundIdent(vec![r.alias_lower.clone(), col_low]);
                    items.push((
                        expr,
                        ColumnMeta::new(c.name.clone(), c.sql_type.clone(), c.nullable, c.is_identity),
                    ));
                }
            }
            SelectItem::Expr { expr, alias } => {
                let can_expr = resolve_and_canonicalize_expr(expr, rels, referenced_cols)?;
                let (ty, nullable) = infer_expr_type(&can_expr, rels);
                let out_name = alias.clone().unwrap_or_else(|| match expr {
                    Expr::Ident(c) => c.clone(),
                    Expr::CompoundIdent(p) => p.last().cloned().unwrap_or_default(),
                    _ => String::new(),
                });
                let eval_expr = if has_agg_or_gb {
                    rewrite_expr_with_aggs(&can_expr, rels, group_by_exprs, aggs)
                } else {
                    can_expr
                };
                items.push((eval_expr, ColumnMeta::new(out_name, ty, nullable, false)));
            }
        }
    }
    Some(items)
}

fn build_plan_internal(
    sel: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
    cfg: &PlannerConfig,
) -> Option<(PhysicalPlan, Vec<RelScanSpec>)> {
    if !sel.ctes.is_empty() || sel.for_json.is_some() || sel.for_xml.is_some() {
        return None;
    }
    let SetExpr::Query(q) = &sel.body else {
        return None;
    };
    if q.into.is_some()
        || q.group_by_sets.is_some()
        || !q.window_defs.is_empty()
        || q.from.is_empty()
    {
        return None;
    }
    if let Some(top) = &q.top
        && (top.percent || top.with_ties)
    {
        return None;
    }

    // Verify all expressions are supported before scanning catalog/stats
    for item in &q.projection {
        if let SelectItem::Expr { expr, .. } = item
            && !expr_is_supported(expr)
        {
            return None;
        }
    }
    if let Some(w) = &q.where_clause
        && !expr_is_supported(w)
    {
        return None;
    }
    for gb in &q.group_by {
        if !expr_is_supported(gb) {
            return None;
        }
    }
    if let Some(h) = &q.having
        && !expr_is_supported(h)
    {
        return None;
    }
    for ob in &sel.order_by {
        if !expr_is_supported(&ob.expr) {
            return None;
        }
    }
    for tref in &q.from {
        for j in &tref.joins {
            if matches!(j.join_type, JoinType::CrossApply | JoinType::OuterApply) {
                return None;
            }
            if let Some(on) = &j.on
                && !expr_is_supported(on)
            {
                return None;
            }
        }
    }

    let has_joins = q.from.len() > 1 || q.from.iter().any(|t| !t.joins.is_empty());
    let has_derived = q.from.iter().any(|t| {
        matches!(t.factor, TableFactor::Derived { .. })
            || t.joins.iter().any(|j| matches!(j.right, TableFactor::Derived { .. }))
    });
    let has_agg = !q.group_by.is_empty()
        || q.having.is_some()
        || q.projection.iter().any(|item| match item {
            SelectItem::Expr { expr, .. } => expr_contains_agg(expr),
            _ => false,
        });

    // O(1) OLTP fast-path guard: simple single-table non-agg queries bypass planner cleanly!
    if !cfg.force_for_showplan
        && sel.query_hints.join_hint.is_none()
        && !has_joins
        && !has_derived
        && !has_agg
    {
        return None;
    }

    // Extract base relations and join sequence
    let mut rels: Vec<RelScanSpec> = Vec::new();
    let mut derived_wheres: Vec<(usize, Expr)> = Vec::new();
    let mut raw_joins: Vec<RawJoinSpec> = Vec::new();
    let mut used_aliases = HashSet::new();

    for (tref_i, tref) in q.from.iter().enumerate() {
        let ext = extract_rel_from_factor(&tref.factor, conn, vars)?;
        let mut alias_low = ext.alias.to_ascii_lowercase();
        if !used_aliases.insert(alias_low.clone()) {
            alias_low = format!("{alias_low}__{}", rels.len());
        }
        let rel_idx = rels.len();
        if let Some(dw) = ext.derived_where {
            derived_wheres.push((rel_idx, dw));
        }
        let stats = load_or_estimate_table_stats(conn, &ext.table_meta).ok()?;
        let mut indexes = load_table_indexes(conn, ext.table_meta.object_id).unwrap_or_default();
        if !indexes.iter().any(|ix| ix.is_primary_key) {
            let pk_cols: Vec<String> = ext
                .table_meta
                .columns
                .iter()
                .filter(|c| c.is_primary_key)
                .map(|c| c.name.clone())
                .collect();
            if !pk_cols.is_empty() {
                indexes.push(IndexMeta {
                    object_id: ext.table_meta.object_id,
                    index_id: 1,
                    name: format!("PK_{}", ext.table_meta.table_name),
                    is_unique: true,
                    is_primary_key: true,
                    columns: pk_cols,
                });
            }
        }
        rels.push(RelScanSpec {
            rel_idx,
            display_name: format!("{}.{}", ext.table_meta.schema_name, ext.table_meta.table_name),
            table_meta: ext.table_meta,
            alias: ext.alias,
            alias_lower: alias_low,
            stats,
            indexes,
            needed_cols: Vec::new(),
            col_alias_map: ext.col_alias_map,
            base_filters: Vec::new(),
            selectivity: 1.0,
        });

        if tref_i > 0 {
            raw_joins.push((rel_idx - 1, rel_idx, JoinOp::Cross, None, None));
        }

        let mut left_head = rel_idx;
        for j in &tref.joins {
            let ext_r = extract_rel_from_factor(&j.right, conn, vars)?;
            let mut r_alias_low = ext_r.alias.to_ascii_lowercase();
            if !used_aliases.insert(r_alias_low.clone()) {
                r_alias_low = format!("{r_alias_low}__{}", rels.len());
            }
            let r_idx = rels.len();
            if let Some(dw) = ext_r.derived_where {
                derived_wheres.push((r_idx, dw));
            }
            let r_stats = load_or_estimate_table_stats(conn, &ext_r.table_meta).ok()?;
            let mut r_indexes = load_table_indexes(conn, ext_r.table_meta.object_id).unwrap_or_default();
            if !r_indexes.iter().any(|ix| ix.is_primary_key) {
                let pk_cols: Vec<String> = ext_r
                    .table_meta
                    .columns
                    .iter()
                    .filter(|c| c.is_primary_key)
                    .map(|c| c.name.clone())
                    .collect();
                if !pk_cols.is_empty() {
                    r_indexes.push(IndexMeta {
                        object_id: ext_r.table_meta.object_id,
                        index_id: 1,
                        name: format!("PK_{}", ext_r.table_meta.table_name),
                        is_unique: true,
                        is_primary_key: true,
                        columns: pk_cols,
                    });
                }
            }
            rels.push(RelScanSpec {
                rel_idx: r_idx,
                display_name: format!(
                    "{}.{}",
                    ext_r.table_meta.schema_name, ext_r.table_meta.table_name
                ),
                table_meta: ext_r.table_meta,
                alias: ext_r.alias,
                alias_lower: r_alias_low,
                stats: r_stats,
                indexes: r_indexes,
                needed_cols: Vec::new(),
                col_alias_map: ext_r.col_alias_map,
                base_filters: Vec::new(),
                selectivity: 1.0,
            });
            let jop = match j.join_type {
                JoinType::Inner => JoinOp::Inner,
                JoinType::Left => JoinOp::Left,
                JoinType::Right => JoinOp::Right,
                JoinType::Full => JoinOp::Full,
                JoinType::Cross => JoinOp::Cross,
                JoinType::CrossApply | JoinType::OuterApply => return None,
            };
            raw_joins.push((left_head, r_idx, jop, j.hint, j.on.clone()));
            left_head = r_idx;
        }
    }

    // Threshold check for single-table aggregates without joins/hints/showplan
    if !cfg.force_for_showplan
        && sel.query_hints.join_hint.is_none()
        && rels.len() == 1
        && has_agg
    {
        let est_n = rels[0].stats.row_count as f64;
        let min_rows = if cfg.maxdop > 1 { 512.0 } else { PARALLEL_SCAN_MIN_ROWS };
        if est_n < min_rows {
            return None;
        }
    }

    let mut referenced_cols: Vec<HashSet<String>> = vec![HashSet::new(); rels.len()];

    // Rebind derived inner WHERE clauses onto rel.base_filters
    for (rel_idx, dw) in derived_wheres {
        let can = resolve_and_canonicalize_expr(&dw, &rels[rel_idx..=rel_idx], &mut referenced_cols[rel_idx..=rel_idx])
            .or_else(|| resolve_and_canonicalize_expr(&dw, &rels, &mut referenced_cols))?;
        split_conjuncts(&can, &mut rels[rel_idx].base_filters);
    }

    // Resolve projection, group_by, having, order_by, where, and join predicates
    let mut group_by_can = Vec::with_capacity(q.group_by.len());
    let mut group_by_metas = Vec::with_capacity(q.group_by.len());
    for (gi, gb) in q.group_by.iter().enumerate() {
        let can = resolve_and_canonicalize_expr(gb, &rels, &mut referenced_cols)?;
        let (ty, nullable) = infer_expr_type(&can, &rels);
        let meta = match &can {
            Expr::CompoundIdent(parts) if parts.len() == 2 => RowColMeta {
                rel_idx: rels
                    .iter()
                    .position(|r| r.alias_lower == parts[0])
                    .unwrap_or(usize::MAX),
                alias_lower: parts[0].clone(),
                col_name: parts[1].clone(),
                col_lower: parts[1].clone(),
                sql_type: ty,
                nullable,
                ci_as: true,
            },
            _ => RowColMeta {
                rel_idx: usize::MAX,
                alias_lower: String::new(),
                col_name: format!("__gb_{gi}"),
                col_lower: format!("__gb_{gi}"),
                sql_type: ty,
                nullable,
                ci_as: true,
            },
        };
        group_by_can.push(can);
        group_by_metas.push(meta);
    }

    let mut aggs: Vec<AggSpec> = Vec::new();
    let project_items = expand_select_items(
        &q.projection,
        &rels,
        has_agg,
        &group_by_can,
        &mut aggs,
        &mut referenced_cols,
    )?;

    let having_can = match &q.having {
        Some(h) => {
            let c = resolve_and_canonicalize_expr(h, &rels, &mut referenced_cols)?;
            Some(rewrite_expr_with_aggs(&c, &rels, &group_by_can, &mut aggs))
        }
        None => None,
    };

    // Map projection aliases for ORDER BY resolution
    let proj_alias_map: HashMap<String, Expr> = q
        .projection
        .iter()
        .zip(project_items.iter())
        .filter_map(|(raw, (eval_e, cm))| {
            if let SelectItem::Expr {
                alias: Some(a),
                ..
            } = raw
            {
                Some((a.to_ascii_lowercase(), eval_e.clone()))
            } else if !cm.name.is_empty() {
                Some((cm.name.to_ascii_lowercase(), eval_e.clone()))
            } else {
                None
            }
        })
        .collect();

    let mut order_by_can = Vec::with_capacity(sel.order_by.len());
    for ob in &sel.order_by {
        let resolved = if let Expr::Int(s) = &ob.expr
            && let Ok(ord) = s.parse::<usize>()
            && ord >= 1
            && ord <= project_items.len()
        {
            project_items[ord - 1].0.clone()
        } else if let Expr::Ident(name) = &ob.expr
            && let Some(mapped) = proj_alias_map.get(&name.to_ascii_lowercase())
        {
            mapped.clone()
        } else {
            let c = resolve_and_canonicalize_expr(&ob.expr, &rels, &mut referenced_cols)?;
            if has_agg {
                rewrite_expr_with_aggs(&c, &rels, &group_by_can, &mut aggs)
            } else {
                c
            }
        };
        order_by_can.push(OrderByExpr {
            expr: resolved,
            asc: ob.asc,
        });
    }

    // Ensure every aggregate input column is marked referenced!
    for agg in &aggs {
        match &agg.kind {
            AggFuncKind::CountExpr(e)
            | AggFuncKind::CountDistinct(e)
            | AggFuncKind::Sum(e)
            | AggFuncKind::Avg(e)
            | AggFuncKind::Min(e)
            | AggFuncKind::Max(e) => {
                let mut tmp = HashSet::new();
                collect_expr_rel_indices(e, &rels, &mut tmp);
            }
            AggFuncKind::CountStar => {}
        }
    }

    // Collect WHERE conjuncts & build EquivalenceSet
    let mut equiv = EquivalenceSet::new();
    let mut residual_where_multi: Vec<Expr> = Vec::new();
    let all_inner = raw_joins
        .iter()
        .all(|(_, _, op, _, _)| matches!(op, JoinOp::Inner | JoinOp::Cross));

    let mut nullable_rels: HashSet<usize> = HashSet::new();
    for (_, r_idx, jop, _, _) in &raw_joins {
        match jop {
            JoinOp::Left => {
                nullable_rels.insert(*r_idx);
            }
            JoinOp::Right => {
                for li in 0..*r_idx {
                    nullable_rels.insert(li);
                }
            }
            JoinOp::Full => {
                for li in 0..=*r_idx {
                    nullable_rels.insert(li);
                }
            }
            JoinOp::Inner | JoinOp::Cross => {}
        }
    }

    if let Some(w) = &q.where_clause {
        let w_can = resolve_and_canonicalize_expr(w, &rels, &mut referenced_cols)?;
        let mut conj = Vec::new();
        split_conjuncts(&w_can, &mut conj);
        for c in conj {
            let mut touched = HashSet::new();
            collect_expr_rel_indices(&c, &rels, &mut touched);
            if touched.len() == 1 {
                let r_idx = *touched.iter().next().unwrap();
                if nullable_rels.contains(&r_idx) {
                    residual_where_multi.push(c);
                    continue;
                }
                if let Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left,
                    right,
                } = &c
                {
                    if let (Some((_, col)), true) = (extract_col_ref(left), is_const_literal(right)) {
                        equiv.add_const_equality(
                            EquivMember {
                                rel_idx: r_idx,
                                rel_alias: rels[r_idx].alias_lower.clone(),
                                col_name: col.to_ascii_lowercase(),
                            },
                            right.as_ref().clone(),
                        );
                    } else if let (true, Some((_, col))) =
                        (is_const_literal(left), extract_col_ref(right))
                    {
                        equiv.add_const_equality(
                            EquivMember {
                                rel_idx: r_idx,
                                rel_alias: rels[r_idx].alias_lower.clone(),
                                col_name: col.to_ascii_lowercase(),
                            },
                            left.as_ref().clone(),
                        );
                    }
                }
                rels[r_idx].base_filters.push(c);
            } else if touched.len() == 2
                && all_inner
                && let Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left,
                    right,
                } = &c
                && let (Some((Some(la), lc)), Some((Some(ra), rc))) =
                    (extract_col_ref(left), extract_col_ref(right))
                && let (Some(ri), Some(rj)) = (
                    rels.iter().position(|r| r.alias_lower == la.to_ascii_lowercase()),
                    rels.iter().position(|r| r.alias_lower == ra.to_ascii_lowercase()),
                )
            {
                equiv.add_equality(
                    EquivMember {
                        rel_idx: ri,
                        rel_alias: rels[ri].alias_lower.clone(),
                        col_name: lc.to_ascii_lowercase(),
                    },
                    EquivMember {
                        rel_idx: rj,
                        rel_alias: rels[rj].alias_lower.clone(),
                        col_name: rc.to_ascii_lowercase(),
                    },
                );
                residual_where_multi.push(c);
            } else {
                residual_where_multi.push(c);
            }
        }
    }

    // Resolve JOIN ON conditions & fold INNER join equalities into EquivalenceSet
    let mut join_edges: Vec<JoinEdge> = Vec::with_capacity(raw_joins.len());
    let mut all_inner_eq_pairs: Vec<(usize, String, usize, String)> = Vec::new();
    let mut all_inner_extra_preds: Vec<Expr> = Vec::new();

    for (j_pos, (_, r_idx, jop, jhint, on_opt)) in raw_joins.iter().enumerate() {
        let mut eq_keys = Vec::new();
        let mut extra_preds = Vec::new();
        if let Some(on) = on_opt {
            let on_can = resolve_and_canonicalize_expr(on, &rels, &mut referenced_cols)?;
            let mut conj = Vec::new();
            split_conjuncts(&on_can, &mut conj);
            for c in conj {
                if let Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left,
                    right,
                } = &c
                    && let (Some((Some(la), lc)), Some((Some(ra), rc))) =
                        (extract_col_ref(left), extract_col_ref(right))
                    && let (Some(ri), Some(rj)) = (
                        rels.iter().position(|r| r.alias_lower == la.to_ascii_lowercase()),
                        rels.iter().position(|r| r.alias_lower == ra.to_ascii_lowercase()),
                    )
                    && ri != rj
                {
                    let pair = (ri, lc.to_ascii_lowercase(), rj, rc.to_ascii_lowercase());
                    eq_keys.push(pair.clone());
                    if matches!(jop, JoinOp::Inner) {
                        equiv.add_equality(
                            EquivMember {
                                rel_idx: ri,
                                rel_alias: rels[ri].alias_lower.clone(),
                                col_name: pair.1.clone(),
                            },
                            EquivMember {
                                rel_idx: rj,
                                rel_alias: rels[rj].alias_lower.clone(),
                                col_name: pair.3.clone(),
                            },
                        );
                        all_inner_eq_pairs.push(pair);
                    }
                } else {
                    if matches!(jop, JoinOp::Inner | JoinOp::Cross) {
                        let mut touched = HashSet::new();
                        collect_expr_rel_indices(&c, &rels, &mut touched);
                        if touched.len() == 1 {
                            let idx = *touched.iter().next().unwrap();
                            rels[idx].base_filters.push(c);
                        } else {
                            all_inner_extra_preds.push(c);
                        }
                    } else {
                        extra_preds.push(c);
                    }
                }
            }
        }
        let _ = j_pos;
        join_edges.push(JoinEdge {
            right_rel: *r_idx,
            join_op: *jop,
            hint: *jhint,
            eq_keys,
            extra_preds,
        });
    }

    // Propagate EquivalenceSet inferred constants + transitive join edges
    if all_inner {
        for (rel_idx, pred) in equiv.implied_const_filters() {
            if !rels[rel_idx].base_filters.contains(&pred) {
                if let Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left,
                    ..
                } = &pred
                    && let Some((_, col)) = extract_col_ref(left)
                {
                    referenced_cols[rel_idx].insert(col.to_ascii_lowercase());
                }
                rels[rel_idx].base_filters.push(pred);
            }
        }
        for (a, b) in equiv.implied_join_pairs() {
            let pair = (a.rel_idx, a.col_name, b.rel_idx, b.col_name);
            let rev = (pair.2, pair.3.clone(), pair.0, pair.1.clone());
            if !all_inner_eq_pairs.contains(&pair) && !all_inner_eq_pairs.contains(&rev) {
                all_inner_eq_pairs.push(pair);
            }
        }
        // Check if multi-rel WHERE clauses gave us join equalities (comma join / WHERE join)
        let mut remaining_multi = Vec::new();
        for c in residual_where_multi {
            if let Expr::BinaryOp {
                op: BinaryOp::Eq,
                left,
                right,
            } = &c
                && let (Some((Some(la), lc)), Some((Some(ra), rc))) =
                    (extract_col_ref(left), extract_col_ref(right))
                && let (Some(ri), Some(rj)) = (
                    rels.iter().position(|r| r.alias_lower == la.to_ascii_lowercase()),
                    rels.iter().position(|r| r.alias_lower == ra.to_ascii_lowercase()),
                )
                && ri != rj
            {
                let pair = (ri, lc.to_ascii_lowercase(), rj, rc.to_ascii_lowercase());
                let rev = (pair.2, pair.3.clone(), pair.0, pair.1.clone());
                if !all_inner_eq_pairs.contains(&pair) && !all_inner_eq_pairs.contains(&rev) {
                    all_inner_eq_pairs.push(pair);
                }
            } else {
                remaining_multi.push(c);
            }
        }
        residual_where_multi = remaining_multi;
    }

    // Finalize projection pruning (`needed_cols`) and single-table selectivity on every RelScanSpec
    for (i, r) in rels.iter_mut().enumerate() {
        if referenced_cols[i].is_empty() {
            // E.g. SELECT COUNT(*) FROM t — read smallest non-computed column (or PK) so row count is preserved
            if let Some(first_col) = r
                .table_meta
                .columns
                .iter()
                .find(|c| c.is_primary_key && !c.is_computed)
                .or_else(|| r.table_meta.columns.iter().find(|c| !c.is_computed))
            {
                referenced_cols[i].insert(first_col.name.to_ascii_lowercase());
            }
        }
        let mut needed = Vec::new();
        for c in &r.table_meta.columns {
            if referenced_cols[i].contains(&c.name.to_ascii_lowercase()) {
                needed.push((c.name.clone(), c.sql_type.clone(), c.nullable, col_is_ci_as(c)));
            }
        }
        r.needed_cols = needed;

        let mut alias_set = HashSet::new();
        alias_set.insert(r.alias_lower.clone());
        let mut sel_acc = 1.0;
        for f in &r.base_filters {
            sel_acc *= estimate_predicate_selectivity(f, &alias_set, &r.stats, vars);
        }
        r.selectivity = sel_acc.clamp(1e-6, 1.0);
    }

    // Build single-relation access paths
    let n = rels.len();
    let mut base_paths: Vec<Vec<PhysicalPlan>> = Vec::with_capacity(n);
    for r in &rels {
        base_paths.push(build_single_rel_paths(r, vars, cfg));
    }

    // Join Search (PostgreSQL standard_join_search DP when all_inner && !force_order && n <= 10)
    let root_paths: Vec<PhysicalPlan> = if n == 1 {
        base_paths.remove(0)
    } else if all_inner && !sel.query_hints.force_order && n <= 10 {
        let mut dp: HashMap<usize, Vec<PhysicalPlan>> = HashMap::new();
        for (i, p) in base_paths.into_iter().enumerate() {
            dp.insert(1usize << i, p);
        }
        let global_hint = sel
            .query_hints
            .join_hint
            .or_else(|| join_edges.iter().find_map(|e| e.hint));

        for level in 2..=n {
            // Enumerate all bitmasks of popcount == level
            for mask in 1usize..(1usize << n) {
                if mask.count_ones() as usize != level {
                    continue;
                }
                let mut subset_paths: Vec<PhysicalPlan> = Vec::new();
                // Two-pass over submasks: first prefer splits that have join predicates,
                // fallback to cross splits only if no connected join split exists!
                let mut connected_found = false;
                let mut sub = (mask - 1) & mask;
                let mut splits = Vec::new();
                while sub > 0 {
                    let other = mask ^ sub;
                    if other > 0 {
                        let (eq_exprs, eq_pairs) =
                            mask_eq_keys(sub, other, &all_inner_eq_pairs, &rels);
                        if !eq_pairs.is_empty() {
                            connected_found = true;
                        }
                        splits.push((sub, other, eq_exprs, eq_pairs));
                    }
                    sub = (sub - 1) & mask;
                }

                for (lm, rm, eq_exprs, eq_pairs) in splits {
                    if connected_found && eq_pairs.is_empty() {
                        continue;
                    }
                    let Some(l_list) = dp.get(&lm) else {
                        continue;
                    };
                    let Some(r_list) = dp.get(&rm) else {
                        continue;
                    };
                    let jop = if eq_pairs.is_empty() {
                        JoinOp::Cross
                    } else {
                        JoinOp::Inner
                    };
                    for lp in l_list {
                        for rp in r_list {
                            let est_rows = estimate_join_pair_rows(
                                lp.est_rows(),
                                rp.est_rows(),
                                jop,
                                &eq_pairs,
                                &rels,
                            );
                            for cand in generate_join_candidates(
                                lp,
                                rp,
                                jop,
                                global_hint,
                                &eq_exprs,
                                &eq_pairs,
                                &[],
                                est_rows,
                                &rels,
                                cfg,
                            ) {
                                add_path(&mut subset_paths, cand);
                            }
                        }
                    }
                }
                if !subset_paths.is_empty() {
                    dp.insert(mask, subset_paths);
                }
            }
        }
        dp.remove(&((1usize << n) - 1))?
    } else {
        // Left-deep ordered plan preserving FORCE ORDER, outer joins, or n > 10
        let mut current = base_paths[0].clone();
        let mut cur_mask = 1usize;
        for edge in &join_edges {
            let r_mask = 1usize << edge.right_rel;
            let r_list = &base_paths[edge.right_rel];
            let (eq_exprs, eq_pairs) = if matches!(edge.join_op, JoinOp::Inner) {
                mask_eq_keys(cur_mask, r_mask, &all_inner_eq_pairs, &rels)
            } else {
                let exprs = edge
                    .eq_keys
                    .iter()
                    .map(|(ra, ca, rb, cb)| {
                        (
                            Expr::CompoundIdent(vec![rels[*ra].alias_lower.clone(), ca.clone()]),
                            Expr::CompoundIdent(vec![rels[*rb].alias_lower.clone(), cb.clone()]),
                        )
                    })
                    .collect();
                (exprs, edge.eq_keys.clone())
            };
            let eff_hint = edge.hint.or(sel.query_hints.join_hint);
            let mut next_paths = Vec::new();
            for lp in &current {
                for rp in r_list {
                    let est_rows = estimate_join_pair_rows(
                        lp.est_rows(),
                        rp.est_rows(),
                        edge.join_op,
                        &eq_pairs,
                        &rels,
                    );
                    for cand in generate_join_candidates(
                        lp,
                        rp,
                        edge.join_op,
                        eff_hint,
                        &eq_exprs,
                        &eq_pairs,
                        &edge.extra_preds,
                        est_rows,
                        &rels,
                        cfg,
                    ) {
                        add_path(&mut next_paths, cand);
                    }
                }
            }
            cur_mask |= r_mask;
            current = next_paths;
        }
        current
    };

    // Determine desired ORDER BY pathkeys for sort elision
    let desired_pk: Vec<PathKey> = order_by_can
        .iter()
        .filter_map(|ob| match &ob.expr {
            Expr::CompoundIdent(parts) if parts.len() == 2 => rels
                .iter()
                .position(|r| r.alias_lower == parts[0])
                .map(|ri| (ri, parts[1].clone(), ob.asc)),
            _ => None,
        })
        .collect();
    let can_elide_with_pk =
        !has_agg && !q.distinct && desired_pk.len() == order_by_can.len() && !desired_pk.is_empty();

    // Pick best root plan accounting for final Sort cost if pathkeys don't satisfy ORDER BY
    let mut best_plan = root_paths
        .into_iter()
        .min_by(|a, b| {
            let ca = a.cost().total
                + if can_elide_with_pk && !pathkeys_satisfy(a.pathkeys(), &desired_pk) {
                    let r = a.est_rows().max(1.0);
                    r * r.log2().max(1.0) * CPU_OPERATOR_COST * 2.0
                } else {
                    0.0
                };
            let cb = b.cost().total
                + if can_elide_with_pk && !pathkeys_satisfy(b.pathkeys(), &desired_pk) {
                    let r = b.est_rows().max(1.0);
                    r * r.log2().max(1.0) * CPU_OPERATOR_COST * 2.0
                } else {
                    0.0
                };
            ca.total_cmp(&cb)
        })?;

    // Apply any residual cross-table filters (outside ON/equijoin)
    let mut all_residual = residual_where_multi;
    all_residual.extend(all_inner_extra_preds);
    if !all_residual.is_empty()
        && let Some(pred) = combine_conjuncts(all_residual)
    {
        let est = (best_plan.est_rows() * 0.25).max(1.0);
        let c = best_plan.cost();
        best_plan = PhysicalPlan::Filter {
            child: Box::new(best_plan),
            pred,
            est_rows: est,
            cost: Cost {
                startup: c.startup,
                total: c.total + c.rows * CPU_OPERATOR_COST,
                rows: est,
            },
        };
    }

    // Aggregate stage (2-phase ParallelHashAggregate when rows >= threshold)
    if has_agg {
        let mut gb_pairs: Vec<(Expr, RowColMeta)> =
            group_by_can.into_iter().zip(group_by_metas).collect();
        // Also deduplicate group_by_metas if identical
        let _ = &mut gb_pairs;
        let in_rows = best_plan.est_rows().max(1.0);
        let est_groups = if gb_pairs.is_empty() {
            1.0
        } else {
            (in_rows * 0.1).clamp(1.0, in_rows)
        };
        let workers = cfg.effective_workers();
        let agg_workers = if workers > 1 && in_rows >= 2048.0 && cfg.maxdop != 1 {
            workers
        } else {
            1
        };
        let c = best_plan.cost();
        let startup = c.total + in_rows * CPU_OPERATOR_COST * 2.0 / (agg_workers as f64);
        best_plan = PhysicalPlan::ParallelHashAggregate {
            child: Box::new(best_plan),
            group_by: gb_pairs,
            aggs,
            having: having_can,
            workers: agg_workers,
            est_rows: est_groups,
            cost: Cost {
                startup,
                total: startup + est_groups * CPU_TUPLE_COST,
                rows: est_groups,
            },
        };
    }

    // Parse TOP / OFFSET / FETCH limits
    let top_limit = q
        .top
        .as_ref()
        .and_then(|t| eval_const_usize(&t.expr, vars));
    let offset_val = sel
        .offset
        .as_ref()
        .and_then(|o| eval_const_usize(o, vars))
        .unwrap_or(0);
    let fetch_val = sel.fetch.as_ref().and_then(|f| eval_const_usize(f, vars));
    if (q.top.is_some() && top_limit.is_none())
        || (sel.offset.is_some() && eval_const_usize(sel.offset.as_ref().unwrap(), vars).is_none())
        || (sel.fetch.is_some() && fetch_val.is_none())
    {
        return None;
    }
    let eff_limit = fetch_val.or(top_limit);

    // Distinct before/after Project
    if q.distinct {
        let c = best_plan.cost();
        let proj_est = best_plan.est_rows();
        best_plan = PhysicalPlan::Project {
            child: Box::new(best_plan),
            items: project_items.clone(),
            est_rows: proj_est,
            cost: Cost {
                startup: c.startup,
                total: c.total + proj_est * CPU_OPERATOR_COST,
                rows: proj_est,
            },
        };
        let d_est = (proj_est * 0.5).max(1.0);
        let c2 = best_plan.cost();
        best_plan = PhysicalPlan::Distinct {
            child: Box::new(best_plan),
            est_rows: d_est,
            cost: Cost {
                startup: c2.total,
                total: c2.total + proj_est * CPU_OPERATOR_COST,
                rows: d_est,
            },
        };
        if !order_by_can.is_empty() {
            let ob_after: Vec<OrderByExpr> = order_by_can
                .into_iter()
                .map(|ob| {
                    if let Some((_, cm)) = project_items.iter().find(|(e, _)| *e == ob.expr)
                        && !cm.name.is_empty()
                    {
                        OrderByExpr {
                            expr: Expr::Ident(cm.name.clone()),
                            asc: ob.asc,
                        }
                    } else {
                        OrderByExpr {
                            expr: ob.expr,
                            asc: ob.asc,
                        }
                    }
                })
                .collect();
            let c3 = best_plan.cost();
            if let Some(lim) = eff_limit {
                let out_rows = (lim as f64).min(d_est);
                best_plan = PhysicalPlan::TopNHeapSort {
                    child: Box::new(best_plan),
                    order_by: ob_after,
                    limit: lim,
                    offset: offset_val,
                    est_rows: out_rows,
                    cost: Cost {
                        startup: c3.total + d_est * ((lim + offset_val).max(2) as f64).log2() * CPU_OPERATOR_COST,
                        total: c3.total + d_est * ((lim + offset_val).max(2) as f64).log2() * CPU_OPERATOR_COST,
                        rows: out_rows,
                    },
                };
            } else {
                best_plan = PhysicalPlan::Sort {
                    child: Box::new(best_plan),
                    order_by: ob_after,
                    est_rows: d_est,
                    cost: Cost {
                        startup: c3.total + d_est * d_est.log2().max(1.0) * CPU_OPERATOR_COST * 2.0,
                        total: c3.total + d_est * d_est.log2().max(1.0) * CPU_OPERATOR_COST * 2.0,
                        rows: d_est,
                    },
                };
            }
        } else if eff_limit.is_some() || offset_val > 0 {
            let c3 = best_plan.cost();
            let out_rows = eff_limit.map(|l| (l as f64).min(d_est)).unwrap_or(d_est);
            best_plan = PhysicalPlan::Limit {
                child: Box::new(best_plan),
                limit: eff_limit,
                offset: offset_val,
                est_rows: out_rows,
                cost: c3,
            };
        }
    } else {
        // Non-distinct: Sort / TopNHeapSort (or elide!) before Project so ORDER BY can reference any table column
        let sort_already_satisfied = can_elide_with_pk && pathkeys_satisfy(best_plan.pathkeys(), &desired_pk);
        if !order_by_can.is_empty() && !sort_already_satisfied {
            let c = best_plan.cost();
            let r = best_plan.est_rows().max(1.0);
            if let Some(lim) = eff_limit {
                let k = (lim + offset_val).max(2) as f64;
                let out_rows = (lim as f64).min(r);
                let sort_c = r * k.log2() * CPU_OPERATOR_COST;
                best_plan = PhysicalPlan::TopNHeapSort {
                    child: Box::new(best_plan),
                    order_by: order_by_can,
                    limit: lim,
                    offset: offset_val,
                    est_rows: out_rows,
                    cost: Cost {
                        startup: c.total + sort_c,
                        total: c.total + sort_c + out_rows * CPU_TUPLE_COST,
                        rows: out_rows,
                    },
                };
            } else {
                let sort_c = r * r.log2().max(1.0) * CPU_OPERATOR_COST * 2.0;
                best_plan = PhysicalPlan::Sort {
                    child: Box::new(best_plan),
                    order_by: order_by_can,
                    est_rows: r,
                    cost: Cost {
                        startup: c.total + sort_c,
                        total: c.total + sort_c + r * CPU_TUPLE_COST,
                        rows: r,
                    },
                };
            }
        } else if eff_limit.is_some() || offset_val > 0 {
            let c = best_plan.cost();
            let prev_rows = best_plan.est_rows().max(1.0);
            let out_rows = eff_limit
                .map(|l| (l as f64).min(best_plan.est_rows()))
                .unwrap_or(best_plan.est_rows());
            best_plan = PhysicalPlan::Limit {
                child: Box::new(best_plan),
                limit: eff_limit,
                offset: offset_val,
                est_rows: out_rows,
                cost: Cost {
                    startup: c.startup,
                    total: c.startup + (c.total - c.startup) * (out_rows / prev_rows).min(1.0),
                    rows: out_rows,
                },
            };
        }

        let c = best_plan.cost();
        let proj_est = best_plan.est_rows();
        best_plan = PhysicalPlan::Project {
            child: Box::new(best_plan),
            items: project_items.clone(),
            est_rows: proj_est,
            cost: Cost {
                startup: c.startup,
                total: c.total + proj_est * CPU_OPERATOR_COST,
                rows: proj_est,
            },
        };
    }

    let _ = sqlite_ident;
    Some((best_plan, rels))
}

pub fn explain_select_plan(
    sel: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
    mut cfg: PlannerConfig,
) -> Option<PhysicalPlan> {
    cfg.force_for_showplan = true;
    let rw = rewrite_select(sel);
    let eff = rw.as_ref().unwrap_or(sel);
    build_plan_internal(eff, conn, vars, &cfg).map(|(p, _)| p)
}

pub fn try_plan_and_execute(
    sel: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
    cfg: PlannerConfig,
) -> Result<Option<pockettsql_types::ResultSet>, SqlError> {
    let rw = rewrite_select(sel);
    let eff = rw.as_ref().unwrap_or(sel);
    let Some((plan, _rels)) = build_plan_internal(eff, conn, vars, &cfg) else {
        return Ok(None);
    };
    let rs = execute_plan(&plan, conn, vars, &cfg)?;
    Ok(Some(rs))
}

fn format_node_text(plan: &PhysicalPlan, depth: usize, out: &mut Vec<String>) {
    let indent = "  ".repeat(depth);
    let prefix = if depth == 0 { "  |--" } else { &format!("{indent}|--") };
    match plan {
        PhysicalPlan::SeqScan {
            rel,
            est_rows,
            cost,
            pathkeys,
        } => {
            let ord = if pathkeys.is_empty() { "" } else { ", ORDERED" };
            out.push(format!(
                "{prefix}Table Scan(OBJECT:({} AS {}){ord}, EstRows={est_rows:.0}, Cost={:.2})",
                rel.display_name, rel.alias, cost.total
            ));
        }
        PhysicalPlan::ParallelSeqScan {
            rel,
            workers,
            est_rows,
            cost,
        } => {
            out.push(format!(
                "{prefix}Parallel Table Scan(OBJECT:({} AS {}), Workers={workers}, EstRows={est_rows:.0}, Cost={:.2})",
                rel.display_name, rel.alias, cost.total
            ));
        }
        PhysicalPlan::IndexSeek {
            rel,
            seek,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Index Seek(OBJECT:({}.[{}]), EstRows={est_rows:.0}, Cost={:.2})",
                rel.display_name, seek.index_name, cost.total
            ));
        }
        PhysicalPlan::Filter {
            child,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Filter(EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::HashJoin {
            left,
            right,
            join_type,
            parallel,
            workers,
            push_minmax,
            est_rows,
            cost,
            ..
        } => {
            let par = if *parallel {
                format!(", Parallel={workers}")
            } else {
                String::new()
            };
            let mm = if *push_minmax { ", MinMaxPushdown" } else { "" };
            out.push(format!(
                "{prefix}Hash Match({}{par}{mm}, EstRows={est_rows:.0}, Cost={:.2})",
                join_type.as_str(),
                cost.total
            ));
            format_node_text(left, depth + 1, out);
            format_node_text(right, depth + 1, out);
        }
        PhysicalPlan::MergeJoin {
            left,
            right,
            join_type,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Merge Join({}, EstRows={est_rows:.0}, Cost={:.2})",
                join_type.as_str(),
                cost.total
            ));
            format_node_text(left, depth + 1, out);
            format_node_text(right, depth + 1, out);
        }
        PhysicalPlan::NestedLoopJoin {
            left,
            right,
            join_type,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Nested Loops({}, EstRows={est_rows:.0}, Cost={:.2})",
                join_type.as_str(),
                cost.total
            ));
            format_node_text(left, depth + 1, out);
            format_node_text(right, depth + 1, out);
        }
        PhysicalPlan::ParallelHashAggregate {
            child,
            workers,
            est_rows,
            cost,
            ..
        } => {
            let op_name = if *workers > 1 {
                format!("Parallel Hash Match(Aggregate, Workers={workers}")
            } else {
                "Hash Match(Aggregate".to_string()
            };
            out.push(format!(
                "{prefix}{op_name}, EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::Sort {
            child,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Sort(EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::TopNHeapSort {
            child,
            limit,
            offset,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Sort(TOP {limit}, OFFSET {offset}, EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::Limit {
            child,
            limit,
            offset,
            est_rows,
            cost,
        } => {
            out.push(format!(
                "{prefix}Top(LIMIT={:?}, OFFSET={offset}, EstRows={est_rows:.0}, Cost={:.2})",
                limit, cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::Distinct {
            child,
            est_rows,
            cost,
        } => {
            out.push(format!(
                "{prefix}Hash Match(Aggregate, Distinct, EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::Project {
            child,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Compute Scalar(EstRows={est_rows:.0}, Cost={:.2})",
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
    }
}

pub fn format_plan_text(stmt_text: &str, plan: &PhysicalPlan) -> Vec<String> {
    let mut rows = vec![stmt_text.to_string()];
    format_node_text(plan, 0, &mut rows);
    rows
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn format_node_xml(plan: &PhysicalPlan, next_id: &mut usize, out: &mut String) {
    let node_id = *next_id;
    *next_id += 1;
    let cost = plan.cost();
    let (phys_op, log_op, parallel, children): (&str, &str, u8, Vec<&PhysicalPlan>) = match plan {
        PhysicalPlan::SeqScan { .. } => ("Table Scan", "Table Scan", 0, vec![]),
        PhysicalPlan::ParallelSeqScan { .. } => ("Table Scan", "Table Scan", 1, vec![]),
        PhysicalPlan::IndexSeek { .. } => ("Index Seek", "Index Seek", 0, vec![]),
        PhysicalPlan::Filter { child, .. } => ("Filter", "Filter", 0, vec![child]),
        PhysicalPlan::HashJoin {
            left,
            right,
            join_type,
            parallel,
            ..
        } => (
            "Hash Match",
            join_type.as_str(),
            u8::from(*parallel),
            vec![left, right],
        ),
        PhysicalPlan::MergeJoin {
            left,
            right,
            join_type,
            ..
        } => ("Merge Join", join_type.as_str(), 0, vec![left, right]),
        PhysicalPlan::NestedLoopJoin {
            left,
            right,
            join_type,
            ..
        } => ("Nested Loops", join_type.as_str(), 0, vec![left, right]),
        PhysicalPlan::ParallelHashAggregate {
            child, workers, ..
        } => (
            "Hash Match",
            "Aggregate",
            u8::from(*workers > 1),
            vec![child],
        ),
        PhysicalPlan::Sort { child, .. } => ("Sort", "Sort", 0, vec![child]),
        PhysicalPlan::TopNHeapSort { child, .. } => ("Sort", "TopN Sort", 0, vec![child]),
        PhysicalPlan::Limit { child, .. } => ("Top", "Top", 0, vec![child]),
        PhysicalPlan::Distinct { child, .. } => ("Hash Match", "Distinct Sort", 0, vec![child]),
        PhysicalPlan::Project { child, .. } => ("Compute Scalar", "Compute Scalar", 0, vec![child]),
    };

    out.push_str(&format!(
        "<RelOp NodeId=\"{node_id}\" PhysicalOp=\"{phys_op}\" LogicalOp=\"{log_op}\" EstimateRows=\"{:.2}\" Parallel=\"{parallel}\" EstimatedTotalSubtreeCost=\"{:.4}\" TableCardinality=\"{:.2}\"><OutputList/>",
        cost.rows, cost.total, cost.rows
    ));
    if !children.is_empty() {
        out.push_str(&format!("<{}>", phys_op.replace(' ', "")));
        for ch in children {
            format_node_xml(ch, next_id, out);
        }
        out.push_str(&format!("</{}>", phys_op.replace(' ', "")));
    }
    out.push_str("</RelOp>");
}

pub fn format_plan_xml(stmt_text: &str, plan: &PhysicalPlan) -> String {
    let mut ops_xml = String::new();
    let mut next_id = 0usize;
    format_node_xml(plan, &mut next_id, &mut ops_xml);
    let escaped = xml_escape(stmt_text);
    let cost = plan.cost();
    format!(
        "<ShowPlanXML xmlns=\"http://schemas.microsoft.com/sqlserver/2004/07/showplan\" Version=\"1.5\" Build=\"16.0.1000.6\"><BatchSequence><Batch><Statements><StmtSimple StatementText=\"{escaped}\" StatementId=\"1\" StatementCompId=\"1\" StatementType=\"SELECT\" StatementSubTreeCost=\"{:.4}\" StatementEstRows=\"{:.2}\"><QueryPlan CachedPlanSize=\"16\" CompileTime=\"1\" CompileCPU=\"1\">{ops_xml}</QueryPlan></StmtSimple></Statements></Batch></BatchSequence></ShowPlanXML>",
        cost.total, cost.rows
    )
}
