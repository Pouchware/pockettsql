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
use crate::rewrite::{
    combine_conjuncts, rewrite_select, simplify_expr_with_nullability, split_conjuncts,
};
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
const EFFECTIVE_CACHE_SIZE_PAGES: f64 = 16_384.0;

const DEFAULT_WORK_MEM_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct PlannerConfig {
    pub parallel_db_path: Option<PathBuf>,
    pub maxdop: usize,
    pub trancount: i32,
    pub force_for_showplan: bool,
    pub work_mem_bytes: usize,
}

impl Default for PlannerConfig {
    fn default() -> Self {
        Self {
            parallel_db_path: None,
            maxdop: 0,
            trancount: 0,
            force_for_showplan: false,
            work_mem_bytes: DEFAULT_WORK_MEM_BYTES,
        }
    }
}

impl PlannerConfig {
    pub fn effective_work_mem_bytes(&self) -> usize {
        if self.work_mem_bytes == 0 {
            DEFAULT_WORK_MEM_BYTES
        } else {
            self.work_mem_bytes.max(4096)
        }
    }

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
    Semi,
    Anti,
    /// `LEFT JOIN ... WHERE rhs.not_null_col IS NULL`: emits left rows with NULL-padded right slots.
    AntiNullPad,
}

impl JoinOp {
    pub fn as_str(self) -> &'static str {
        match self {
            JoinOp::Inner => "Inner Join",
            JoinOp::Left => "Left Outer Join",
            JoinOp::Right => "Right Outer Join",
            JoinOp::Full => "Full Outer Join",
            JoinOp::Cross => "Cross Join",
            JoinOp::Semi => "Left Semi Join",
            JoinOp::Anti | JoinOp::AntiNullPad => "Left Anti Semi Join",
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggStage {
    Full,
    EagerPartial,
    FinalCombine,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AggFuncKind {
    CountStar,
    CountExpr(Expr),
    CountDistinct(Expr),
    Sum(Expr),
    Avg(Expr),
    CombineAvg { sum_expr: Expr, count_expr: Expr },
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
pub struct MinMaxTarget {
    pub agg_key: String,
    pub col_name: String,
    pub index_name: String,
    pub is_max: bool,
    pub sql_type: SqlType,
    pub eq_preds: Vec<(String, Expr)>,
}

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
    MinMaxIndexAgg {
        rel: RelScanSpec,
        targets: Vec<MinMaxTarget>,
        cost: Cost,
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
        inner_unique: bool,
        parallel: bool,
        workers: usize,
        push_minmax: bool,
        probe_mcv: Vec<crate::key::SqlKey>,
        est_rows: f64,
        cost: Cost,
    },
    MergeJoin {
        left: Box<PhysicalPlan>,
        right: Box<PhysicalPlan>,
        join_type: JoinOp,
        eq_keys: Vec<(Expr, Expr, bool)>,
        extra_preds: Vec<Expr>,
        inner_unique: bool,
        est_rows: f64,
        cost: Cost,
        pathkeys: Vec<PathKey>,
    },
    NestedLoopJoin {
        left: Box<PhysicalPlan>,
        right: Box<PhysicalPlan>,
        join_type: JoinOp,
        extra_preds: Vec<Expr>,
        inner_unique: bool,
        est_rows: f64,
        cost: Cost,
    },
    Memoize {
        child: Box<PhysicalPlan>,
        cache_keys: Vec<Expr>,
        inner_keys: Vec<String>,
        max_entries: usize,
        est_hit_ratio: f64,
        est_rows: f64,
        cost: Cost,
    },
    ParallelHashAggregate {
        child: Box<PhysicalPlan>,
        stage: AggStage,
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
    IncrementalSort {
        child: Box<PhysicalPlan>,
        presorted_keys: usize,
        order_by: Vec<OrderByExpr>,
        limit: Option<usize>,
        offset: usize,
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
            | PhysicalPlan::MinMaxIndexAgg { cost, .. }
            | PhysicalPlan::Filter { cost, .. }
            | PhysicalPlan::HashJoin { cost, .. }
            | PhysicalPlan::MergeJoin { cost, .. }
            | PhysicalPlan::NestedLoopJoin { cost, .. }
            | PhysicalPlan::Memoize { cost, .. }
            | PhysicalPlan::ParallelHashAggregate { cost, .. }
            | PhysicalPlan::Sort { cost, .. }
            | PhysicalPlan::IncrementalSort { cost, .. }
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
            | PhysicalPlan::Memoize { est_rows, .. }
            | PhysicalPlan::ParallelHashAggregate { est_rows, .. }
            | PhysicalPlan::Sort { est_rows, .. }
            | PhysicalPlan::IncrementalSort { est_rows, .. }
            | PhysicalPlan::TopNHeapSort { est_rows, .. }
            | PhysicalPlan::Limit { est_rows, .. }
            | PhysicalPlan::Distinct { est_rows, .. }
            | PhysicalPlan::Project { est_rows, .. } => *est_rows,
            PhysicalPlan::MinMaxIndexAgg { .. } => 1.0,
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
            PhysicalPlan::MinMaxIndexAgg { targets, .. } => targets
                .iter()
                .map(|t| RowColMeta {
                    rel_idx: usize::MAX,
                    alias_lower: String::new(),
                    col_name: t.agg_key.clone(),
                    col_lower: t.agg_key.to_ascii_lowercase(),
                    sql_type: t.sql_type.clone(),
                    nullable: true,
                    ci_as: true,
                })
                .collect(),
            PhysicalPlan::Filter { child, .. }
            | PhysicalPlan::Memoize { child, .. }
            | PhysicalPlan::Sort { child, .. }
            | PhysicalPlan::IncrementalSort { child, .. }
            | PhysicalPlan::TopNHeapSort { child, .. }
            | PhysicalPlan::Limit { child, .. }
            | PhysicalPlan::Distinct { child, .. } => child.output_schema(),
            PhysicalPlan::HashJoin {
                left,
                right,
                join_type,
                ..
            }
            | PhysicalPlan::MergeJoin {
                left,
                right,
                join_type,
                ..
            }
            | PhysicalPlan::NestedLoopJoin {
                left,
                right,
                join_type,
                ..
            } => {
                let mut s = left.output_schema();
                if !matches!(join_type, JoinOp::Semi | JoinOp::Anti) {
                    s.extend(right.output_schema());
                }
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

/// Returns the number of leading pathkeys matching `need`.
fn pathkeys_prefix_len(have: &[PathKey], need: &[PathKey]) -> usize {
    have.iter()
        .zip(need.iter())
        .take_while(|(h, n)| h.0 == n.0 && h.1 == n.1 && h.2 == n.2)
        .count()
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
        Expr::Ident(col) | Expr::QuotedIdent(col) => {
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

fn index_pages_fetched(tuples_fetched: f64, pages: f64, total_table_pages: f64) -> f64 {
    let t = pages.max(1.0);
    let total_pages = (total_table_pages + 1.0).max(t);
    let mut b = EFFECTIVE_CACHE_SIZE_PAGES * t / total_pages;
    if b <= 1.0 {
        b = 1.0;
    } else {
        b = b.ceil();
    }
    let fetched = if t <= b {
        ((2.0 * t * tuples_fetched) / (2.0 * t + tuples_fetched)).min(t)
    } else {
        let lim = (2.0 * t * b) / (2.0 * t - b);
        if tuples_fetched <= lim {
            (2.0 * t * tuples_fetched) / (2.0 * t + tuples_fetched)
        } else {
            b + (tuples_fetched - lim) * (t - b) / t
        }
    };
    fetched.ceil().min(t)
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
                            | SqlType::SmallDateTime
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
                let max_io = index_pages_fetched(seek_rows, pages, pages);
                let min_io = (seek_rows / total_rows * pages).clamp(1.0, pages);
                let corr = idx
                    .columns
                    .first()
                    .and_then(|c| rel.stats.column(c))
                    .map(|cs| cs.correlation)
                    .unwrap_or(if idx.is_primary_key { 1.0 } else { 0.0 });
                let csq = (corr * corr).clamp(0.0, 1.0);
                (max_io + csq * (min_io - max_io)).clamp(1.0, pages)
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
            // Unfiltered ordered index scan (correlation-adjusted I/O cost matching PG 19 `cost_index`)
            let corr = idx
                .columns
                .first()
                .and_then(|c| rel.stats.column(c))
                .map(|cs| cs.correlation)
                .unwrap_or(if idx.is_primary_key { 1.0 } else { 0.0 });
            let csq = (corr * corr).clamp(0.0, 1.0);
            let eff_page_cost = RANDOM_PAGE_COST - (RANDOM_PAGE_COST - SEQ_PAGE_COST) * csq;
            let cost = Cost {
                startup: eff_page_cost,
                total: pages * eff_page_cost + total_rows * CPU_TUPLE_COST,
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

fn plan_is_unique_on_cols(
    plan: &PhysicalPlan,
    eq_cols_for_plan: &[String],
    rels: &[RelScanSpec],
) -> bool {
    if eq_cols_for_plan.is_empty() {
        return false;
    }
    let rel_idx = match plan {
        PhysicalPlan::SeqScan { rel, .. }
        | PhysicalPlan::ParallelSeqScan { rel, .. }
        | PhysicalPlan::IndexSeek { rel, .. } => rel.rel_idx,
        _ => return false,
    };
    let Some(rel) = rels.get(rel_idx) else {
        return false;
    };
    rel_is_unique_on_cols(rel, eq_cols_for_plan)
}

fn rel_is_unique_on_cols(rel: &RelScanSpec, eq_cols: &[String]) -> bool {
    if eq_cols.is_empty() {
        return false;
    }
    rel.indexes.iter().any(|idx| {
        (idx.is_primary_key || idx.is_unique)
            && !idx.columns.is_empty()
            && idx
                .columns
                .iter()
                .all(|ic| eq_cols.iter().any(|ec| ec.eq_ignore_ascii_case(ic)))
    })
}

fn estimate_join_pair_rows(
    left_rows: f64,
    right_rows: f64,
    join_op: JoinOp,
    pairs: &[(usize, String, usize, String)],
    rels: &[RelScanSpec],
) -> f64 {
    if pairs.is_empty() {
        return match join_op {
            JoinOp::Semi => left_rows.max(1.0),
            JoinOp::Anti | JoinOp::AntiNullPad => 1.0,
            _ => (left_rows * right_rows).max(1.0),
        };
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
        JoinOp::Semi => {
            // PG 19 compute_semi_anti_join_factors: semi match fraction scaled by inner NDV/distinctness
            let (ra, ca, rb, cb) = &pairs[0];
            let l_ndv = find_col_stats(rels, *ra, ca)
                .map(|c| (c.ndv as f64).max(1.0))
                .unwrap_or(left_rows.max(1.0));
            let r_ndv = find_col_stats(rels, *rb, cb)
                .map(|c| (c.ndv as f64).max(1.0))
                .unwrap_or(right_rows.max(1.0));
            let hit_frac = (r_ndv / l_ndv.max(r_ndv)).clamp(0.01, 1.0);
            (left_rows * hit_frac).clamp(1.0, left_rows.max(1.0))
        }
        JoinOp::Anti | JoinOp::AntiNullPad => {
            let (ra, ca, rb, cb) = &pairs[0];
            let l_ndv = find_col_stats(rels, *ra, ca)
                .map(|c| (c.ndv as f64).max(1.0))
                .unwrap_or(left_rows.max(1.0));
            let r_ndv = find_col_stats(rels, *rb, cb)
                .map(|c| (c.ndv as f64).max(1.0))
                .unwrap_or(right_rows.max(1.0));
            let miss_frac = (1.0 - (r_ndv / l_ndv.max(r_ndv))).clamp(0.01, 1.0);
            (left_rows * miss_frac).clamp(1.0, left_rows.max(1.0))
        }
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

    let left_cols: Vec<String> = eq_pairs.iter().map(|(_, ca, _, _)| ca.clone()).collect();
    let right_cols: Vec<String> = eq_pairs.iter().map(|(_, _, _, cb)| cb.clone()).collect();
    let right_unique = plan_is_unique_on_cols(right, &right_cols, rels);
    let left_unique = plan_is_unique_on_cols(left, &left_cols, rels);

    let allow_hash = hint.is_none() || hint == Some(JoinHint::Hash);
    let allow_merge = hint.is_none() || hint == Some(JoinHint::Merge);
    let allow_loop = hint.is_none() || hint == Some(JoinHint::Loop);

    // 1. HashJoin (when equi-join keys exist)
    if allow_hash && !eq_exprs.is_empty() {
        let build_right = match join_op {
            JoinOp::Inner | JoinOp::Full | JoinOp::Cross => r_rows <= l_rows,
            JoinOp::Left | JoinOp::Semi | JoinOp::Anti | JoinOp::AntiNullPad => true,
            JoinOp::Right => false,
        };
        let build_unique = if build_right { right_unique } else { left_unique };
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
            && matches!(join_op, JoinOp::Inner | JoinOp::Semi)
            && ((build_right
                && matches!(left, PhysicalPlan::SeqScan { .. } | PhysicalPlan::ParallelSeqScan { .. }))
                || (!build_right
                    && matches!(right, PhysicalPlan::SeqScan { .. } | PhysicalPlan::ParallelSeqScan { .. })));
        let probe_mcv: Vec<crate::key::SqlKey> = if eq_pairs.len() == 1 {
            let (probe_rel, probe_col) = if build_right {
                (eq_pairs[0].0, &eq_pairs[0].1)
            } else {
                (eq_pairs[0].2, &eq_pairs[0].3)
            };
            find_col_stats(rels, probe_rel, probe_col)
                .filter(|cs| cs.mcv.iter().map(|m| m.freq).sum::<f64>() >= 0.02)
                .map(|cs| {
                    cs.mcv
                        .iter()
                        .take(16)
                        .map(|m| m.key.clone())
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        candidates.push(PhysicalPlan::HashJoin {
            left: Box::new(left.clone()),
            right: Box::new(right.clone()),
            join_type: join_op,
            eq_keys: eq_exprs.to_vec(),
            extra_preds: extra_preds.to_vec(),
            build_right,
            inner_unique: build_unique,
            parallel: par_probe,
            workers,
            push_minmax,
            probe_mcv,
            est_rows,
            cost: Cost {
                startup,
                total,
                rows: est_rows,
            },
        });
    }

    // 2. MergeJoin (when equi-join keys exist; AntiNullPad handled via Hash/Loop or same merge structure)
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
        let out_pathkeys = if matches!(
            join_op,
            JoinOp::Inner | JoinOp::Left | JoinOp::Semi | JoinOp::Anti | JoinOp::AntiNullPad
        ) {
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
            inner_unique: right_unique,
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
        // Index-backed loop approximation vs full quadratic scan (PG 19 inner_unique short-circuit discount)
        let inner_probe_cost = if matches!(right, PhysicalPlan::IndexSeek { .. }) && l_rows <= 5000.0
        {
            l_rows * (r_rows.log2().max(1.0) * RANDOM_PAGE_COST * 0.25 + CPU_TUPLE_COST)
        } else {
            let factor = if right_unique || matches!(join_op, JoinOp::Semi | JoinOp::Anti | JoinOp::AntiNullPad) {
                0.55
            } else {
                1.0
            };
            l_rows * (r_rows * CPU_OPERATOR_COST * factor + rc.total * 0.1)
        };
        let total = lc.total + rc.startup + inner_probe_cost + est_rows * CPU_TUPLE_COST;
        candidates.push(PhysicalPlan::NestedLoopJoin {
            left: Box::new(left.clone()),
            right: Box::new(right.clone()),
            join_type: join_op,
            extra_preds: all_preds.clone(),
            inner_unique: right_unique,
            est_rows,
            cost: Cost {
                startup: lc.startup + rc.startup,
                total,
                rows: est_rows,
            },
        });

        // PG 19 `Memoize` LRU cache node under NestedLoopJoin (`nodeMemoize.c`, incl. ANTI)
        if allow_loop
            && matches!(
                join_op,
                JoinOp::Inner | JoinOp::Left | JoinOp::Semi | JoinOp::Anti | JoinOp::AntiNullPad
            )
            && !eq_pairs.is_empty()
            && l_rows >= 32.0
            && let PhysicalPlan::SeqScan { rel: r_rel, .. }
            | PhysicalPlan::IndexSeek { rel: r_rel, .. } = right
            && right_cols.len() == eq_pairs.len()
        {
            let inner_has_idx = r_rel.indexes.iter().any(|idx| {
                !idx.columns.is_empty()
                    && right_cols.len() <= idx.columns.len()
                    && right_cols
                        .iter()
                        .zip(idx.columns.iter())
                        .all(|(rc_c, ic)| rc_c.eq_ignore_ascii_case(ic))
            });
            let (l_rel_idx, l_col_low, _, _) = &eq_pairs[0];
            let l_catalog_ndv = rels
                .get(*l_rel_idx)
                .filter(|lr| lr.stats.from_catalog)
                .and_then(|_| find_col_stats(rels, *l_rel_idx, l_col_low))
                .map(|cs| (cs.ndv as f64).max(1.0));
            if inner_has_idx && let Some(ndistinct) = l_catalog_ndv {
                let est_hit_ratio = (1.0 - (ndistinct / l_rows)).clamp(0.0, 0.99);
                if est_hit_ratio >= 0.25 {
                    let max_entries = (cfg.effective_work_mem_bytes() / 256).clamp(64, 65_536);
                    let miss_lookup = r_rows.log2().max(1.0) * RANDOM_PAGE_COST * 0.25 + CPU_TUPLE_COST;
                    let memo_probe_cost = (1.0 - est_hit_ratio) * l_rows * miss_lookup
                        + est_hit_ratio * l_rows * CPU_OPERATOR_COST * 1.5;
                    let memo_total = lc.total + memo_probe_cost + est_rows * CPU_TUPLE_COST;
                    let memo_child = PhysicalPlan::Memoize {
                        child: Box::new(right.clone()),
                        cache_keys: eq_exprs.iter().map(|(l, _)| l.clone()).collect(),
                        inner_keys: right_cols.clone(),
                        max_entries,
                        est_hit_ratio,
                        est_rows: rc.rows,
                        cost: Cost {
                            startup: 0.0,
                            total: memo_probe_cost,
                            rows: rc.rows,
                        },
                    };
                    candidates.push(PhysicalPlan::NestedLoopJoin {
                        left: Box::new(left.clone()),
                        right: Box::new(memo_child),
                        join_type: join_op,
                        extra_preds: all_preds,
                        inner_unique: right_unique,
                        est_rows,
                        cost: Cost {
                            startup: lc.startup,
                            total: memo_total,
                            rows: est_rows,
                        },
                    });
                }
            }
        }
    }

    candidates
}

/// PG 19 `geqo_main.c` #14: Deterministic greedy + seeded genetic left-deep join search for `n > 10`.
fn geqo_join_search(
    base_paths: &[Vec<PhysicalPlan>],
    special_joins: &[SpecialJoinInfo],
    all_inner_eq_pairs: &[(usize, String, usize, String)],
    global_hint: Option<JoinHint>,
    rels: &[RelScanSpec],
    cfg: &PlannerConfig,
) -> Option<Vec<PhysicalPlan>> {
    let n = base_paths.len();
    if n < 2 {
        return base_paths.first().cloned();
    }

    let eval_perm = |perm: &[usize]| -> Option<Vec<PhysicalPlan>> {
        let first = perm[0];
        let mut remaining: Vec<usize> = perm[1..].to_vec();
        let mut cur_mask = 1usize << first;
        let mut current = base_paths[first].clone();

        while !remaining.is_empty() {
            let mut chosen_pos: Option<(usize, JoinOp, Option<usize>)> = None;
            for (pos, &r) in remaining.iter().enumerate() {
                if let Some((jop, sj_opt)) =
                    join_is_legal_for_dp(cur_mask, 1usize << r, special_joins)
                {
                    let is_connected = if sj_opt.is_some() {
                        true
                    } else {
                        let (_, pr) = mask_eq_keys(cur_mask, 1usize << r, all_inner_eq_pairs, rels);
                        !pr.is_empty()
                    };
                    if is_connected {
                        chosen_pos = Some((pos, jop, sj_opt));
                        break;
                    }
                    if chosen_pos.is_none() {
                        chosen_pos = Some((pos, jop, sj_opt));
                    }
                }
            }
            let (pos, legal_op, sj_opt) = chosen_pos?;
            let r_idx = remaining.remove(pos);
            let r_mask = 1usize << r_idx;
            let (eq_exprs, eq_pairs, extra_p, eff_op, eff_hint) = match sj_opt {
                Some(sji) => {
                    let sj = &special_joins[sji];
                    let (ex, pr) = mask_eq_keys(cur_mask, r_mask, &sj.eq_pairs, rels);
                    (ex, pr, sj.extra_preds.as_slice(), legal_op, sj.hint.or(global_hint))
                }
                None => {
                    let (ex, pr) = mask_eq_keys(cur_mask, r_mask, all_inner_eq_pairs, rels);
                    let jop = if pr.is_empty() { JoinOp::Cross } else { JoinOp::Inner };
                    (ex, pr, [].as_slice(), jop, global_hint)
                }
            };
            let mut next_paths = Vec::new();
            for lp in &current {
                for rp in &base_paths[r_idx] {
                    let est_rows =
                        estimate_join_pair_rows(lp.est_rows(), rp.est_rows(), eff_op, &eq_pairs, rels);
                    for cand in generate_join_candidates(
                        lp,
                        rp,
                        eff_op,
                        eff_hint,
                        &eq_exprs,
                        &eq_pairs,
                        extra_p,
                        est_rows,
                        rels,
                        cfg,
                    ) {
                        add_path(&mut next_paths, cand);
                    }
                }
            }
            if next_paths.is_empty() {
                return None;
            }
            cur_mask |= r_mask;
            current = next_paths;
        }
        Some(current)
    };

    let min_cost = |plans: &[PhysicalPlan]| -> f64 {
        plans
            .iter()
            .map(|p| p.cost().total)
            .fold(f64::INFINITY, f64::min)
    };

    let mut greedy_order = Vec::with_capacity(n);
    let mut used = vec![false; n];
    let mut start_rel = (0..n)
        .min_by(|&a, &b| base_paths[a][0].cost().rows.total_cmp(&base_paths[b][0].cost().rows))
        .unwrap_or(0);
    if let Some((ra, _, _, _)) = all_inner_eq_pairs.first()
        && base_paths[*ra][0].cost().rows < base_paths[start_rel][0].cost().rows * 2.0
    {
        start_rel = *ra;
    }
    greedy_order.push(start_rel);
    used[start_rel] = true;
    let mut g_mask = 1usize << start_rel;
    let mut g_plans = base_paths[start_rel].clone();
    while greedy_order.len() < n {
        let mut best_step: Option<(usize, f64, Vec<PhysicalPlan>)> = None;
        for (cand_r, r_used) in used.iter().enumerate() {
            if *r_used {
                continue;
            }
            let r_mask = 1usize << cand_r;
            let Some((legal_op, sj_opt)) = join_is_legal_for_dp(g_mask, r_mask, special_joins)
            else {
                continue;
            };
            let (eq_exprs, eq_pairs, extra_p, eff_op, eff_hint) = match sj_opt {
                Some(sji) => {
                    let sj = &special_joins[sji];
                    let (ex, pr) = mask_eq_keys(g_mask, r_mask, &sj.eq_pairs, rels);
                    (ex, pr, sj.extra_preds.as_slice(), legal_op, sj.hint.or(global_hint))
                }
                None => {
                    let (ex, pr) = mask_eq_keys(g_mask, r_mask, all_inner_eq_pairs, rels);
                    let jop = if pr.is_empty() { JoinOp::Cross } else { JoinOp::Inner };
                    (ex, pr, [].as_slice(), jop, global_hint)
                }
            };
            let mut next_paths = Vec::new();
            for lp in &g_plans {
                for rp in &base_paths[cand_r] {
                    let est_rows =
                        estimate_join_pair_rows(lp.est_rows(), rp.est_rows(), eff_op, &eq_pairs, rels);
                    for c in generate_join_candidates(
                        lp, rp, eff_op, eff_hint, &eq_exprs, &eq_pairs, extra_p, est_rows, rels, cfg,
                    ) {
                        add_path(&mut next_paths, c);
                    }
                }
            }
            if !next_paths.is_empty() {
                let c = min_cost(&next_paths)
                    + if eq_pairs.is_empty() && sj_opt.is_none() {
                        1e9
                    } else {
                        0.0
                    };
                if best_step.as_ref().is_none_or(|(_, bc, _)| c < *bc) {
                    best_step = Some((cand_r, c, next_paths));
                }
            }
        }
        let (pick, _, np) = best_step?;
        used[pick] = true;
        g_mask |= 1usize << pick;
        g_plans = np;
        greedy_order.push(pick);
    }

    let mut best_cost = min_cost(&g_plans);
    let mut best_plans = g_plans;
    let mut pop: Vec<(Vec<usize>, f64)> = vec![(greedy_order, best_cost)];

    let mut rng_state: u64 = 0x5EED_6E00_1900_0039;
    let mut next_rand = || -> usize {
        rng_state ^= rng_state << 13;
        rng_state ^= rng_state >> 7;
        rng_state ^= rng_state << 17;
        rng_state as usize
    };

    for seed_idx in 1..10 {
        let mut p: Vec<usize> = (0..n).collect();
        if seed_idx == 1 {
            p.reverse();
        } else {
            for k in (1..n).rev() {
                let swap_idx = next_rand() % (k + 1);
                p.swap(k, swap_idx);
            }
        }
        if let Some(plans) = eval_perm(&p) {
            let c = min_cost(&plans);
            if c < best_cost {
                best_cost = c;
                best_plans = plans;
            }
            pop.push((p, c));
        }
    }

    for _gen in 0..4 {
        pop.sort_by(|a, b| a.1.total_cmp(&b.1));
        pop.truncate(6);
        let snap_len = pop.len();
        if snap_len == 0 {
            break;
        }
        for i in 0..snap_len {
            let mut child = pop[i].0.clone();
            if snap_len >= 2 && (next_rand() & 1) == 0 {
                let p2 = &pop[next_rand() % snap_len.min(3)].0;
                let a = next_rand() % n;
                let b = (a + 1 + next_rand() % (n / 2).max(1)).min(n);
                let slice: Vec<usize> = child[a..b].to_vec();
                let mut rest = Vec::with_capacity(n);
                for &x in p2 {
                    if !slice.contains(&x) {
                        rest.push(x);
                    }
                }
                let mut merged = Vec::with_capacity(n);
                merged.extend_from_slice(&rest[..a.min(rest.len())]);
                merged.extend_from_slice(&slice);
                merged.extend_from_slice(&rest[a.min(rest.len())..]);
                child = merged;
            } else if n >= 2 {
                let x = next_rand() % n;
                let y = next_rand() % n;
                child.swap(x, y);
            }
            if let Some(plans) = eval_perm(&child) {
                let c = min_cost(&plans);
                if c < best_cost {
                    best_cost = c;
                    best_plans = plans;
                }
                pop.push((child, c));
            }
        }
    }

    Some(best_plans)
}

fn agg_expr_single_rel(expr: &Expr, rels: &[RelScanSpec]) -> Option<Option<usize>> {
    let mut ref_sets = vec![HashSet::new(); rels.len()];
    collect_all_expr_refs(expr, rels, &mut ref_sets);
    let touched: Vec<usize> = ref_sets
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.is_empty())
        .map(|(i, _)| i)
        .collect();
    if touched.is_empty() {
        Some(None)
    } else if touched.len() == 1 {
        Some(Some(touched[0]))
    } else {
        None
    }
}

/// PG 19 `agg_pushdown` (`8e1185910`) #10: Eager partial aggregation before unique dimension joins.
#[allow(clippy::too_many_arguments)]
fn try_build_eager_agg_plan(
    cheapest_base: &[PhysicalPlan],
    rels: &[RelScanSpec],
    all_inner_eq_pairs: &[(usize, String, usize, String)],
    gb_pairs: &[(Expr, RowColMeta)],
    aggs: &[AggSpec],
    having: Option<&Expr>,
    global_hint: Option<JoinHint>,
    cfg: &PlannerConfig,
) -> Option<PhysicalPlan> {
    if rels.len() < 2 || gb_pairs.is_empty() || aggs.is_empty() {
        return None;
    }
    let mut fact_idx_opt: Option<usize> = None;
    for agg in aggs {
        let e_opt = match &agg.kind {
            AggFuncKind::CountStar => None,
            AggFuncKind::CountExpr(e)
            | AggFuncKind::Sum(e)
            | AggFuncKind::Avg(e)
            | AggFuncKind::Min(e)
            | AggFuncKind::Max(e) => Some(e),
            AggFuncKind::CountDistinct(_) | AggFuncKind::CombineAvg { .. } => return None,
        };
        if let Some(e) = e_opt
            && let Some(ri) = agg_expr_single_rel(e, rels)?
        {
            match fact_idx_opt {
                None => fact_idx_opt = Some(ri),
                Some(prev) if prev != ri => return None,
                _ => {}
            }
        }
    }
    let fact_idx = fact_idx_opt?;
    let fact_rel = &rels[fact_idx];

    type EagerDimStep = (usize, Vec<(Expr, Expr)>, Vec<(usize, String, usize, String)>);
    let mut dim_order: Vec<EagerDimStep> = Vec::with_capacity(rels.len() - 1);
    let mut cur_mask = 1usize << fact_idx;
    let mut joined = vec![false; rels.len()];
    joined[fact_idx] = true;
    while dim_order.len() + 1 < rels.len() {
        let mut next_dim = None;
        for (d_idx, d_rel) in rels.iter().enumerate() {
            if joined[d_idx] {
                continue;
            }
            let (eq_exprs, eq_pairs) =
                mask_eq_keys(cur_mask, 1usize << d_idx, all_inner_eq_pairs, rels);
            if eq_pairs.is_empty() {
                continue;
            }
            let dim_cols: Vec<String> = eq_pairs.iter().map(|(_, _, _, dc)| dc.clone()).collect();
            if !rel_is_unique_on_cols(d_rel, &dim_cols) {
                return None;
            }
            next_dim = Some((d_idx, eq_exprs, eq_pairs));
            break;
        }
        let (d_idx, eq_exprs, eq_pairs) = next_dim?;
        joined[d_idx] = true;
        cur_mask |= 1usize << d_idx;
        dim_order.push((d_idx, eq_exprs, eq_pairs));
    }

    let fact_schema = fact_rel.row_schema();
    let mut partial_gb: Vec<(Expr, RowColMeta)> = Vec::new();
    let mut seen_fact_cols: HashSet<String> = HashSet::new();
    let push_fact_gb_col = |col_low: &str,
                            out: &mut Vec<(Expr, RowColMeta)>,
                            seen: &mut HashSet<String>|
     -> Option<()> {
        if !seen.insert(col_low.to_string()) {
            return Some(());
        }
        let meta = fact_schema
            .iter()
            .find(|m| m.col_lower == col_low)?
            .clone();
        out.push((
            Expr::CompoundIdent(vec![fact_rel.alias_lower.clone(), col_low.to_string()]),
            meta,
        ));
        Some(())
    };

    for (_, _, eq_pairs) in &dim_order {
        for (la, lc, _, _) in eq_pairs {
            if *la == fact_idx {
                push_fact_gb_col(lc, &mut partial_gb, &mut seen_fact_cols)?;
            }
        }
    }
    for (gb_e, _) in gb_pairs {
        let mut ref_sets = vec![HashSet::new(); rels.len()];
        collect_all_expr_refs(gb_e, rels, &mut ref_sets);
        if !ref_sets[fact_idx].is_empty() {
            if let Some((_, c)) = extract_col_ref(gb_e) {
                push_fact_gb_col(&c.to_ascii_lowercase(), &mut partial_gb, &mut seen_fact_cols)?;
            } else {
                return None;
            }
        }
    }
    if partial_gb.is_empty() {
        return None;
    }

    let fact_base = cheapest_base.get(fact_idx)?.clone();
    let fact_rows = fact_base.est_rows().max(1.0);
    let mut est_partial_ndv = 1.0_f64;
    for col in &seen_fact_cols {
        let col_ndv = fact_rel
            .stats
            .column(col)
            .map(|cs| (cs.ndv as f64).max(1.0))
            .unwrap_or(fact_rows * 0.1);
        est_partial_ndv *= col_ndv.clamp(1.0, fact_rows);
    }
    let est_partial_groups = est_partial_ndv.clamp(1.0, fact_rows);
    if est_partial_groups >= fact_rows * 0.5 {
        return None;
    }

    let mut partial_aggs: Vec<AggSpec> = Vec::with_capacity(aggs.len() + 2);
    let mut final_aggs: Vec<AggSpec> = Vec::with_capacity(aggs.len());
    for (i, agg) in aggs.iter().enumerate() {
        match &agg.kind {
            AggFuncKind::CountStar => {
                let pkey = format!("__ea_{i}");
                partial_aggs.push(AggSpec {
                    key: pkey.clone(),
                    kind: AggFuncKind::CountStar,
                    sql_type: SqlType::BigInt,
                    nullable: false,
                });
                final_aggs.push(AggSpec {
                    key: agg.key.clone(),
                    kind: AggFuncKind::Sum(Expr::Ident(pkey)),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
            }
            AggFuncKind::CountExpr(e) => {
                let pkey = format!("__ea_{i}");
                partial_aggs.push(AggSpec {
                    key: pkey.clone(),
                    kind: AggFuncKind::CountExpr(e.clone()),
                    sql_type: SqlType::BigInt,
                    nullable: false,
                });
                final_aggs.push(AggSpec {
                    key: agg.key.clone(),
                    kind: AggFuncKind::Sum(Expr::Ident(pkey)),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
            }
            AggFuncKind::Sum(e) => {
                let pkey = format!("__ea_{i}");
                partial_aggs.push(AggSpec {
                    key: pkey.clone(),
                    kind: AggFuncKind::Sum(e.clone()),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
                final_aggs.push(AggSpec {
                    key: agg.key.clone(),
                    kind: AggFuncKind::Sum(Expr::Ident(pkey)),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
            }
            AggFuncKind::Min(e) => {
                let pkey = format!("__ea_{i}");
                partial_aggs.push(AggSpec {
                    key: pkey.clone(),
                    kind: AggFuncKind::Min(e.clone()),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
                final_aggs.push(AggSpec {
                    key: agg.key.clone(),
                    kind: AggFuncKind::Min(Expr::Ident(pkey)),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
            }
            AggFuncKind::Max(e) => {
                let pkey = format!("__ea_{i}");
                partial_aggs.push(AggSpec {
                    key: pkey.clone(),
                    kind: AggFuncKind::Max(e.clone()),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
                final_aggs.push(AggSpec {
                    key: agg.key.clone(),
                    kind: AggFuncKind::Max(Expr::Ident(pkey)),
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
            }
            AggFuncKind::Avg(e) => {
                let skey = format!("__ea_{i}_sum");
                let ckey = format!("__ea_{i}_cnt");
                let sum_ty = if agg.sql_type.is_integer() {
                    SqlType::BigInt
                } else {
                    SqlType::Float
                };
                partial_aggs.push(AggSpec {
                    key: skey.clone(),
                    kind: AggFuncKind::Sum(e.clone()),
                    sql_type: sum_ty,
                    nullable: true,
                });
                partial_aggs.push(AggSpec {
                    key: ckey.clone(),
                    kind: AggFuncKind::CountExpr(e.clone()),
                    sql_type: SqlType::BigInt,
                    nullable: false,
                });
                final_aggs.push(AggSpec {
                    key: agg.key.clone(),
                    kind: AggFuncKind::CombineAvg {
                        sum_expr: Expr::Ident(skey),
                        count_expr: Expr::Ident(ckey),
                    },
                    sql_type: agg.sql_type.clone(),
                    nullable: agg.nullable,
                });
            }
            AggFuncKind::CountDistinct(_) | AggFuncKind::CombineAvg { .. } => return None,
        }
    }

    let workers = cfg.effective_workers();
    let p_workers = if workers > 1 && fact_rows >= 2048.0 && cfg.maxdop != 1 {
        workers
    } else {
        1
    };
    let fc = fact_base.cost();
    let p_startup = fc.total + fact_rows * CPU_OPERATOR_COST * 2.0 / (p_workers as f64);
    let mut plan = PhysicalPlan::ParallelHashAggregate {
        child: Box::new(fact_base),
        stage: AggStage::EagerPartial,
        group_by: partial_gb,
        aggs: partial_aggs,
        having: None,
        workers: p_workers,
        est_rows: est_partial_groups,
        cost: Cost {
            startup: p_startup,
            total: p_startup + est_partial_groups * CPU_TUPLE_COST,
            rows: est_partial_groups,
        },
    };

    for (d_idx, eq_exprs, _eq_pairs) in dim_order {
        let dim_plan = cheapest_base.get(d_idx)?.clone();
        let lc = plan.cost();
        let rc = dim_plan.cost();
        let est_j = plan.est_rows();
        let allow_hash = global_hint.is_none() || global_hint == Some(JoinHint::Hash);
        if allow_hash {
            let startup = rc.total + rc.rows * CPU_OPERATOR_COST * 2.0;
            let total = startup + lc.total + lc.rows * CPU_TUPLE_COST + est_j * CPU_TUPLE_COST;
            plan = PhysicalPlan::HashJoin {
                left: Box::new(plan),
                right: Box::new(dim_plan),
                join_type: JoinOp::Inner,
                eq_keys: eq_exprs,
                extra_preds: Vec::new(),
                build_right: true,
                inner_unique: true,
                parallel: false,
                workers: 1,
                push_minmax: false,
                probe_mcv: Vec::new(),
                est_rows: est_j,
                cost: Cost {
                    startup,
                    total,
                    rows: est_j,
                },
            };
        } else {
            let mut preds = Vec::with_capacity(eq_exprs.len());
            for (le, re) in eq_exprs {
                preds.push(Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left: Box::new(le),
                    right: Box::new(re),
                });
            }
            let total = lc.total + rc.total + lc.rows * rc.rows * CPU_OPERATOR_COST * 0.55;
            plan = PhysicalPlan::NestedLoopJoin {
                left: Box::new(plan),
                right: Box::new(dim_plan),
                join_type: JoinOp::Inner,
                extra_preds: preds,
                inner_unique: true,
                est_rows: est_j,
                cost: Cost {
                    startup: lc.startup + rc.startup,
                    total,
                    rows: est_j,
                },
            };
        }
    }

    let final_in = plan.est_rows().max(1.0);
    let final_groups = (final_in * 0.5).clamp(1.0, final_in);
    let jc = plan.cost();
    let f_startup = jc.total + final_in * CPU_OPERATOR_COST * 2.0;
    Some(PhysicalPlan::ParallelHashAggregate {
        child: Box::new(plan),
        stage: AggStage::FinalCombine,
        group_by: gb_pairs.to_vec(),
        aggs: final_aggs,
        having: having.cloned(),
        workers: 1,
        est_rows: final_groups,
        cost: Cost {
            startup: f_startup,
            total: f_startup + final_groups * CPU_TUPLE_COST,
            rows: final_groups,
        },
    })
}

fn expand_select_items(
    projection: &[SelectItem],
    rels: &[RelScanSpec],
    orig_rel_count: usize,
    has_agg_or_gb: bool,
    group_by_exprs: &[Expr],
    aggs: &mut Vec<AggSpec>,
    referenced_cols: &mut [HashSet<String>],
) -> Option<Vec<(Expr, ColumnMeta)>> {
    let mut items = Vec::new();
    let visible_rels = &rels[..orig_rel_count.min(rels.len())];
    for item in projection {
        match item {
            SelectItem::Wildcard => {
                if has_agg_or_gb {
                    return None;
                }
                for (i, r) in visible_rels.iter().enumerate() {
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
                let (i, r) = visible_rels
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

#[derive(Debug, Clone)]
struct RawJoinInput {
    syn_lhs: usize,
    right_rel: usize,
    join_op: JoinOp,
    hint: Option<JoinHint>,
    on_expr: Option<Expr>,
}

fn expr_touches_alias_lower(expr: &Expr, alias_lower: &str) -> bool {
    match expr {
        Expr::CompoundIdent(parts) if parts.len() == 2 => parts[0].eq_ignore_ascii_case(alias_lower),
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Convert { expr, .. } => expr_touches_alias_lower(expr, alias_lower),
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            expr_touches_alias_lower(left, alias_lower)
                || expr_touches_alias_lower(right, alias_lower)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_touches_alias_lower(expr, alias_lower)
                || expr_touches_alias_lower(low, alias_lower)
                || expr_touches_alias_lower(high, alias_lower)
        }
        Expr::InList { expr, list, .. } => {
            expr_touches_alias_lower(expr, alias_lower)
                || list.iter().any(|x| expr_touches_alias_lower(x, alias_lower))
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_touches_alias_lower(expr, alias_lower)
                || expr_touches_alias_lower(pattern, alias_lower)
                || escape
                    .as_deref()
                    .is_some_and(|e| expr_touches_alias_lower(e, alias_lower))
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand
                .as_deref()
                .is_some_and(|o| expr_touches_alias_lower(o, alias_lower))
                || when_clauses.iter().any(|(w, t)| {
                    expr_touches_alias_lower(w, alias_lower)
                        || expr_touches_alias_lower(t, alias_lower)
                })
                || else_clause
                    .as_deref()
                    .is_some_and(|e| expr_touches_alias_lower(e, alias_lower))
        }
        Expr::FunctionCall { args, .. } => args.iter().any(|a| match a {
            FunctionArg::Star => false,
            FunctionArg::Expr(e) => expr_touches_alias_lower(e, alias_lower),
        }),
        _ => false,
    }
}

fn rebind_alias_lower_in_expr(expr: &Expr, from_alias: &str, to_alias: &str) -> Expr {
    match expr {
        Expr::CompoundIdent(parts) if parts.len() == 2 && parts[0].eq_ignore_ascii_case(from_alias) => {
            Expr::CompoundIdent(vec![to_alias.to_string(), parts[1].clone()])
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(rebind_alias_lower_in_expr(expr, from_alias, to_alias)),
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(rebind_alias_lower_in_expr(expr, from_alias, to_alias)),
            negated: *negated,
        },
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Expr::IsDistinctFrom {
            left: Box::new(rebind_alias_lower_in_expr(left, from_alias, to_alias)),
            right: Box::new(rebind_alias_lower_in_expr(right, from_alias, to_alias)),
            negated: *negated,
        },
        Expr::BinaryOp { op, left, right } => Expr::BinaryOp {
            op: *op,
            left: Box::new(rebind_alias_lower_in_expr(left, from_alias, to_alias)),
            right: Box::new(rebind_alias_lower_in_expr(right, from_alias, to_alias)),
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(rebind_alias_lower_in_expr(expr, from_alias, to_alias)),
            low: Box::new(rebind_alias_lower_in_expr(low, from_alias, to_alias)),
            high: Box::new(rebind_alias_lower_in_expr(high, from_alias, to_alias)),
            negated: *negated,
        },
        Expr::InList {
            expr,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(rebind_alias_lower_in_expr(expr, from_alias, to_alias)),
            list: list
                .iter()
                .map(|x| rebind_alias_lower_in_expr(x, from_alias, to_alias))
                .collect(),
            negated: *negated,
        },
        Expr::Like {
            expr,
            pattern,
            escape,
            negated,
        } => Expr::Like {
            expr: Box::new(rebind_alias_lower_in_expr(expr, from_alias, to_alias)),
            pattern: Box::new(rebind_alias_lower_in_expr(pattern, from_alias, to_alias)),
            escape: escape
                .as_ref()
                .map(|e| Box::new(rebind_alias_lower_in_expr(e, from_alias, to_alias))),
            negated: *negated,
        },
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        } => Expr::Cast {
            expr: Box::new(rebind_alias_lower_in_expr(expr, from_alias, to_alias)),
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
                .map(|o| Box::new(rebind_alias_lower_in_expr(o, from_alias, to_alias))),
            when_clauses: when_clauses
                .iter()
                .map(|(w, t)| {
                    (
                        rebind_alias_lower_in_expr(w, from_alias, to_alias),
                        rebind_alias_lower_in_expr(t, from_alias, to_alias),
                    )
                })
                .collect(),
            else_clause: else_clause
                .as_ref()
                .map(|e| Box::new(rebind_alias_lower_in_expr(e, from_alias, to_alias))),
        },
        Expr::FunctionCall {
            name,
            distinct,
            args,
            within_group,
            over,
            ignore_nulls,
        } => Expr::FunctionCall {
            name: name.clone(),
            distinct: *distinct,
            args: args
                .iter()
                .map(|a| match a {
                    FunctionArg::Star => FunctionArg::Star,
                    FunctionArg::Expr(e) => {
                        FunctionArg::Expr(rebind_alias_lower_in_expr(e, from_alias, to_alias))
                    }
                })
                .collect(),
            within_group: within_group.clone(),
            over: over.clone(),
            ignore_nulls: *ignore_nulls,
        },
        other => other.clone(),
    }
}

fn expr_is_strict_for_rel(expr: &Expr, rel_idx: usize, rels: &[RelScanSpec]) -> bool {
    let mut touched = HashSet::new();
    collect_expr_rel_indices(expr, rels, &mut touched);
    if !touched.contains(&rel_idx) {
        return false;
    }
    match expr {
        Expr::BinaryOp { op, left, right } => match op {
            BinaryOp::And => {
                expr_is_strict_for_rel(left, rel_idx, rels)
                    || expr_is_strict_for_rel(right, rel_idx, rels)
            }
            BinaryOp::Or => {
                expr_is_strict_for_rel(left, rel_idx, rels)
                    && expr_is_strict_for_rel(right, rel_idx, rels)
            }
            BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge => true,
            _ => false,
        },
        Expr::IsNull { negated, .. } => *negated,
        Expr::Between { .. } | Expr::InList { .. } | Expr::Like { .. } => true,
        _ => false,
    }
}

fn expr_is_anti_null_check(expr: &Expr, rel_idx: usize, rels: &[RelScanSpec]) -> bool {
    let Expr::IsNull { expr, negated: false } = expr else {
        return false;
    };
    let Some((Some(alias), col)) = extract_col_ref(expr) else {
        return false;
    };
    let r = &rels[rel_idx];
    if !r.alias_lower.eq_ignore_ascii_case(&alias) {
        return false;
    }
    r.table_meta
        .columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(&col))
        .is_some_and(|c| !c.nullable || c.is_primary_key)
}

fn can_expr_be_null(expr: &Expr, rels: &[RelScanSpec], extra_conjs: &[Expr]) -> bool {
    match expr {
        Expr::Null => true,
        Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::String { .. } | Expr::Binary(_) => false,
        Expr::Ident(_) | Expr::QuotedIdent(_) | Expr::CompoundIdent(_) => {
            let Some((qual, col)) = extract_col_ref(expr) else {
                return true;
            };
            let rel_opt = match qual {
                Some(ref q) => rels.iter().find(|r| {
                    r.alias_lower.eq_ignore_ascii_case(q)
                        || r.table_meta.table_name.eq_ignore_ascii_case(q)
                }),
                None => {
                    let matching: Vec<_> = rels
                        .iter()
                        .filter(|r| {
                            r.table_meta
                                .columns
                                .iter()
                                .any(|c| c.name.eq_ignore_ascii_case(&col))
                        })
                        .collect();
                    if matching.len() == 1 {
                        matching.into_iter().next()
                    } else {
                        None
                    }
                }
            };
            let Some(r) = rel_opt else {
                return true;
            };
            let phys = r
                .col_alias_map
                .get(&col.to_ascii_lowercase())
                .map(|s| s.as_str())
                .unwrap_or(col.as_str());
            let cat_not_null = r
                .table_meta
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(phys))
                .is_some_and(|c| !c.nullable || c.is_primary_key);
            if cat_not_null {
                return false;
            }
            let has_not_null_filter = extra_conjs.iter().chain(r.base_filters.iter()).any(|f| {
                matches!(
                    f,
                    Expr::IsNull { expr: inner, negated: true }
                    if extract_col_ref(inner).is_some_and(|(iq, ic)| {
                        ic.eq_ignore_ascii_case(&col)
                            && iq.as_deref().is_none_or(|a| {
                                a.eq_ignore_ascii_case(&r.alias_lower)
                                    || a.eq_ignore_ascii_case(&r.table_meta.table_name)
                            })
                    })
                )
            });
            !has_not_null_filter
        }
        Expr::Cast { expr, .. } | Expr::Unary { expr, .. } => {
            can_expr_be_null(expr, rels, extra_conjs)
        }
        _ => true,
    }
}

fn col_type_is_sqlite_ordered(ty: &SqlType) -> bool {
    matches!(
        ty,
        SqlType::Bit
            | SqlType::TinyInt
            | SqlType::SmallInt
            | SqlType::Int
            | SqlType::BigInt
            | SqlType::Real
            | SqlType::Float
            | SqlType::Date
            | SqlType::DateTime
            | SqlType::SmallDateTime
            | SqlType::DateTime2(_)
    )
}

#[derive(Debug, Clone)]
struct SpecialJoinInfo {
    min_lhs: usize,
    min_rhs: usize,
    syn_lhs: usize,
    syn_rhs: usize,
    join_op: JoinOp,
    hint: Option<JoinHint>,
    eq_pairs: Vec<(usize, String, usize, String)>,
    extra_preds: Vec<Expr>,
}

fn join_is_legal_for_dp(
    lm: usize,
    rm: usize,
    special_joins: &[SpecialJoinInfo],
) -> Option<(JoinOp, Option<usize>)> {
    let mask = lm | rm;
    let mut matched_idx: Option<usize> = None;

    for (idx, sj) in special_joins.iter().enumerate() {
        let sj_all = sj.min_lhs | sj.min_rhs;
        if (lm & sj_all) == sj_all || (rm & sj_all) == sj_all {
            continue;
        }
        let rhs_touches_mask = (mask & sj.min_rhs) != 0;
        let lhs_touches_mask = (mask & sj.min_lhs) != 0;
        if !rhs_touches_mask && !lhs_touches_mask {
            continue;
        }

        if (lm & sj.min_rhs) != 0 && (rm & sj.min_rhs) != 0 {
            return None;
        }
        if matches!(sj.join_op, JoinOp::Full) {
            if lm == sj.syn_lhs && rm == sj.syn_rhs {
                if matched_idx.is_some() {
                    return None;
                }
                matched_idx = Some(idx);
                continue;
            }
            return None;
        }

        let whole_lhs_in = (lm & sj.min_lhs) == sj.min_lhs;
        let whole_rhs_in = (rm & sj.min_rhs) == sj.min_rhs;
        if whole_lhs_in && whole_rhs_in && (lm & sj.syn_rhs) == 0 && (rm & sj.syn_lhs) == 0 {
            if matched_idx.is_some() {
                return None;
            }
            matched_idx = Some(idx);
            continue;
        }

        if rhs_touches_mask {
            return None;
        }
    }

    match matched_idx {
        Some(idx) => Some((special_joins[idx].join_op, Some(idx))),
        None => Some((JoinOp::Inner, None)),
    }
}

fn collect_all_expr_refs(
    expr: &Expr,
    rels: &[RelScanSpec],
    referenced: &mut [HashSet<String>],
) {
    match expr {
        Expr::CompoundIdent(parts) if parts.len() == 2 => {
            if let Some(i) = rels.iter().position(|r| r.alias_lower == parts[0]) {
                referenced[i].insert(parts[1].to_ascii_lowercase());
            }
        }
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            collect_all_expr_refs(expr, rels, referenced);
        }
        Expr::Convert { expr, style, .. } => {
            collect_all_expr_refs(expr, rels, referenced);
            if let Some(s) = style {
                collect_all_expr_refs(s, rels, referenced);
            }
        }
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            collect_all_expr_refs(left, rels, referenced);
            collect_all_expr_refs(right, rels, referenced);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_all_expr_refs(expr, rels, referenced);
            collect_all_expr_refs(low, rels, referenced);
            collect_all_expr_refs(high, rels, referenced);
        }
        Expr::InList { expr, list, .. } => {
            collect_all_expr_refs(expr, rels, referenced);
            for x in list {
                collect_all_expr_refs(x, rels, referenced);
            }
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            collect_all_expr_refs(expr, rels, referenced);
            collect_all_expr_refs(pattern, rels, referenced);
            if let Some(e) = escape {
                collect_all_expr_refs(e, rels, referenced);
            }
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            if let Some(o) = operand {
                collect_all_expr_refs(o, rels, referenced);
            }
            for (w, t) in when_clauses {
                collect_all_expr_refs(w, rels, referenced);
                collect_all_expr_refs(t, rels, referenced);
            }
            if let Some(e) = else_clause {
                collect_all_expr_refs(e, rels, referenced);
            }
        }
        Expr::FunctionCall { args, .. } => {
            for a in args {
                if let FunctionArg::Expr(e) = a {
                    collect_all_expr_refs(e, rels, referenced);
                }
            }
        }
        _ => {}
    }
}

/// Resolves an expression from inside a subquery (`sub_rel` first, fallback to `outer_rels`).
fn resolve_subquery_expr(
    expr: &Expr,
    sub_rel: &RelScanSpec,
    sub_orig_alias: &str,
    outer_rels: &[RelScanSpec],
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
        Expr::Ident(col) | Expr::QuotedIdent(col) => {
            let col_low = col.to_ascii_lowercase();
            let phys = sub_rel
                .col_alias_map
                .get(&col_low)
                .map(|s| s.as_str())
                .unwrap_or(&col_low);
            if sub_rel
                .table_meta
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(phys))
            {
                return Some(Expr::CompoundIdent(vec![
                    sub_rel.alias_lower.clone(),
                    phys.to_string(),
                ]));
            }
            // Fallback to outer rels if unqualified
            let mut found = None;
            for r in outer_rels {
                let p = r
                    .col_alias_map
                    .get(&col_low)
                    .map(|s| s.as_str())
                    .unwrap_or(&col_low);
                if r.table_meta
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(p))
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((r.alias_lower.clone(), p.to_string()));
                }
            }
            found.map(|(a, c)| Expr::CompoundIdent(vec![a, c]))
        }
        Expr::CompoundIdent(parts) if parts.len() == 2 || parts.len() == 3 => {
            let alias_part = if parts.len() == 2 {
                parts[0].to_ascii_lowercase()
            } else {
                parts[1].to_ascii_lowercase()
            };
            let col_part = parts.last()?.to_ascii_lowercase();
            if alias_part == sub_orig_alias
                || alias_part == sub_rel.alias_lower
                || sub_rel.table_meta.table_name.eq_ignore_ascii_case(&alias_part)
            {
                let phys = sub_rel
                    .col_alias_map
                    .get(&col_part)
                    .map(|s| s.as_str())
                    .unwrap_or(&col_part);
                if sub_rel
                    .table_meta
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(phys))
                {
                    return Some(Expr::CompoundIdent(vec![
                        sub_rel.alias_lower.clone(),
                        phys.to_string(),
                    ]));
                }
            }
            outer_rels.iter().find_map(|r| {
                if r.alias_lower == alias_part || r.table_meta.table_name.eq_ignore_ascii_case(&alias_part)
                {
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
                        return Some(Expr::CompoundIdent(vec![
                            r.alias_lower.clone(),
                            phys.to_string(),
                        ]));
                    }
                }
                None
            })
        }
        Expr::Unary { op, expr } => Some(Expr::Unary {
            op: *op,
            expr: Box::new(resolve_subquery_expr(expr, sub_rel, sub_orig_alias, outer_rels)?),
        }),
        Expr::BinaryOp { op, left, right } => Some(Expr::BinaryOp {
            op: *op,
            left: Box::new(resolve_subquery_expr(left, sub_rel, sub_orig_alias, outer_rels)?),
            right: Box::new(resolve_subquery_expr(right, sub_rel, sub_orig_alias, outer_rels)?),
        }),
        Expr::IsNull { expr, negated } => Some(Expr::IsNull {
            expr: Box::new(resolve_subquery_expr(expr, sub_rel, sub_orig_alias, outer_rels)?),
            negated: *negated,
        }),
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Some(Expr::Between {
            expr: Box::new(resolve_subquery_expr(expr, sub_rel, sub_orig_alias, outer_rels)?),
            low: Box::new(resolve_subquery_expr(low, sub_rel, sub_orig_alias, outer_rels)?),
            high: Box::new(resolve_subquery_expr(high, sub_rel, sub_orig_alias, outer_rels)?),
            negated: *negated,
        }),
        Expr::InList {
            expr,
            list,
            negated,
        } => Some(Expr::InList {
            expr: Box::new(resolve_subquery_expr(expr, sub_rel, sub_orig_alias, outer_rels)?),
            list: list
                .iter()
                .map(|x| resolve_subquery_expr(x, sub_rel, sub_orig_alias, outer_rels))
                .collect::<Option<Vec<_>>>()?,
            negated: *negated,
        }),
        Expr::Cast {
            expr,
            sql_type,
            is_try,
        } => Some(Expr::Cast {
            expr: Box::new(resolve_subquery_expr(expr, sub_rel, sub_orig_alias, outer_rels)?),
            sql_type: sql_type.clone(),
            is_try: *is_try,
        }),
        _ => None,
    }
}

fn try_build_minmax_index_agg(
    rel: &RelScanSpec,
    aggs: &[AggSpec],
) -> Option<PhysicalPlan> {
    if aggs.is_empty() {
        return None;
    }
    let mut eq_map: HashMap<String, Expr> = HashMap::new();
    for f in &rel.base_filters {
        if let Expr::BinaryOp {
            op: BinaryOp::Eq,
            left,
            right,
        } = f
        {
            if let (Some((_, c)), true) = (extract_col_ref(left), is_const_literal(right)) {
                eq_map.insert(c.to_ascii_lowercase(), right.as_ref().clone());
            } else if let (true, Some((_, c))) = (is_const_literal(left), extract_col_ref(right)) {
                eq_map.insert(c.to_ascii_lowercase(), left.as_ref().clone());
            } else {
                return None;
            }
        } else {
            return None;
        }
    }

    let mut targets = Vec::with_capacity(aggs.len());
    for agg in aggs {
        let (target_expr, is_max) = match &agg.kind {
            AggFuncKind::Min(e) => (e, false),
            AggFuncKind::Max(e) => (e, true),
            _ => return None,
        };
        let (_, col_name) = extract_col_ref(target_expr)?;
        let col_low = col_name.to_ascii_lowercase();
        let col_meta = rel
            .table_meta
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(&col_low))?;
        if !col_type_is_sqlite_ordered(&col_meta.sql_type) {
            return None;
        }

        let mut chosen_idx: Option<&IndexMeta> = None;
        let mut used_eqs: Vec<(String, Expr)> = Vec::new();
        for idx in &rel.indexes {
            if idx.columns.is_empty() {
                continue;
            }
            if eq_map.is_empty() {
                if idx.columns[0].eq_ignore_ascii_case(&col_low) {
                    chosen_idx = Some(idx);
                    break;
                }
            } else {
                let mut idx_eqs = Vec::new();
                let mut matched_target = false;
                for ic in &idx.columns {
                    let ic_low = ic.to_ascii_lowercase();
                    if ic_low == col_low && idx_eqs.len() == eq_map.len() {
                        matched_target = true;
                        break;
                    }
                    if let Some(v) = eq_map.get(&ic_low) {
                        idx_eqs.push((ic_low, v.clone()));
                    } else {
                        break;
                    }
                }
                if matched_target {
                    chosen_idx = Some(idx);
                    used_eqs = idx_eqs;
                    break;
                }
            }
        }
        let idx = chosen_idx?;
        targets.push(MinMaxTarget {
            agg_key: agg.key.clone(),
            col_name: col_meta.name.clone(),
            index_name: idx.name.clone(),
            is_max,
            sql_type: agg.sql_type.clone(),
            eq_preds: used_eqs,
        });
    }

    Some(PhysicalPlan::MinMaxIndexAgg {
        rel: rel.clone(),
        cost: Cost {
            startup: 0.0,
            total: 1.0 * (targets.len() as f64),
            rows: 1.0,
        },
        targets,
    })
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

    // Verify all expressions are supported before scanning catalog/stats.
    // Top-level WHERE IN/EXISTS/NOT EXISTS conjuncts are eligible for semi/anti-join decorrelation.
    for item in &q.projection {
        if let SelectItem::Expr { expr, .. } = item
            && !expr_is_supported(expr)
        {
            return None;
        }
    }
    let mut raw_where_plain: Vec<Expr> = Vec::new();
    let mut raw_where_sublinks: Vec<Expr> = Vec::new();
    if let Some(w) = &q.where_clause {
        let mut conjs = Vec::new();
        split_conjuncts(w, &mut conjs);
        for c in conjs {
            match &c {
                Expr::InSubquery { .. } | Expr::Exists { .. } => raw_where_sublinks.push(c),
                other => {
                    if !expr_is_supported(other) {
                        return None;
                    }
                    raw_where_plain.push(c);
                }
            }
        }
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
    let has_sublinks = !raw_where_sublinks.is_empty();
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
        && !has_sublinks
        && !has_derived
        && !has_agg
    {
        return None;
    }

    // Extract base relations and join sequence
    let mut rels: Vec<RelScanSpec> = Vec::new();
    let mut derived_wheres: Vec<(usize, Expr)> = Vec::new();
    let mut raw_joins: Vec<RawJoinInput> = Vec::new();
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
            raw_joins.push(RawJoinInput {
                syn_lhs: (0..rel_idx).fold(0usize, |m, k| m | (1 << k)),
                right_rel: rel_idx,
                join_op: JoinOp::Cross,
                hint: None,
                on_expr: None,
            });
        }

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
            raw_joins.push(RawJoinInput {
                syn_lhs: (0..r_idx).fold(0usize, |m, k| m | (1 << k)),
                right_rel: r_idx,
                join_op: jop,
                hint: j.hint,
                on_expr: j.on.clone(),
            });
        }
    }

    let orig_rel_count = rels.len();

    // PG 19 `subselect.c` Semi-Join & Anti-Join Decorrelation (`IN`, `NOT IN`, `EXISTS`, `NOT EXISTS`)
    for sublink in raw_where_sublinks {
        match sublink {
            Expr::InSubquery {
                expr: outer_expr,
                subquery,
                negated,
            } => {
                if !expr_is_supported(&outer_expr)
                    || !subquery.ctes.is_empty()
                    || !subquery.order_by.is_empty()
                    || subquery.offset.is_some()
                    || subquery.fetch.is_some()
                {
                    return None;
                }
                let SetExpr::Query(sq) = &subquery.body else {
                    return None;
                };
                if sq.distinct
                    || sq.top.is_some()
                    || !sq.group_by.is_empty()
                    || sq.group_by_sets.is_some()
                    || sq.having.is_some()
                    || !sq.window_defs.is_empty()
                    || sq.from.len() != 1
                    || !sq.from[0].joins.is_empty()
                    || sq.projection.len() != 1
                {
                    return None;
                }
                let SelectItem::Expr {
                    expr: inner_proj, ..
                } = &sq.projection[0]
                else {
                    return None;
                };
                if !expr_is_supported(inner_proj) || expr_contains_agg(inner_proj) {
                    return None;
                }
                let ext_sub = extract_rel_from_factor(&sq.from[0].factor, conn, vars)?;
                let orig_sub_alias = ext_sub.alias.to_ascii_lowercase();
                let sub_idx = rels.len();
                let sub_alias_low = format!("__sub_{sub_idx}");
                used_aliases.insert(sub_alias_low.clone());

                let sub_stats = load_or_estimate_table_stats(conn, &ext_sub.table_meta).ok()?;
                let mut sub_indexes =
                    load_table_indexes(conn, ext_sub.table_meta.object_id).unwrap_or_default();
                if !sub_indexes.iter().any(|ix| ix.is_primary_key) {
                    let pk_cols: Vec<String> = ext_sub
                        .table_meta
                        .columns
                        .iter()
                        .filter(|c| c.is_primary_key)
                        .map(|c| c.name.clone())
                        .collect();
                    if !pk_cols.is_empty() {
                        sub_indexes.push(IndexMeta {
                            object_id: ext_sub.table_meta.object_id,
                            index_id: 1,
                            name: format!("PK_{}", ext_sub.table_meta.table_name),
                            is_unique: true,
                            is_primary_key: true,
                            columns: pk_cols,
                        });
                    }
                }
                let mut sub_rel = RelScanSpec {
                    rel_idx: sub_idx,
                    display_name: format!(
                        "{}.{}",
                        ext_sub.table_meta.schema_name, ext_sub.table_meta.table_name
                    ),
                    table_meta: ext_sub.table_meta,
                    alias: sub_alias_low.clone(),
                    alias_lower: sub_alias_low,
                    stats: sub_stats,
                    indexes: sub_indexes,
                    needed_cols: Vec::new(),
                    col_alias_map: ext_sub.col_alias_map,
                    base_filters: Vec::new(),
                    selectivity: 1.0,
                };

                let mut sub_local_conjs = Vec::new();
                if let Some(dw) = ext_sub.derived_where {
                    if !expr_is_supported(&dw) {
                        return None;
                    }
                    let res = resolve_subquery_expr(&dw, &sub_rel, &orig_sub_alias, &[])?;
                    split_conjuncts(&res, &mut sub_local_conjs);
                }
                if let Some(sw) = &sq.where_clause {
                    if !expr_is_supported(sw) {
                        return None;
                    }
                    // Reject correlated predicates inside IN (let SQLite handle correlated IN)
                    let res = resolve_subquery_expr(sw, &sub_rel, &orig_sub_alias, &[])?;
                    split_conjuncts(&res, &mut sub_local_conjs);
                }

                let inner_can =
                    resolve_subquery_expr(inner_proj, &sub_rel, &orig_sub_alias, &[])?;

                // PG 19 commit 383eb21eb: only convert NOT IN to ANTI JOIN when BOTH sides proven NOT NULL!
                if negated {
                    let sub_slice = std::slice::from_ref(&sub_rel);
                    if can_expr_be_null(&outer_expr, &rels[..orig_rel_count], &raw_where_plain)
                        || can_expr_be_null(&inner_can, sub_slice, &sub_local_conjs)
                    {
                        return None;
                    }
                }

                sub_rel.base_filters.extend(sub_local_conjs);
                let mut touched_outer = HashSet::new();
                let mut tmp_ref = vec![HashSet::new(); orig_rel_count];
                let outer_can =
                    resolve_and_canonicalize_expr(&outer_expr, &rels[..orig_rel_count], &mut tmp_ref)?;
                collect_expr_rel_indices(&outer_can, &rels[..orig_rel_count], &mut touched_outer);
                let syn_lhs = if touched_outer.is_empty() {
                    1usize
                } else {
                    touched_outer.iter().fold(0usize, |m, &ri| m | (1 << ri))
                };

                rels.push(sub_rel);
                raw_joins.push(RawJoinInput {
                    syn_lhs,
                    right_rel: sub_idx,
                    join_op: if negated { JoinOp::Anti } else { JoinOp::Semi },
                    hint: None,
                    on_expr: Some(Expr::BinaryOp {
                        op: BinaryOp::Eq,
                        left: Box::new(outer_can),
                        right: Box::new(inner_can),
                    }),
                });
            }
            Expr::Exists { subquery, negated } => {
                if !subquery.ctes.is_empty()
                    || !subquery.order_by.is_empty()
                    || subquery.offset.is_some()
                    || subquery.fetch.is_some()
                {
                    return None;
                }
                let SetExpr::Query(sq) = &subquery.body else {
                    return None;
                };
                if sq.distinct
                    || sq.top.is_some()
                    || !sq.group_by.is_empty()
                    || sq.group_by_sets.is_some()
                    || sq.having.is_some()
                    || !sq.window_defs.is_empty()
                    || sq.from.len() != 1
                    || !sq.from[0].joins.is_empty()
                {
                    return None;
                }
                let ext_sub = extract_rel_from_factor(&sq.from[0].factor, conn, vars)?;
                let orig_sub_alias = ext_sub.alias.to_ascii_lowercase();
                let sub_idx = rels.len();
                let sub_alias_low = format!("__sub_{sub_idx}");
                used_aliases.insert(sub_alias_low.clone());

                let sub_stats = load_or_estimate_table_stats(conn, &ext_sub.table_meta).ok()?;
                let mut sub_indexes =
                    load_table_indexes(conn, ext_sub.table_meta.object_id).unwrap_or_default();
                if !sub_indexes.iter().any(|ix| ix.is_primary_key) {
                    let pk_cols: Vec<String> = ext_sub
                        .table_meta
                        .columns
                        .iter()
                        .filter(|c| c.is_primary_key)
                        .map(|c| c.name.clone())
                        .collect();
                    if !pk_cols.is_empty() {
                        sub_indexes.push(IndexMeta {
                            object_id: ext_sub.table_meta.object_id,
                            index_id: 1,
                            name: format!("PK_{}", ext_sub.table_meta.table_name),
                            is_unique: true,
                            is_primary_key: true,
                            columns: pk_cols,
                        });
                    }
                }
                let mut sub_rel = RelScanSpec {
                    rel_idx: sub_idx,
                    display_name: format!(
                        "{}.{}",
                        ext_sub.table_meta.schema_name, ext_sub.table_meta.table_name
                    ),
                    table_meta: ext_sub.table_meta,
                    alias: sub_alias_low.clone(),
                    alias_lower: sub_alias_low.clone(),
                    stats: sub_stats,
                    indexes: sub_indexes,
                    needed_cols: Vec::new(),
                    col_alias_map: ext_sub.col_alias_map,
                    base_filters: Vec::new(),
                    selectivity: 1.0,
                };

                let mut corr_preds = Vec::new();
                let mut has_corr_eq = false;
                let mut touched_outer = HashSet::new();

                if let Some(dw) = ext_sub.derived_where {
                    if !expr_is_supported(&dw) {
                        return None;
                    }
                    let res = resolve_subquery_expr(&dw, &sub_rel, &orig_sub_alias, &[])?;
                    split_conjuncts(&res, &mut sub_rel.base_filters);
                }

                let sw = sq.where_clause.as_ref()?;
                if !expr_is_supported(sw) {
                    return None;
                }
                let mut sw_conjs = Vec::new();
                split_conjuncts(sw, &mut sw_conjs);
                for c in sw_conjs {
                    let res = resolve_subquery_expr(
                        &c,
                        &sub_rel,
                        &orig_sub_alias,
                        &rels[..orig_rel_count],
                    )?;
                    let touches_sub = expr_touches_alias_lower(&res, &sub_alias_low);
                    let mut outer_hits = HashSet::new();
                    collect_expr_rel_indices(&res, &rels[..orig_rel_count], &mut outer_hits);
                    if touches_sub && outer_hits.is_empty() {
                        sub_rel.base_filters.push(res);
                    } else if touches_sub && !outer_hits.is_empty() {
                        if let Expr::BinaryOp {
                            op: BinaryOp::Eq,
                            left,
                            right,
                        } = &res
                            && extract_col_ref(left).is_some()
                            && extract_col_ref(right).is_some()
                        {
                            has_corr_eq = true;
                        }
                        touched_outer.extend(outer_hits);
                        corr_preds.push(res);
                    } else {
                        // Outer-only correlated constant inside EXISTS -> fallback cleanly
                        return None;
                    }
                }
                if !has_corr_eq {
                    return None;
                }

                let on_expr = combine_conjuncts(corr_preds)?;
                let syn_lhs = touched_outer.iter().fold(0usize, |m, &ri| m | (1 << ri));
                rels.push(sub_rel);
                raw_joins.push(RawJoinInput {
                    syn_lhs,
                    right_rel: sub_idx,
                    join_op: if negated { JoinOp::Anti } else { JoinOp::Semi },
                    hint: None,
                    on_expr: Some(on_expr),
                });
            }
            _ => return None,
        }
    }

    // Threshold check for single-table aggregates without joins/sublinks/hints/showplan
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
        let can = resolve_and_canonicalize_expr(
            &dw,
            &rels[rel_idx..=rel_idx],
            &mut referenced_cols[rel_idx..=rel_idx],
        )
        .or_else(|| resolve_and_canonicalize_expr(&dw, &rels, &mut referenced_cols))?;
        split_conjuncts(&can, &mut rels[rel_idx].base_filters);
    }

    // Resolve projection, group_by, having, order_by, WHERE, and JOIN ON
    let mut group_by_can = Vec::with_capacity(q.group_by.len());
    let mut group_by_metas = Vec::with_capacity(q.group_by.len());
    for (gi, gb) in q.group_by.iter().enumerate() {
        let can = resolve_and_canonicalize_expr(gb, &rels[..orig_rel_count], &mut referenced_cols)?;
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
    let mut project_items = expand_select_items(
        &q.projection,
        &rels,
        orig_rel_count,
        has_agg,
        &group_by_can,
        &mut aggs,
        &mut referenced_cols,
    )?;

    let mut having_can = match &q.having {
        Some(h) => {
            let c = resolve_and_canonicalize_expr(h, &rels[..orig_rel_count], &mut referenced_cols)?;
            Some(rewrite_expr_with_aggs(&c, &rels, &group_by_can, &mut aggs))
        }
        None => None,
    };

    let proj_alias_map: HashMap<String, Expr> = q
        .projection
        .iter()
        .zip(project_items.iter())
        .filter_map(|(raw, (eval_e, cm))| {
            if let SelectItem::Expr {
                alias: Some(a), ..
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
            let c = resolve_and_canonicalize_expr(
                &ob.expr,
                &rels[..orig_rel_count],
                &mut referenced_cols,
            )?;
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

    // Resolve all plain WHERE conjuncts
    let mut where_conjs: Vec<Expr> = Vec::with_capacity(raw_where_plain.len());
    for wc in &raw_where_plain {
        let w_can = resolve_and_canonicalize_expr(wc, &rels[..orig_rel_count], &mut referenced_cols)?;
        split_conjuncts(&w_can, &mut where_conjs);
    }

    // Resolve all JOIN ON clauses into canonical expressions
    let mut raw_join_ons: Vec<Vec<Expr>> = Vec::with_capacity(raw_joins.len());
    for rj in &raw_joins {
        let mut on_conjs = Vec::new();
        if let Some(on) = &rj.on_expr {
            let on_can = resolve_and_canonicalize_expr(on, &rels, &mut referenced_cols)?;
            split_conjuncts(&on_can, &mut on_conjs);
        }
        raw_join_ons.push(on_conjs);
    }

    // PG 19 `prepjointree.c` #3: Outer Join Strength Reduction
    // (`LEFT -> INNER`, `RIGHT -> INNER`, `FULL -> LEFT/RIGHT/INNER`, `LEFT -> AntiNullPad`)
    for _pass in 0..2 {
        let mut changed_oj = false;
        for (ji, rj) in raw_joins.iter_mut().enumerate() {
            let r_idx = rj.right_rel;
            let lhs_mask = rj.syn_lhs;
            match rj.join_op {
                JoinOp::Left => {
                    if where_conjs
                        .iter()
                        .any(|w| expr_is_strict_for_rel(w, r_idx, &rels))
                    {
                        rj.join_op = JoinOp::Inner;
                        changed_oj = true;
                    } else if let Some(null_pos) = where_conjs.iter().position(|w| {
                        expr_is_anti_null_check(w, r_idx, &rels)
                    }) {
                        let r_alias = &rels[r_idx].alias_lower;
                        let other_where = where_conjs
                            .iter()
                            .enumerate()
                            .any(|(idx, w)| idx != null_pos && expr_touches_alias_lower(w, r_alias));
                        let other_joins = raw_join_ons.iter().enumerate().any(|(o_ji, conjs)| {
                            o_ji != ji && conjs.iter().any(|c| expr_touches_alias_lower(c, r_alias))
                        });
                        if !other_where && !other_joins {
                            rj.join_op = JoinOp::AntiNullPad;
                            where_conjs.remove(null_pos);
                            changed_oj = true;
                        }
                    }
                }
                JoinOp::Right => {
                    let strict_lhs = (0..rels.len()).any(|li| {
                        (lhs_mask & (1 << li)) != 0
                            && where_conjs.iter().any(|w| expr_is_strict_for_rel(w, li, &rels))
                    });
                    if strict_lhs {
                        rj.join_op = JoinOp::Inner;
                        changed_oj = true;
                    }
                }
                JoinOp::Full => {
                    let strict_lhs = (0..rels.len()).any(|li| {
                        (lhs_mask & (1 << li)) != 0
                            && where_conjs.iter().any(|w| expr_is_strict_for_rel(w, li, &rels))
                    });
                    let strict_rhs = where_conjs
                        .iter()
                        .any(|w| expr_is_strict_for_rel(w, r_idx, &rels));
                    match (strict_lhs, strict_rhs) {
                        (true, true) => {
                            rj.join_op = JoinOp::Inner;
                            changed_oj = true;
                        }
                        (false, true) => {
                            rj.join_op = JoinOp::Right;
                            changed_oj = true;
                        }
                        (true, false) => {
                            rj.join_op = JoinOp::Left;
                            changed_oj = true;
                        }
                        (false, false) => {}
                    }
                }
                _ => {}
            }
        }
        if !changed_oj {
            break;
        }
    }

    // Compute nullable relation set after outer-join strength reduction
    let compute_nullable_rels = |joins: &[RawJoinInput], n_rels: usize| -> HashSet<usize> {
        let mut nulls = HashSet::new();
        for j in joins {
            match j.join_op {
                JoinOp::Left | JoinOp::AntiNullPad => {
                    nulls.insert(j.right_rel);
                }
                JoinOp::Right => {
                    for li in 0..n_rels {
                        if (j.syn_lhs & (1 << li)) != 0 {
                            nulls.insert(li);
                        }
                    }
                }
                JoinOp::Full => {
                    nulls.insert(j.right_rel);
                    for li in 0..n_rels {
                        if (j.syn_lhs & (1 << li)) != 0 {
                            nulls.insert(li);
                        }
                    }
                }
                JoinOp::Inner | JoinOp::Cross | JoinOp::Semi | JoinOp::Anti => {}
            }
        }
        nulls
    };
    let mut nullable_rels = compute_nullable_rels(&raw_joins, rels.len());

    // PG 19 `clauses.c` #5: `NOT NULL` constant folding (`IS DISTINCT FROM`, `IS NULL`, `COALESCE`)
    let non_null_checker = |e: &Expr| -> bool {
        match e {
            Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::String { .. } | Expr::Binary(_) => true,
            Expr::CompoundIdent(parts) if parts.len() == 2 => rels
                .iter()
                .position(|r| r.alias_lower == parts[0])
                .is_some_and(|ri| {
                    !nullable_rels.contains(&ri) && !can_expr_be_null(e, &rels[ri..=ri], &[])
                }),
            _ => false,
        }
    };
    let mut simplified_where = Vec::with_capacity(where_conjs.len());
    for wc in where_conjs {
        let sw = simplify_expr_with_nullability(&wc, &non_null_checker);
        if matches!(sw, Expr::Bool(true)) {
            continue;
        }
        split_conjuncts(&sw, &mut simplified_where);
    }
    where_conjs = simplified_where;
    for conjs in &mut raw_join_ons {
        for c in conjs.iter_mut() {
            *c = simplify_expr_with_nullability(c, &non_null_checker);
        }
    }
    for (pe, _) in &mut project_items {
        *pe = simplify_expr_with_nullability(pe, &non_null_checker);
    }
    if let Some(h) = having_can {
        having_can = Some(simplify_expr_with_nullability(&h, &non_null_checker));
    }

    // PG 19 `analyzejoins.c` #6: Useless Outer Join Elimination & Self-Join Elimination (SJE)
    let mut active = vec![true; rels.len()];
    let mut active_edge = vec![true; raw_joins.len()];

    loop {
        let mut eliminated = false;
        for ji in 0..raw_joins.len() {
            if !active_edge[ji] || !matches!(raw_joins[ji].join_op, JoinOp::Left) {
                continue;
            }
            let r_idx = raw_joins[ji].right_rel;
            let r_alias = &rels[r_idx].alias_lower;
            // Must not be referenced in any output, filter, or other join
            let used_elsewhere = project_items.iter().any(|(e, _)| expr_touches_alias_lower(e, r_alias))
                || where_conjs.iter().any(|e| expr_touches_alias_lower(e, r_alias))
                || group_by_can.iter().any(|e| expr_touches_alias_lower(e, r_alias))
                || having_can.as_ref().is_some_and(|e| expr_touches_alias_lower(e, r_alias))
                || order_by_can.iter().any(|o| expr_touches_alias_lower(&o.expr, r_alias))
                || raw_join_ons.iter().enumerate().any(|(oji, conjs)| {
                    oji != ji
                        && active_edge[oji]
                        && conjs.iter().any(|e| expr_touches_alias_lower(e, r_alias))
                })
                || raw_joins.iter().enumerate().any(|(oji, rj)| {
                    oji != ji && active_edge[oji] && (rj.syn_lhs & (1 << r_idx)) != 0
                });
            if used_elsewhere {
                continue;
            }
            // Collect RHS equality columns from this LEFT JOIN's ON clause
            let mut rhs_eq_cols = Vec::new();
            for c in &raw_join_ons[ji] {
                if let Expr::BinaryOp {
                    op: BinaryOp::Eq,
                    left,
                    right,
                } = c
                    && let (Some((Some(la), lc)), Some((Some(ra), rc))) =
                        (extract_col_ref(left), extract_col_ref(right))
                    && !la.eq_ignore_ascii_case(&ra)
                {
                    if la.eq_ignore_ascii_case(r_alias) {
                        rhs_eq_cols.push(lc.to_ascii_lowercase());
                    } else if ra.eq_ignore_ascii_case(r_alias) {
                        rhs_eq_cols.push(rc.to_ascii_lowercase());
                    }
                }
            }
            if rel_is_unique_on_cols(&rels[r_idx], &rhs_eq_cols) {
                active_edge[ji] = false;
                active[r_idx] = false;
                eliminated = true;
            }
        }
        if !eliminated {
            break;
        }
    }

    // Self-Join Elimination (SJE): remove redundant self-joins on matching PK/UNIQUE NOT NULL columns
    let all_surviving_inner = raw_joins
        .iter()
        .enumerate()
        .filter(|(ji, _)| active_edge[*ji])
        .all(|(_, rj)| matches!(rj.join_op, JoinOp::Inner | JoinOp::Cross));
    if all_surviving_inner {
        loop {
            let mut merged_one = false;
            for ji in 0..raw_joins.len() {
                if !active_edge[ji] || raw_joins[ji].join_op != JoinOp::Inner {
                    continue;
                }
                let r_idx = raw_joins[ji].right_rel;
                if !active[r_idx] {
                    continue;
                }
                let r_alias = rels[r_idx].alias_lower.clone();

                // Check if ON equates r_idx with a single active left rel `l_idx` of the SAME table on PK/UNIQUE NOT NULL
                let mut paired_l: Option<usize> = None;
                let mut same_col_pairs: Vec<String> = Vec::new();
                let mut simple_eqs_only = !raw_join_ons[ji].is_empty();
                for c in &raw_join_ons[ji] {
                    if let Expr::BinaryOp {
                        op: BinaryOp::Eq,
                        left,
                        right,
                    } = c
                        && let (Some((Some(la), lc)), Some((Some(ra), rc))) =
                            (extract_col_ref(left), extract_col_ref(right))
                        && lc.eq_ignore_ascii_case(&rc)
                    {
                        let other_alias = if la.eq_ignore_ascii_case(&r_alias) {
                            ra.to_ascii_lowercase()
                        } else if ra.eq_ignore_ascii_case(&r_alias) {
                            la.to_ascii_lowercase()
                        } else {
                            simple_eqs_only = false;
                            break;
                        };
                        if let Some(li) = rels
                            .iter()
                            .position(|r| r.alias_lower == other_alias && active[r.rel_idx])
                            && li != r_idx
                        {
                            if paired_l.is_none_or(|p| p == li) {
                                paired_l = Some(li);
                                same_col_pairs.push(lc.to_ascii_lowercase());
                            } else {
                                simple_eqs_only = false;
                                break;
                            }
                        } else {
                            simple_eqs_only = false;
                            break;
                        }
                    } else {
                        simple_eqs_only = false;
                        break;
                    }
                }
                if let Some(l_idx) = paired_l
                    && simple_eqs_only
                    && rels[l_idx].table_meta.object_id == rels[r_idx].table_meta.object_id
                    && rels[l_idx].table_meta.schema_name == rels[r_idx].table_meta.schema_name
                    && rels[r_idx].indexes.iter().any(|ix| {
                        (ix.is_primary_key || ix.is_unique)
                            && !ix.columns.is_empty()
                            && ix.columns.iter().all(|ic| {
                                same_col_pairs.iter().any(|sc| sc.eq_ignore_ascii_case(ic))
                                    && rels[r_idx]
                                        .table_meta
                                        .columns
                                        .iter()
                                        .find(|c| c.name.eq_ignore_ascii_case(ic))
                                        .is_some_and(|c| !c.nullable || c.is_primary_key)
                            })
                    })
                {
                    let l_alias = rels[l_idx].alias_lower.clone();
                    for (pe, _) in &mut project_items {
                        *pe = rebind_alias_lower_in_expr(pe, &r_alias, &l_alias);
                    }
                    for w in &mut where_conjs {
                        *w = rebind_alias_lower_in_expr(w, &r_alias, &l_alias);
                    }
                    for gb in &mut group_by_can {
                        *gb = rebind_alias_lower_in_expr(gb, &r_alias, &l_alias);
                    }
                    for gm in &mut group_by_metas {
                        if gm.rel_idx == r_idx {
                            gm.rel_idx = l_idx;
                            gm.alias_lower = l_alias.clone();
                        }
                    }
                    if let Some(h) = &mut having_can {
                        *h = rebind_alias_lower_in_expr(h, &r_alias, &l_alias);
                    }
                    for ob in &mut order_by_can {
                        ob.expr = rebind_alias_lower_in_expr(&ob.expr, &r_alias, &l_alias);
                    }
                    for agg in &mut aggs {
                        match &mut agg.kind {
                            AggFuncKind::CountExpr(e)
                            | AggFuncKind::CountDistinct(e)
                            | AggFuncKind::Sum(e)
                            | AggFuncKind::Avg(e)
                            | AggFuncKind::Min(e)
                            | AggFuncKind::Max(e) => {
                                *e = rebind_alias_lower_in_expr(e, &r_alias, &l_alias);
                            }
                            AggFuncKind::CountStar | AggFuncKind::CombineAvg { .. } => {}
                        }
                    }
                    for (oji, conjs) in raw_join_ons.iter_mut().enumerate() {
                        if oji != ji && active_edge[oji] {
                            for c in conjs.iter_mut() {
                                *c = rebind_alias_lower_in_expr(c, &r_alias, &l_alias);
                            }
                        }
                    }
                    let extra_filters: Vec<Expr> = rels[r_idx]
                        .base_filters
                        .iter()
                        .map(|f| rebind_alias_lower_in_expr(f, &r_alias, &l_alias))
                        .collect();
                    for f in extra_filters {
                        if !rels[l_idx].base_filters.contains(&f) {
                            rels[l_idx].base_filters.push(f);
                        }
                    }
                    active_edge[ji] = false;
                    active[r_idx] = false;
                    merged_one = true;
                }
            }
            if !merged_one {
                break;
            }
        }
    }

    // Compact surviving active relations to contiguous indices 0..m
    let mut old_to_new: Vec<Option<usize>> = vec![None; rels.len()];
    let mut new_rels: Vec<RelScanSpec> = Vec::new();
    for (old_i, mut r) in rels.into_iter().enumerate() {
        if active[old_i] {
            let new_i = new_rels.len();
            old_to_new[old_i] = Some(new_i);
            r.rel_idx = new_i;
            new_rels.push(r);
        }
    }
    rels = new_rels;
    for gm in &mut group_by_metas {
        if gm.rel_idx != usize::MAX {
            gm.rel_idx = old_to_new.get(gm.rel_idx).and_then(|x| *x).unwrap_or(usize::MAX);
        }
    }

    // Remap surviving raw_joins into compacted indices
    let mut compacted_joins: Vec<(RawJoinInput, Vec<Expr>)> = Vec::new();
    for (ji, mut rj) in raw_joins.into_iter().enumerate() {
        if !active_edge[ji] {
            continue;
        }
        let Some(new_r) = old_to_new[rj.right_rel] else {
            continue;
        };
        let mut new_lhs = 0usize;
        for (old_k, mapped) in old_to_new.iter().enumerate() {
            if let Some(nk) = mapped
                && (rj.syn_lhs & (1 << old_k)) != 0
            {
                new_lhs |= 1 << nk;
            }
        }
        rj.right_rel = new_r;
        rj.syn_lhs = new_lhs;
        compacted_joins.push((rj, std::mem::take(&mut raw_join_ons[ji])));
    }

    // Recompute referenced_cols cleanly from surviving expressions
    referenced_cols = vec![HashSet::new(); rels.len()];
    for (e, _) in &project_items {
        collect_all_expr_refs(e, &rels, &mut referenced_cols);
    }
    for gb in &group_by_can {
        collect_all_expr_refs(gb, &rels, &mut referenced_cols);
    }
    if let Some(h) = &having_can {
        collect_all_expr_refs(h, &rels, &mut referenced_cols);
    }
    for ob in &order_by_can {
        collect_all_expr_refs(&ob.expr, &rels, &mut referenced_cols);
    }
    for w in &where_conjs {
        collect_all_expr_refs(w, &rels, &mut referenced_cols);
    }
    for r in &rels {
        for f in &r.base_filters {
            collect_all_expr_refs(f, &rels, &mut referenced_cols);
        }
    }
    for (_, on_conjs) in &compacted_joins {
        for c in on_conjs {
            collect_all_expr_refs(c, &rels, &mut referenced_cols);
        }
    }
    for agg in &aggs {
        match &agg.kind {
            AggFuncKind::CountExpr(e)
            | AggFuncKind::CountDistinct(e)
            | AggFuncKind::Sum(e)
            | AggFuncKind::Avg(e)
            | AggFuncKind::Min(e)
            | AggFuncKind::Max(e) => collect_all_expr_refs(e, &rels, &mut referenced_cols),
            AggFuncKind::CountStar | AggFuncKind::CombineAvg { .. } => {}
        }
    }

    // Recompute nullable_rels over compacted joins
    nullable_rels = HashSet::new();
    for (rj, _) in &compacted_joins {
        match rj.join_op {
            JoinOp::Left | JoinOp::AntiNullPad => {
                nullable_rels.insert(rj.right_rel);
            }
            JoinOp::Right => {
                for li in 0..rels.len() {
                    if (rj.syn_lhs & (1 << li)) != 0 {
                        nullable_rels.insert(li);
                    }
                }
            }
            JoinOp::Full => {
                nullable_rels.insert(rj.right_rel);
                for li in 0..rels.len() {
                    if (rj.syn_lhs & (1 << li)) != 0 {
                        nullable_rels.insert(li);
                    }
                }
            }
            JoinOp::Inner | JoinOp::Cross | JoinOp::Semi | JoinOp::Anti => {}
        }
    }

    // Build EquivalenceSet and partition WHERE / JOIN ON conjuncts
    let mut equiv = EquivalenceSet::new();
    let mut residual_where_multi: Vec<Expr> = Vec::new();
    let all_inner = compacted_joins
        .iter()
        .all(|(j, _)| matches!(j.join_op, JoinOp::Inner | JoinOp::Cross));

    for c in where_conjs {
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
            && !nullable_rels.contains(&ri)
            && !nullable_rels.contains(&rj)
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

    let mut join_edges: Vec<JoinEdge> = Vec::with_capacity(compacted_joins.len());
    let mut special_joins: Vec<SpecialJoinInfo> = Vec::new();
    let mut all_inner_eq_pairs: Vec<(usize, String, usize, String)> = Vec::new();
    let mut all_inner_extra_preds: Vec<Expr> = Vec::new();

    for (rj, on_conjs) in compacted_joins {
        let mut eq_keys = Vec::new();
        let mut extra_preds = Vec::new();
        for c in on_conjs {
            if let Expr::BinaryOp {
                op: BinaryOp::Eq,
                left,
                right,
            } = &c
                && let (Some((Some(la), lc)), Some((Some(ra), rc))) =
                    (extract_col_ref(left), extract_col_ref(right))
                && let (Some(ri), Some(rj_idx)) = (
                    rels.iter().position(|r| r.alias_lower == la.to_ascii_lowercase()),
                    rels.iter().position(|r| r.alias_lower == ra.to_ascii_lowercase()),
                )
                && ri != rj_idx
            {
                let pair = (ri, lc.to_ascii_lowercase(), rj_idx, rc.to_ascii_lowercase());
                eq_keys.push(pair.clone());
                if matches!(rj.join_op, JoinOp::Inner) {
                    equiv.add_equality(
                        EquivMember {
                            rel_idx: ri,
                            rel_alias: rels[ri].alias_lower.clone(),
                            col_name: pair.1.clone(),
                        },
                        EquivMember {
                            rel_idx: rj_idx,
                            rel_alias: rels[rj_idx].alias_lower.clone(),
                            col_name: pair.3.clone(),
                        },
                    );
                    all_inner_eq_pairs.push(pair);
                }
            } else if matches!(rj.join_op, JoinOp::Inner | JoinOp::Cross) {
                let mut touched = HashSet::new();
                collect_expr_rel_indices(&c, &rels, &mut touched);
                if touched.len() == 1 {
                    let idx = *touched.iter().next().unwrap();
                    if !nullable_rels.contains(&idx) {
                        rels[idx].base_filters.push(c);
                    } else {
                        all_inner_extra_preds.push(c);
                    }
                } else {
                    all_inner_extra_preds.push(c);
                }
            } else {
                extra_preds.push(c);
            }
        }

        if !matches!(rj.join_op, JoinOp::Inner | JoinOp::Cross) {
            // Canonicalize JoinOp::Right into JoinOp::Left inside DP (swap syn_lhs/syn_rhs)
            let (canon_op, syn_lhs, syn_rhs) = if rj.join_op == JoinOp::Right {
                (JoinOp::Left, 1usize << rj.right_rel, rj.syn_lhs)
            } else {
                (rj.join_op, rj.syn_lhs, 1usize << rj.right_rel)
            };
            // Minimal LHS = relations actually referenced in this outer join's clauses (if subset of syn_lhs),
            // allowing Identity 1/2 reordering across INNER/LEFT joins!
            let mut needed_lhs = 0usize;
            for &(ri, _, rj_i, _) in &eq_keys {
                if (syn_lhs & (1 << ri)) != 0 {
                    needed_lhs |= 1 << ri;
                }
                if (syn_lhs & (1 << rj_i)) != 0 {
                    needed_lhs |= 1 << rj_i;
                }
            }
            for ep in &extra_preds {
                let mut t = HashSet::new();
                collect_expr_rel_indices(ep, &rels, &mut t);
                for ri in t {
                    if (syn_lhs & (1 << ri)) != 0 {
                        needed_lhs |= 1 << ri;
                    }
                }
            }
            let min_lhs = if needed_lhs != 0 && canon_op != JoinOp::Full {
                needed_lhs
            } else {
                syn_lhs
            };
            special_joins.push(SpecialJoinInfo {
                min_lhs,
                min_rhs: syn_rhs,
                syn_lhs,
                syn_rhs,
                join_op: canon_op,
                hint: rj.hint,
                eq_pairs: eq_keys.clone(),
                extra_preds: extra_preds.clone(),
            });
        }

        join_edges.push(JoinEdge {
            right_rel: rj.right_rel,
            join_op: rj.join_op,
            hint: rj.hint,
            eq_keys,
            extra_preds,
        });
    }

    // Propagate EquivalenceSet inferred constants + transitive join edges on non-nullable rels
    for (rel_idx, pred) in equiv.implied_const_filters() {
        if !nullable_rels.contains(&rel_idx) && !rels[rel_idx].base_filters.contains(&pred) {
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
        if !nullable_rels.contains(&a.rel_idx) && !nullable_rels.contains(&b.rel_idx) {
            let pair = (a.rel_idx, a.col_name, b.rel_idx, b.col_name);
            let rev = (pair.2, pair.3.clone(), pair.0, pair.1.clone());
            if !all_inner_eq_pairs.contains(&pair) && !all_inner_eq_pairs.contains(&rev) {
                all_inner_eq_pairs.push(pair);
            }
        }
    }
    if all_inner {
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
        if referenced_cols[i].is_empty()
            && let Some(first_col) = r
                .table_meta
                .columns
                .iter()
                .find(|c| c.is_primary_key && !c.is_computed)
                .or_else(|| r.table_meta.columns.iter().find(|c| !c.is_computed))
        {
            referenced_cols[i].insert(first_col.name.to_ascii_lowercase());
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

    // PG 19 `planagg.c` #9: Fast-path MIN/MAX index optimization for single-table scalar aggregates
    if rels.len() == 1
        && has_agg
        && group_by_can.is_empty()
        && having_can.is_none()
        && residual_where_multi.is_empty()
        && !q.distinct
        && order_by_can.is_empty()
        && let Some(minmax_plan) = try_build_minmax_index_agg(&rels[0], &aggs)
    {
        let c = minmax_plan.cost();
        let final_plan = PhysicalPlan::Project {
            child: Box::new(minmax_plan),
            items: project_items,
            est_rows: 1.0,
            cost: Cost {
                startup: c.startup,
                total: c.total + CPU_OPERATOR_COST,
                rows: 1.0,
            },
        };
        return Some((final_plan, rels));
    }

    // Build single-relation access paths
    let n = rels.len();
    let mut base_paths: Vec<Vec<PhysicalPlan>> = Vec::with_capacity(n);
    for r in &rels {
        base_paths.push(build_single_rel_paths(r, vars, cfg));
    }
    let cheapest_base: Vec<PhysicalPlan> = base_paths.iter().map(|v| v[0].clone()).collect();
    let global_hint = sel
        .query_hints
        .join_hint
        .or_else(|| join_edges.iter().find_map(|e| e.hint));

    // PG 19 Join Search: unified bitmask DP for n <= 10, deterministic greedy + GEQO for n > 10
    let root_paths: Vec<PhysicalPlan> = if n == 1 {
        base_paths.remove(0)
    } else if !sel.query_hints.force_order && n <= 10 {
        let mut dp: HashMap<usize, Vec<PhysicalPlan>> = HashMap::new();
        for (i, p) in base_paths.into_iter().enumerate() {
            dp.insert(1usize << i, p);
        }

        for level in 2..=n {
            for mask in 1usize..(1usize << n) {
                if mask.count_ones() as usize != level {
                    continue;
                }
                let mut subset_paths: Vec<PhysicalPlan> = Vec::new();
                let mut connected_found = false;
                let mut sub = (mask - 1) & mask;
                let mut splits = Vec::new();
                while sub > 0 {
                    let other = mask ^ sub;
                    if other > 0
                        && let Some((legal_op, sj_opt)) =
                            join_is_legal_for_dp(sub, other, &special_joins)
                    {
                        let (eq_exprs, eq_pairs, extra_p, eff_op, eff_hint) = match sj_opt {
                            Some(sji) => {
                                let sj = &special_joins[sji];
                                let (ex, pr) = mask_eq_keys(sub, other, &sj.eq_pairs, &rels);
                                (ex, pr, sj.extra_preds.as_slice(), legal_op, sj.hint.or(global_hint))
                            }
                            None => {
                                let (ex, pr) =
                                    mask_eq_keys(sub, other, &all_inner_eq_pairs, &rels);
                                let jop = if pr.is_empty() { JoinOp::Cross } else { JoinOp::Inner };
                                (ex, pr, [].as_slice(), jop, global_hint)
                            }
                        };
                        if !eq_pairs.is_empty() || sj_opt.is_some() {
                            connected_found = true;
                        }
                        splits.push((sub, other, eq_exprs, eq_pairs, extra_p, eff_op, eff_hint, sj_opt.is_some()));
                    }
                    sub = (sub - 1) & mask;
                }

                for (lm, rm, eq_exprs, eq_pairs, extra_p, jop, eff_hint, is_special) in splits {
                    if connected_found && eq_pairs.is_empty() && !is_special {
                        continue;
                    }
                    let Some(l_list) = dp.get(&lm) else {
                        continue;
                    };
                    let Some(r_list) = dp.get(&rm) else {
                        continue;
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
                                eff_hint,
                                &eq_exprs,
                                &eq_pairs,
                                extra_p,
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
    } else if !sel.query_hints.force_order {
        geqo_join_search(
            &base_paths,
            &special_joins,
            &all_inner_eq_pairs,
            global_hint,
            &rels,
            cfg,
        )?
    } else {
        // Left-deep ordered plan preserving FORCE ORDER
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
            let extra_sort_cost = |p: &PhysicalPlan| -> f64 {
                if !can_elide_with_pk || pathkeys_satisfy(p.pathkeys(), &desired_pk) {
                    return 0.0;
                }
                let r = p.est_rows().max(1.0);
                let pref = pathkeys_prefix_len(p.pathkeys(), &desired_pk);
                if pref > 0 && pref < desired_pk.len() {
                    let grp_sz = (r / 16.0).max(2.0);
                    r * grp_sz.log2().max(1.0) * CPU_OPERATOR_COST * 1.5
                } else {
                    r * r.log2().max(1.0) * CPU_OPERATOR_COST * 2.0
                }
            };
            let ca = a.cost().total + extra_sort_cost(a);
            let cb = b.cost().total + extra_sort_cost(b);
            ca.total_cmp(&cb)
        })?;

    // Apply any residual cross-table filters (outside ON/equijoin)
    let mut all_residual = residual_where_multi;
    all_residual.extend(all_inner_extra_preds);
    let has_residual_preds = !all_residual.is_empty();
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

    // Aggregate stage (2-phase ParallelHashAggregate, competing with Eager Aggregation for star joins)
    if has_agg {
        let gb_pairs: Vec<(Expr, RowColMeta)> =
            group_by_can.into_iter().zip(group_by_metas).collect();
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
        let full_agg = PhysicalPlan::ParallelHashAggregate {
            child: Box::new(best_plan),
            stage: AggStage::Full,
            group_by: gb_pairs.clone(),
            aggs: aggs.clone(),
            having: having_can.clone(),
            workers: agg_workers,
            est_rows: est_groups,
            cost: Cost {
                startup,
                total: startup + est_groups * CPU_TUPLE_COST,
                rows: est_groups,
            },
        };
        let eager_opt = if !has_residual_preds
            && special_joins.is_empty()
            && rels.len() >= 2
            && !sel.query_hints.force_order
        {
            try_build_eager_agg_plan(
                &cheapest_base,
                &rels,
                &all_inner_eq_pairs,
                &gb_pairs,
                &aggs,
                having_can.as_ref(),
                global_hint,
                cfg,
            )
        } else {
            None
        };
        best_plan = match eager_opt {
            Some(ep) if ep.cost().total < full_agg.cost().total => ep,
            _ => full_agg,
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
        // Non-distinct: Sort / IncrementalSort / TopNHeapSort (or elide!) before Project
        let sort_already_satisfied = can_elide_with_pk && pathkeys_satisfy(best_plan.pathkeys(), &desired_pk);
        let presorted_prefix = if can_elide_with_pk {
            pathkeys_prefix_len(best_plan.pathkeys(), &desired_pk)
        } else {
            0
        };
        if !order_by_can.is_empty() && !sort_already_satisfied {
            let c = best_plan.cost();
            let r = best_plan.est_rows().max(1.0);
            if presorted_prefix > 0 && presorted_prefix < order_by_can.len() {
                let out_rows = eff_limit.map(|l| (l as f64).min(r)).unwrap_or(r);
                let grp_sz = (r / 16.0).max(2.0);
                let inc_c = r * grp_sz.log2().max(1.0) * CPU_OPERATOR_COST * 1.5;
                best_plan = PhysicalPlan::IncrementalSort {
                    child: Box::new(best_plan),
                    presorted_keys: presorted_prefix,
                    order_by: order_by_can,
                    limit: eff_limit,
                    offset: offset_val,
                    est_rows: out_rows,
                    cost: Cost {
                        startup: c.startup + grp_sz.log2().max(1.0) * CPU_OPERATOR_COST,
                        total: c.total + inc_c + out_rows * CPU_TUPLE_COST,
                        rows: out_rows,
                    },
                };
            } else if let Some(lim) = eff_limit {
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

pub fn will_intercept_select(
    sel: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
    cfg: PlannerConfig,
) -> bool {
    if !sel.xml_namespaces.is_empty() {
        return false;
    }
    let rw = rewrite_select(sel);
    let eff = rw.as_ref().unwrap_or(sel);
    build_plan_internal(eff, conn, vars, &cfg).is_some()
}

pub fn explain_select_plan(
    sel: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
    mut cfg: PlannerConfig,
) -> Option<PhysicalPlan> {
    if !sel.xml_namespaces.is_empty() {
        return None;
    }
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
    if !sel.xml_namespaces.is_empty() {
        return Ok(None);
    }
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
        PhysicalPlan::MinMaxIndexAgg { rel, targets, cost } => {
            let desc: Vec<String> = targets
                .iter()
                .map(|t| {
                    let kind = if t.is_max { "MAX" } else { "MIN" };
                    format!("{kind}({}) VIA [{}]", t.col_name, t.index_name)
                })
                .collect();
            out.push(format!(
                "{prefix}Index Seek(MinMax, OBJECT:({}), {}, EstRows=1, Cost={:.2})",
                rel.display_name,
                desc.join(", "),
                cost.total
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
            inner_unique,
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
            let iu = if *inner_unique { ", InnerUnique" } else { "" };
            out.push(format!(
                "{prefix}Hash Match({}{par}{mm}{iu}, EstRows={est_rows:.0}, Cost={:.2})",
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
            inner_unique,
            est_rows,
            cost,
            ..
        } => {
            let iu = if *inner_unique { ", InnerUnique" } else { "" };
            out.push(format!(
                "{prefix}Merge Join({}{iu}, EstRows={est_rows:.0}, Cost={:.2})",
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
            inner_unique,
            est_rows,
            cost,
            ..
        } => {
            let iu = if *inner_unique { ", InnerUnique" } else { "" };
            out.push(format!(
                "{prefix}Nested Loops({}{iu}, EstRows={est_rows:.0}, Cost={:.2})",
                join_type.as_str(),
                cost.total
            ));
            format_node_text(left, depth + 1, out);
            format_node_text(right, depth + 1, out);
        }
        PhysicalPlan::Memoize {
            child,
            inner_keys,
            max_entries,
            est_hit_ratio,
            est_rows,
            cost,
            ..
        } => {
            out.push(format!(
                "{prefix}Memoize(keys=[{}], max_entries={max_entries}, HitRatio={:.0}%, EstRows={est_rows:.0}, Cost={:.2})",
                inner_keys.join(", "),
                est_hit_ratio * 100.0,
                cost.total
            ));
            format_node_text(child, depth + 1, out);
        }
        PhysicalPlan::ParallelHashAggregate {
            child,
            stage,
            workers,
            est_rows,
            cost,
            ..
        } => {
            let stage_tag = match stage {
                AggStage::Full => "Aggregate",
                AggStage::EagerPartial => "Eager Partial Aggregate",
                AggStage::FinalCombine => "Final Combine Aggregate",
            };
            let op_name = if *workers > 1 {
                format!("Parallel Hash Match({stage_tag}, Workers={workers}")
            } else {
                format!("Hash Match({stage_tag}")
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
        PhysicalPlan::IncrementalSort {
            child,
            presorted_keys,
            limit,
            est_rows,
            cost,
            ..
        } => {
            let top_tag = limit.map(|l| format!(", TOP {l}")).unwrap_or_default();
            out.push(format!(
                "{prefix}Incremental Sort(presorted={presorted_keys}{top_tag}, EstRows={est_rows:.0}, Cost={:.2})",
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
        PhysicalPlan::MinMaxIndexAgg { .. } => ("Index Seek", "Top", 0, vec![]),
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
        PhysicalPlan::Memoize { child, .. } => ("Memoize", "Cache", 0, vec![child]),
        PhysicalPlan::ParallelHashAggregate {
            child,
            stage,
            workers,
            ..
        } => (
            "Hash Match",
            match stage {
                AggStage::Full => "Aggregate",
                AggStage::EagerPartial => "Partial Aggregate",
                AggStage::FinalCombine => "Final Aggregate",
            },
            u8::from(*workers > 1),
            vec![child],
        ),
        PhysicalPlan::Sort { child, .. } => ("Sort", "Sort", 0, vec![child]),
        PhysicalPlan::IncrementalSort { child, .. } => ("Incremental Sort", "Incremental Sort", 0, vec![child]),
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
