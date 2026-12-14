//! PostgreSQL-inspired Cost-Based Query Planner & Parallel Execution Engine for pockettsql.
//!
//! Architecture overview:
//! - `key`: Comparable & hashable `SqlKey` with cross-type numeric and collation semantics.
//! - `stats`: PostgreSQL `analyze.c`/`selfuncs.c`-style reservoir sampling, MCVs, equi-depth
//!   histograms, and selectivity estimation persisted in `__sys_table_stats` / `__sys_column_stats`.
//! - `equiv`: PostgreSQL `equivclass.c`-style equivalence classes for transitive predicate and
//!   join-edge inference.
//! - `rewrite`: `prepjointree.c`-style trivial predicate simplification and derived-table pushdown.
//! - `plan`: Bottom-up DP join search, `IndexSeek` vs `SeqScan`/`ParallelSeqScan` costing,
//!   Pareto dominance (`add_path`), `pathkeys` sort elision, and `SHOWPLAN_TEXT`/`SHOWPLAN_XML`.
//! - `executor`: Multi-threaded WAL `ParallelSeqScan`, `HashJoin` (with build min/max pushdown),
//!   mark/restore `MergeJoin`, 2-phase `ParallelHashAggregate`, and bounded `TopNHeapSort`.

pub mod equiv;
pub mod executor;
pub mod key;
pub mod plan;
pub mod rewrite;
pub mod stats;

pub use equiv::{EquivalenceClass, EquivalenceSet};
pub use key::SqlKey;
pub use plan::{
    PhysicalPlan, PlannerConfig, explain_select_plan, format_plan_text, format_plan_xml,
    try_plan_and_execute, will_intercept_select,
};
pub use rewrite::rewrite_select;
pub use stats::{
    ColumnStats, HistogramBound, McvEntry, TableStats, estimate_join_selectivity,
    estimate_predicate_selectivity, load_or_estimate_table_stats, update_table_statistics,
};
