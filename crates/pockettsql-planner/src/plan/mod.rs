use pockettsql_types::Collation;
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
use crate::executor::{RowSchema, execute_plan};
use crate::rewrite::{
    combine_conjuncts, rewrite_select, simplify_expr_with_nullability, split_conjuncts,
};
use crate::stats::{
    TableStats, column_collation, estimate_join_selectivity, estimate_predicate_selectivity,
    extract_col_ref, load_or_estimate_table_stats,
};


mod analysis;
mod builder;
mod explain;
mod expr_resolve;
mod join_search;

pub use explain::{explain_select_plan, format_plan_text, format_plan_xml, try_plan_and_execute, will_intercept_select};
pub use expr_resolve::expr_is_supported;

pub(super) const SEQ_PAGE_COST: f64 = 1.0;
pub(super) const RANDOM_PAGE_COST: f64 = 4.0;
pub(super) const CPU_TUPLE_COST: f64 = 0.01;
pub(super) const CPU_INDEX_TUPLE_COST: f64 = 0.005;
pub(super) const CPU_OPERATOR_COST: f64 = 0.0025;
pub(super) const PARALLEL_SETUP_COST: f64 = 200.0;
pub(super) const PARALLEL_TUPLE_COST: f64 = 0.002;
pub(super) const PARALLEL_SCAN_MIN_ROWS: f64 = 4096.0;
pub(super) const EFFECTIVE_CACHE_SIZE_PAGES: f64 = 16_384.0;

pub(super) const DEFAULT_WORK_MEM_BYTES: usize = 64 * 1024 * 1024;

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
    pub collation: Collation,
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
    /// Syntactic null extension for output metadata, before join reduction.
    pub null_extended: bool,
    pub rel_idx: usize,
    pub table_meta: TableMeta,
    pub alias: String,
    pub alias_lower: String,
    pub display_name: String,
    pub stats: TableStats,
    pub indexes: Vec<IndexMeta>,
    /// Columns materialized from SQLite for this relation (`col_name`, `sql_type`, `nullable`, `collation`).
    pub needed_cols: Vec<(String, SqlType, bool, Collation)>,
    /// Derived-table column rename mapping if flattened from `TableFactor::Derived`
    /// (`outer_col_lower -> inner_table_col_name`).
    pub col_alias_map: HashMap<String, String>,
    pub base_filters: Vec<Expr>,
    pub selectivity: f64,
}

impl RelScanSpec {
    // A nonempty projection is the complete namespace of a derived table.
    fn visible_column<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        if self.col_alias_map.is_empty() {
            Some(name)
        } else {
            self.col_alias_map.get(name).map(String::as_str)
        }
    }

    /// The columns of the table, before the plan knows which of them it needs.
    pub(super) fn every_column(&self) -> Vec<RowColMeta> {
        self.table_meta.columns.iter().map(|column| RowColMeta {
            rel_idx: self.rel_idx,
            alias_lower: self.alias_lower.clone(),
            col_name: column.name.clone(),
            col_lower: column.name.to_ascii_lowercase(),
            sql_type: column.sql_type.clone(),
            nullable: column.nullable,
            collation: crate::stats::column_collation(column),
        }).collect()
    }

    pub fn row_schema(&self) -> Vec<RowColMeta> {
        self.needed_cols
            .iter()
            .map(|(name, ty, nullable, collation)| RowColMeta {
                rel_idx: self.rel_idx,
                alias_lower: self.alias_lower.clone(),
                col_name: name.clone(),
                col_lower: name.to_ascii_lowercase(),
                sql_type: ty.clone(),
                nullable: *nullable,
                collation: *collation,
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
            PhysicalPlan::MinMaxIndexAgg { targets, rel, .. } => targets
                .iter()
                .map(|t| RowColMeta {
                    rel_idx: usize::MAX,
                    alias_lower: String::new(),
                    col_name: t.agg_key.clone(),
                    col_lower: t.agg_key.to_ascii_lowercase(),
                    sql_type: t.sql_type.clone(),
                    nullable: true,
                    collation: rel.table_meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(&t.col_name))
                        .map(crate::stats::column_collation).unwrap_or_default(),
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
                child, group_by, aggs, ..
            } => {
                let input = RowSchema::from_vec(child.output_schema());
                let mut s: Vec<RowColMeta> = group_by.iter().map(|(_, m)| m.clone()).collect();
                for agg in aggs {
                    s.push(RowColMeta {
                        rel_idx: usize::MAX,
                        alias_lower: String::new(),
                        col_name: agg.key.clone(),
                        col_lower: agg.key.to_ascii_lowercase(),
                        sql_type: agg.sql_type.clone(),
                        nullable: agg.nullable,
                        collation: input.aggregate_collation(&agg.kind),
                    });
                }
                s
            }
            PhysicalPlan::Project { items, child, .. } => {
                let input = RowSchema::from_vec(child.output_schema());
                items.iter().map(|(expr, cm)| RowColMeta {
                    rel_idx: usize::MAX,
                    alias_lower: String::new(),
                    col_name: cm.name.clone(),
                    col_lower: cm.name.to_ascii_lowercase(),
                    sql_type: cm.sql_type.clone(),
                    nullable: cm.nullable,
                    collation: input.col_collation(expr),
                }).collect()
            }
        }
    }
}

pub(super) fn pathkeys_satisfy(have: &[PathKey], need: &[PathKey]) -> bool {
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
pub(super) fn pathkeys_prefix_len(have: &[PathKey], need: &[PathKey]) -> usize {
    have.iter()
        .zip(need.iter())
        .take_while(|(h, n)| h.0 == n.0 && h.1 == n.1 && h.2 == n.2)
        .count()
}

/// Keeps Pareto-optimal physical paths: cheapest unsorted path + cheapest per distinct pathkeys.
pub(super) fn add_path(paths: &mut Vec<PhysicalPlan>, candidate: PhysicalPlan) {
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

