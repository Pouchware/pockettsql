use pockettsql_types::collation::Name;
use std::collections::HashMap;

use pockettsql_catalog::{
    ColumnCatalogMeta, ModuleMeta, SecurityPolicyMeta, TableMeta, TemporalMeta, ensure_schema,
    find_active_rls_policies, find_fulltext_index, find_module, find_synonym, find_table,
    physical_table_name, resolve_system_view,
};
use pockettsql_parser::{
    BinaryOp, CreateViewStmt, Cte, DeleteStmt, Expr, ForJsonSpec, ForXmlMode, ForXmlSpec,
    FunctionArg, FunctionKind, InsertSource, InsertStmt, JoinType, ObjectName, OrderByExpr,
    OutputClause, QuerySpec, SelectItem, SelectStmt, SetExpr, SetOp, Stmt, TableFactor, TableRef,
    TopClause, UpdateStmt,
};
use crate::lower::sqlite_table_ref;
use pockettsql_types::{ColumnCryptoMeta, ColumnMeta, SqlError, SqlType, SqlValue};
use rusqlite::Connection;

use crate::expr::{lower_correlated_subquery, lower_expr, normalize_literal_for_column};
use crate::lower::sqlite_ident;
use crate::subst::{Arguments, subst_select};


mod batch_shape;
pub use batch_shape::{DescribeFailure, DescribedColumn, describe_batch, describe_module, description_rows, wire_type};
mod cursor;
pub use cursor::{CursorShape, CursorSource, cursor_shape};
mod describe;
mod dml;
mod change_tracking;
pub(crate) mod from;
pub(crate) use from::one_value;
pub use from::{function_arguments, is_value_rowset};
mod group_keys;
pub(crate) mod group_windows;
mod indexed_views;
mod known;
mod latest;
mod late;
mod management_functions;
mod module_names;
mod user_schema;
mod natural_order;
pub use natural_order::ScanIndex;
pub use module_names::{Home, module_query, module_statement, moved_statement, statement_home};
pub use user_schema::user_statement;
pub use indexed_views::IndexedView;
pub(crate) mod grouping;
pub(crate) use grouping::{has_aggregate, is_aggregate, written_columns};
mod row_limit;
pub use row_limit::RowLimit;
mod row_writes;
pub use row_writes::{InsertThrough, ViewCheck, insert_through, MergeTarget, RowPlan, give_ctes, plan_merge, WrittenTable, from_with_target, named_target, plan_delete, plan_update, sole_target, updated_columns, written_table};
mod select;
pub(crate) mod startup;
mod unread;
pub(crate) use grouping::is_folded;
pub use grouping::is_settled;
pub use startup::truth;
mod json_mark;
pub use json_mark::JsonMark;
pub(crate) use json_mark::{SetMark, json_mark};
pub use startup::{depends_on_variables, may_move_rows, may_have_constants, output_constants};
mod temp_catalog;

pub use describe::{describe_undeclared_parameters, describe_undeclared_parameters_with_conn, infer_param_type_from_expr};
pub(crate) use dml::{assignment_sql, bind_default_assignment};
pub use dml::{column_default, required_value, simple_insert_operands, bind_bulk_rows, bind_row_transition, bind_insert_transition, validate_insert_output, validate_write_columns, bind_output_into, bind_row_insert, bind_delete, bind_insert, bind_insert_with_identity, checked_assignment, bind_update};
pub use select::{
    auto_tables, bind_select, for_xml_spec, validate_inline_function, validate_view_projection, bind_select_into, CopiedIdentity, collect_rls_predicates, lower_select_with_ctx,
};
pub(crate) use select::{is_one_total, 
    lower_for_json_scalar, lower_for_xml_scalar,
};

pub trait SessionVarsView {
    fn check_output_read(&self, _object_id: i64) -> Result<(), SqlError> {
        Ok(())
    }
    fn check_output_destination(&self, _name: &ObjectName, _target: &TableMeta, _names: &[String]) -> Result<(), SqlError> {
        Ok(())
    }
    fn get_var(&self, name: &str) -> Option<(SqlType, SqlValue)>;
    fn get_sys_var(&self, name: &str) -> Option<(SqlType, SqlValue)>;
    fn last_identity(&self) -> Option<i64>;
    fn last_catch_error(&self) -> Option<&SqlError>;
    /// The rows of `tempdb.sys.indexes` for the tables of `temp_tables`.
    fn temp_index_rows(&self) -> Vec<serde_json::Value> {
        Vec::new()
    }

    /// A global temporary table that the transaction of the session has dropped.
    fn is_dropped_global(&self, _name: &str) -> bool {
        false
    }

    fn find_temp_table(&self, _name: &str) -> Option<TableMeta> {
        None
    }
    /// The indexes of a `#` table by their id, or None if they are not known.
    fn temp_indexes(&self, _table: &TableMeta) -> Result<Option<std::collections::BTreeMap<i64, ScanIndex>>, SqlError> {
        Ok(None)
    }
    /// The `#` tables of the session, and none for a binder without a session.
    fn temp_tables(&self) -> Vec<TableMeta> {
        Vec::new()
    }
    fn attach_external_db(&self, _db: &str) -> Result<Option<String>, SqlError> {
        Ok(None)
    }
    /// The document of a handle, and the declarations of its namespaces.
    fn get_xml_doc(&self, _handle: i32) -> Option<(String, String)> {
        None
    }
    fn current_user(&self) -> &str {
        "dbo"
    }
    /// The default schema of the current user, and whether it exists.
    fn user_schema(&self) -> (&str, bool) {
        ("dbo", true)
    }
    fn has_unmask(&self) -> bool {
        true
    }
    fn compat_level(&self) -> i32 {
        160
    }
    /// The highest compatibility level of the emulated server. It decides which
    /// functions exist, whatever the level of the database.
    fn server_level(&self) -> i32 {
        160
    }
    /// An aggregate outside SQLite has read a NULL (message 8153).
    fn note_null_eliminated(&self) {}
    fn ansi_nulls(&self) -> bool {
        true
    }
    fn concat_null_yields_null(&self) -> bool {
        true
    }
    fn quoted_identifier(&self) -> bool {
        true
    }
    fn arithabort(&self) -> bool {
        true
    }
    fn arithignore(&self) -> bool {
        false
    }
    fn ansi_warnings(&self) -> bool {
        true
    }
    fn datefirst(&self) -> i32 {
        7
    }
    fn dateformat(&self) -> &str {
        "mdy"
    }
    fn rowcount_limit(&self) -> i64 {
        0
    }
    fn last_catch_procedure(&self) -> Option<&str> {
        None
    }
    fn trigger_nestlevel(&self, _obj_id: Option<i64>, _kind: Option<&str>) -> i32 {
        0
    }
    fn current_database(&self) -> String {
        "master".to_string()
    }
    fn cached_database_id(&self) -> Option<u32> {
        None
    }
    fn cached_find_synonym(&self, _schema: &str, _name: &str) -> Option<Option<String>> {
        None
    }
    fn cached_find_table(&self, _schema: &str, _name: &str) -> Option<Option<TableMeta>> {
        None
    }
    fn cached_find_module(
        &self,
        _schema: &str,
        _name: &str,
        _obj_type: Option<&str>,
    ) -> Option<Option<ModuleMeta>> {
        None
    }
    fn cached_rls_policies(&self, _object_id: i64) -> Option<Vec<SecurityPolicyMeta>> {
        None
    }
    fn cached_table_crypto_map(&self, _object_id: i64) -> Option<HashMap<String, ColumnCryptoMeta>> {
        None
    }
    fn cached_temporal_meta(&self, _object_id: i64) -> Option<Option<TemporalMeta>> {
        None
    }
}

pub struct EmptySessionVars;
impl SessionVarsView for EmptySessionVars {
    fn get_var(&self, _name: &str) -> Option<(SqlType, SqlValue)> {
        None
    }
    fn get_sys_var(&self, name: &str) -> Option<(SqlType, SqlValue)> {
        match name.to_ascii_uppercase().as_str() {
            "VERSION" => Some((
                SqlType::NVarChar(Some(256)),
                SqlValue::String("Microsoft SQL Server 2022 (pockettsql 0.8) on SQLite".into()),
            )),
            "SERVERNAME" => Some((SqlType::NVarChar(Some(128)), SqlValue::String("pockettsql".into()))),
            "SPID" => Some((SqlType::SmallInt, SqlValue::SmallInt(51))),
            "ROWCOUNT" => Some((SqlType::Int, SqlValue::Int(0))),
            "TRANCOUNT" => Some((SqlType::Int, SqlValue::Int(0))),
            "ERROR" => Some((SqlType::Int, SqlValue::Int(0))),
            _ => None,
        }
    }
    fn last_identity(&self) -> Option<i64> {
        None
    }
    fn last_catch_error(&self) -> Option<&SqlError> {
        None
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScopeColumn {
    pub qualifier: Option<String>,
    pub display_name: String,
    pub physical_name: String,
    pub sql_type: SqlType,
    pub nullable: bool,
    pub is_identity: bool,
    /// A star leaves out this column.
    pub hidden: bool,
    pub rowguid: bool,
    pub computed_sql: Option<String>,
}

/// The columns that match an expression that is only a column name.
pub(crate) fn named_columns<'a>(expr: &'a Expr, scope: &'a [ScopeColumn]) -> impl Iterator<Item = &'a ScopeColumn> {
    let named = match expr {
        Expr::Ident(name) | Expr::QuotedIdent(name) => Some((None, name)),
        Expr::CompoundIdent(parts) => match parts.as_slice() {
            [.., q, name] => Some((Some(q), name)),
            _ => None,
        },
        _ => None,
    };
    scope.iter().filter(move |c| named.is_some_and(|(qualifier, name)| c.answers_to(name)
        && qualifier.is_none_or(|q| c.qualifier.as_ref().is_some_and(|own| own.same_name(q)))))
}

/// Whether an expression is only a reference to an identity column.
pub fn names_identity(expr: &Expr, scope: &[ScopeColumn]) -> bool {
    named_columns(expr, scope).any(|c| c.is_identity)
}

/// The column that `$IDENTITY` or `$ROWGUID` reads.
pub fn pseudocolumn<'a>(expr: &Expr, scope: &'a [ScopeColumn]) -> Option<&'a ScopeColumn> {
    let name = match expr {
        Expr::Ident(name) => name,
        Expr::CompoundIdent(parts) => parts.last()?,
        _ => return None,
    };
    scope.iter().find(|c| c.is_pseudocolumn(name))
}

impl ScopeColumn {
    /// Whether `$IDENTITY` or `$ROWGUID` means this column.
    pub(crate) fn is_pseudocolumn(&self, name: &str) -> bool {
        let any = |names: [&str; 2]| names.iter().any(|n| name.eq_ignore_ascii_case(n));
        self.is_identity && any(["$IDENTITY", "IDENTITYCOL"]) || self.rowguid && any(["$ROWGUID", "ROWGUIDCOL"])
    }

    pub(crate) fn answers_to(&self, name: &str) -> bool {
        self.display_name.same_name(name) || self.is_pseudocolumn(name)
    }

    pub fn sql_ref(&self) -> String {
        if let Some(expr) = &self.computed_sql {
            return expr.clone();
        }
        match &self.qualifier {
            Some(q) => format!("{}.{}", sqlite_ident(q), sqlite_ident(&self.physical_name)),
            None => sqlite_ident(&self.physical_name),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundParamOrigin {
    Literal,
    Var(String),
}

pub struct InsertTarget {
    pub sql: String,
    pub table: TableMeta,
    pub attached_catalog: Option<String>,
}

enum Relation {
    Table(InsertTarget),
    View(String, Vec<ColumnCatalogMeta>),
}

impl Relation {
    fn table(table: TableMeta, attached_catalog: Option<String>) -> Self {
        let sql = match &attached_catalog {
            Some(alias) => format!("{}.{}", sqlite_ident(alias), sqlite_ident(&table.physical_name)),
            None => sqlite_table_ref(&table.physical_name),
        };
        Self::Table(InsertTarget { sql, table, attached_catalog })
    }
}

/// Properties of a projected value that survive a positional rename.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProjectionSemantics {
    pub json: JsonMark,
    pub collation: Option<&'static str>,
    pub explicit_collation: bool,
    /// The alias type of a column.
    pub user_type: Option<i32>,
    /// The relation of FROM, counted from 1, that has the projected column.
    /// An expression has none.
    pub source: usize,
}

impl ProjectionSemantics {
    /// A literal has no preferred collation. An explicit COLLATE outranks
    /// a column reference, including across derived projections.
    pub(crate) fn combine(self, other: Self, operation: &str) -> Result<Self, SqlError> {
        let collation = match (self.collation, other.collation) {
            (Some(a), Some(b)) if a != b => match (self.explicit_collation, other.explicit_collation) {
                (true, false) => Some(a),
                (false, true) => Some(b),
                _ => return Err(crate::expr::collation_conflict(a, b, operation)),
            },
            (a, b) => a.or(b),
        };
        Ok(Self {
            json: if [self.json, other.json].contains(&JsonMark::Short) { JsonMark::Short } else { JsonMark::None },
            collation,
            explicit_collation: self.explicit_collation || other.explicit_collation,
            user_type: self.user_type.filter(|_| self.user_type == other.user_type),
            source: 0,
        })
    }
}

type RelationSemantics = HashMap<String, HashMap<String, ProjectionSemantics>>;

/// Where an expression is. Aggregates and window functions are not valid in
/// most places, and each place has its own error.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Clause {
    /// A select list or ORDER BY.
    Select,
    Where,
    On,
    GroupBy,
    Having,
    Set,
    Values,
    Aggregate,
    Window,
    Top,
}

/// Lower an expression of the given clause.
pub fn lower_in(
    clause: Clause, expr: &Expr, ctx: &mut BindContext<'_>, scope: &[ScopeColumn],
) -> Result<crate::expr::BoundExpr, SqlError> {
    let outer = std::mem::replace(&mut ctx.clause, clause);
    let result = lower_expr(expr, ctx, scope);
    ctx.clause = outer;
    result
}

#[derive(Clone)]
pub struct BindContext<'a> {
    pub conn: &'a Connection,
    pub vars: &'a dyn SessionVarsView,
    module_params: Option<&'a [pockettsql_parser::ProcParam]>,
    pub(crate) parameterized_integers: bool,
    storage_statement: bool,
    /// The assigned values go to the table, and not to an INSTEAD OF trigger.
    pub(crate) stores_rows: bool,
    reads_relation: bool,
    /// The expression is the target of a method of the xml type.
    pub(crate) takes_nodes: bool,
    /// The expression belongs to a table: a default, a CHECK or a computed column.
    pub(crate) declares: bool,
    pending_xact_state: Vec<usize>,
    pub default_schema: &'a str,
    pub output_object: Option<i64>,
    copied_identity: Option<CopiedIdentity>,
    output_read_checked: Option<i64>,
    pub merge_action_slot: Option<usize>,
    pub params: Vec<SqlValue>,
    pub param_origins: Vec<BoundParamOrigin>,
    pub has_volatile_sysvar: bool,
    pub ctes: HashMap<String, Vec<ScopeColumn>>,
    /// The same table expressions as the statement has them.
    pub(crate) table_expressions: Vec<pockettsql_parser::Cte>,
    /// The number of steps after which a recursive CTE fails.
    max_recursion: Option<u32>,
    /// FOR SYSTEM_TIME of the view that is being read.
    pub(crate) view_time: Option<pockettsql_parser::SystemTimeClause>,
    pub outer_scope: Vec<ScopeColumn>,
    pub(crate) outer_widths: Vec<usize>,
    /// The clause that has the subquery of each level, and none for an APPLY.
    pub(crate) outer_clauses: Vec<Option<Clause>>,
    /// The next subquery is the right side of an APPLY.
    pub(crate) applies: bool,
    /// The source that gets the select list of the next query. A column that
    /// nothing reads from it is not computed.
    pub(crate) applied: Option<String>,
    /// Named relation (CTE, derived table, inline TVF) whose unread columns
    /// can be pruned: `(prefix, explicit_column_names)`.
    pub(crate) unread_cols: Option<(String, Vec<String>)>,
    /// Values that the reader of the next query fixes for its columns.
    pub(crate) known: Vec<known::Known>,
    /// The same for the sources of the query that is being read.
    pub(crate) facts: Vec<known::Fact>,
    /// The next query sorts its rows.
    pub(crate) takes_sorted: bool,
    /// In such a query, how to read the columns of an APPLY with one row, and
    /// their expressions, which can wait until the rows are sorted.
    pub(crate) late: Option<Vec<(String, String)>>,
    /// The columns that the query computes after it has sorted its rows.
    computed_late: Option<late::Late>,
    /// The query around the next one sorts its rows. The next one gives it the
    /// data of its computed columns in `inputs`.
    pub(crate) gives_inputs: bool,
    /// The scalar functions whose bodies the binder is reading.
    pub(crate) inlined: Vec<String>,
    inputs: Option<late::Late>,
    /// The data of such columns by name, and whether it is known not to be a text.
    plain_inputs: std::collections::BTreeMap<String, bool>,
    pub(crate) limit_levels: Vec<usize>,
    /// Columns that a subquery of the select list or HAVING cannot read.
    pub(crate) ungrouped: Vec<grouping::Ungrouped>,
    pub table_aliases: Vec<(String, TableMeta)>,
    /// Tables that a query reads with READPAST, each with its row key.
    pub(crate) skip_locked: Vec<(String, String)>,
    pub active_rls_objects: Vec<i64>,
    pub(crate) grouping: Option<select::Grouping>,
    /// The aggregates of PIVOT leave out NULLs without message 8153.
    pub(crate) quiet_nulls: bool,
    /// The row of a VALUES list with several rows, from 1.
    pub(crate) value_row: i64,
    /// The sequences that the statement has used, each with its OVER clause.
    pub(crate) sequences: Vec<(String, Option<pockettsql_parser::WindowSpec>)>,
    repeated_params: Option<std::ops::Range<usize>>,
    pub window_defs: HashMap<String, pockettsql_parser::WindowSpec>,
    pub order_by_consumed: bool,
    /// The next query gives the order of the rows that the statement returns.
    pub(crate) natural_order: bool,
    /// The next query says DISTINCT, but its rows differ without it.
    pub(crate) unique_rows: bool,
    pub last_identity: Option<i64>,
    pub last_catch_error: Option<SqlError>,
    pub force_column_aliases: bool,
    pub cte_semantics: HashMap<String, Vec<ProjectionSemantics>>,
    pub relation_semantics: RelationSemantics,
    pub outer_semantics: Vec<RelationSemantics>,
    /// The column of the scalar subquery that was lowered last.
    pub last_subquery: ProjectionSemantics,
    /// The marks that the columns of the last set operation have if FOR JSON reads it directly.
    pub(crate) set_marks: Vec<SetMark>,
    /// Slots of the variables that an UPDATE assigns row by row. A subquery
    /// reads the values from before the statement.
    pub(crate) running: Option<HashMap<String, usize>>,
    /// The part of the statement that contains the current expression.
    pub clause: Clause,
    /// The subquery belongs to a select list or HAVING, where an aggregate
    /// over an outer column is valid.
    pub(crate) in_projection: bool,
    /// GROUP BY ALL moved a condition with a subquery into the aggregates.
    pub(crate) aggregates_filter: bool,
    pub(crate) startup: startup::Startup,
    /// The current query gives one row for all rows that it reads.
    pub(crate) one_total: bool,
}

impl<'a> BindContext<'a> {
    /// Apply the MAXRECURSION hint of the statement. It also covers the views
    /// and inline functions that the statement reads.
    pub(super) fn limit_recursion(&mut self, hint: Option<u32>) {
        if let Some(limit) = hint {
            self.max_recursion = Some(limit).filter(|n| *n > 0);
        }
    }

    /// Only the methods of the xml type can use a column of nodes().
    pub(crate) fn check_nodes_column(&self, column: &ScopeColumn) -> Result<(), SqlError> {
        if self.takes_nodes || !column.computed_sql.as_ref().is_some_and(|sql| sql.starts_with("tsql_xml_node(")) {
            return Ok(());
        }
        Err(SqlError::new(493, 16, 1, format!(
            "The column '{}' that was returned from the nodes() method cannot be used directly. It can only be used with one of the four XML data type methods, exist(), nodes(), query(), and value(), or in IS NULL and IS NOT NULL checks.",
            column.display_name)))
    }

    pub fn new(conn: &'a Connection, vars: &'a dyn SessionVarsView) -> Self {
        Self {
            conn,
            vars,
            module_params: None,
            parameterized_integers: false,
            storage_statement: false,
            stores_rows: false,
            reads_relation: false,
            takes_nodes: false,
            declares: false,
            pending_xact_state: Vec::new(),
            default_schema: "dbo",
            output_object: None,
            copied_identity: None,
            output_read_checked: None,
            merge_action_slot: None,
            params: Vec::new(),
            param_origins: Vec::new(),
            has_volatile_sysvar: false,
            ctes: HashMap::new(),
            table_expressions: Vec::new(),
            max_recursion: Some(100),
            view_time: None,
            outer_scope: Vec::new(),
            outer_widths: Vec::new(),
            outer_clauses: Vec::new(),
            applies: false,
            applied: None,
            unread_cols: None,
            known: Vec::new(),
            facts: Vec::new(),
            takes_sorted: false,
            late: None,
            computed_late: None,
            gives_inputs: false,
            plain_inputs: Default::default(),
            inlined: Vec::new(),
            inputs: None,
            limit_levels: Vec::new(),
            ungrouped: Vec::new(),
            table_aliases: Vec::new(),
            skip_locked: Vec::new(),
            quiet_nulls: false,
            active_rls_objects: Vec::new(),
            grouping: None,
            value_row: 0,            sequences: Vec::new(),
            repeated_params: None,
            window_defs: HashMap::new(),
            order_by_consumed: false,
            natural_order: true,
            unique_rows: false,
            last_identity: vars.last_identity(),
            last_catch_error: vars.last_catch_error().cloned(),
            force_column_aliases: false,
            cte_semantics: HashMap::new(),
            relation_semantics: HashMap::new(),
            outer_semantics: Vec::new(),
            last_subquery: ProjectionSemantics::default(),
            set_marks: Vec::new(),
            running: None,
            clause: Clause::Select,
            in_projection: false,
            startup: Default::default(),
            one_total: false,
            aggregates_filter: false,
        }
    }

    pub fn text_collation(&self, expr: &Expr) -> Option<&'static str> {
        crate::expr::projected_collation(expr, self)
    }

    pub fn column_collation(&self, qual: &str, name: &str) -> Option<&'static str> {
        self.column_semantics(Some(qual), name).collation
    }

    /// Name resolution of the rows that an OUTPUT clause reads.
    pub fn record_columns(&mut self, qual: &str, columns: &[ColumnCatalogMeta]) {
        let columns = columns.iter().filter(|c| c.sql_type.is_string()).map(|c| {
            let collation = c.collation_name.as_deref().and_then(pockettsql_types::canonical_collation_name)
                .unwrap_or(pockettsql_types::DEFAULT_COLLATION);
            (c.name.name_key(), ProjectionSemantics { collation: Some(collation), ..Default::default() })
        }).collect();
        self.relation_semantics.insert(qual.name_key(), columns);
    }

    fn record_projection(&mut self, qual: &str, names: &[String], values: &[ProjectionSemantics]) {
        let columns = names.iter().zip(values).filter(|(name, _)| !name.is_empty())
            .map(|(name, value)| (name.name_key(), *value)).collect();
        self.relation_semantics.insert(qual.name_key(), columns);
    }

    pub(crate) fn column_semantics(&self, qual: Option<&str>, col: &str) -> ProjectionSemantics {
        let lookup = |relations: &RelationSemantics| {
            if relations.is_empty() { return None; }
            let name = col.name_key();
            if let Some(q) = qual {
                relations.get(&q.name_key())?.get(&name).copied()
            } else {
                relations.values().find_map(|cols| cols.get(&name).copied())
            }
        };
        if let Some(info) = lookup(&self.relation_semantics) {
            return info;
        }
        if let Some(column) = self.table_aliases.iter().rev()
            .filter(|(alias, _)| qual.is_none_or(|q| alias.same_name(q)))
            .find_map(|(_, meta)| meta.columns.iter().find(|c| c.name.same_name(col)))
        {
            let collation = if column.sql_type.is_string() {
                pockettsql_types::canonical_collation_name(column.collation_name.as_deref().unwrap_or("DATABASE_DEFAULT"))
            } else { None };
            return ProjectionSemantics { collation, user_type: column.user_type, ..Default::default() };
        }
        self.outer_semantics.iter().rev().find_map(lookup).unwrap_or_default()
    }

    // Check the resolved image, not the text of the expression. A literal
    // or the MERGE source alone does not read the modified table.
    pub fn check_output_column(&mut self, qualifier: Option<&str>) -> Result<(), SqlError> {
        if let Some(id) = self.output_object
            && self.output_read_checked != Some(id)
            && (self.merge_action_slot.is_none() || qualifier.is_some_and(|q|
                q.eq_ignore_ascii_case("inserted") || q.eq_ignore_ascii_case("deleted")))
        {
            self.vars.check_output_read(id)?;
            self.output_read_checked = Some(id);
        }
        Ok(())
    }

    // Autocommit has an active statement transaction while accessing
    // storage. A later set operand or subquery may establish that fact
    // after an earlier projection has already bound XACT_STATE().
    /// See `stores_rows`.
    pub fn store_rows(&mut self) {
        self.stores_rows = true;
    }

    pub(crate) fn mark_storage_statement(&mut self) {
        self.storage_statement = true;
        for slot in self.pending_xact_state.drain(..) {
            self.params[slot] = SqlValue::SmallInt(1);
        }
    }

    pub(crate) fn bind_xact_state(&mut self) -> Result<usize, SqlError> {
        self.has_volatile_sysvar = true;
        let (_, mut value) = self.resolve_sys_var("XACT_STATE")?;
        if matches!(value, SqlValue::SmallInt(0)) {
            if self.storage_statement {
                value = SqlValue::SmallInt(1);
            } else {
                self.pending_xact_state.push(self.params.len());
            }
        }
        // A deferred slot must never alias an unrelated numeric literal.
        self.params.push(value);
        self.param_origins.push(BoundParamOrigin::Literal);
        Ok(self.params.len())
    }

    pub fn push_param(&mut self, val: SqlValue) -> usize {
        self.bind_param(BoundParamOrigin::Literal, val)
    }

    pub fn push_var_param(&mut self, name: &str, val: SqlValue) -> usize {
        self.bind_param(BoundParamOrigin::Var(name.name_key()), val)
    }

    /// Take back the parameters since `first`. A slot that no text uses makes
    /// SQLite refuse the values.
    pub fn drop_params(&mut self, first: usize) {
        self.params.truncate(first);
        self.param_origins.truncate(first);
    }

    fn bind_param(&mut self, origin: BoundParamOrigin, val: SqlValue) -> usize {
        // Repeated branches may reuse an earlier slot only if the origin
        // will still be identical after rebinding a cached plan. A different
        // expression order or a volatile value simply gets a fresh slot.
        if let Some(index) = self.repeated_params.as_mut().and_then(Iterator::next)
            && !self.pending_xact_state.contains(&index)
            && self.param_origins.get(index) == Some(&origin)
            && let Some(prior) = self.params.get(index)
            && match (prior, &val) {
                (SqlValue::Real(a), SqlValue::Real(b)) => a.to_bits() == b.to_bits(),
                (SqlValue::Float(a), SqlValue::Float(b)) => a.to_bits() == b.to_bits(),
                (SqlValue::Variant { .. }, _) => false,
                _ => prior == &val,
            }
        {
            return index + 1;
        }
        self.params.push(val);
        self.param_origins.push(origin);
        self.params.len()
    }

    pub fn resolve_var(&self, name: &str) -> Result<(SqlType, SqlValue), SqlError> {
        match self.module_params {
            Some(params) => params.iter().find(|p| p.name.same_name(name))
                .map(|p| {
                    let resolved = pockettsql_catalog::resolve_sql_type_alias(self.conn, &p.sql_type).ok();
                    (resolved.map_or_else(|| p.sql_type.clone(), |(ty, _)| ty), SqlValue::Null)
                }),
            None => self.vars.get_var(name),
        }
            .ok_or_else(|| SqlError::undeclared_variable(&format!("@{name}")))
    }

    /// The alias type of a parameter while a module is made.
    pub(crate) fn parameter_alias(&self, name: &str) -> Option<i32> {
        let param = self.module_params?.iter().find(|p| p.name.same_name(name))?;
        pockettsql_catalog::schema::user_type(self.conn, &param.sql_type).ok().flatten()
    }

    pub fn resolve_sys_var(&self, name: &str) -> Result<(SqlType, SqlValue), SqlError> {
        self.vars
            .get_sys_var(name)
            .ok_or_else(|| SqlError::undeclared_variable(&format!("@@{name}")))
    }

    pub fn find_synonym_cached(&self, schema: &str, name: &str) -> Result<Option<String>, SqlError> {
        if let Some(cached) = self.vars.cached_find_synonym(schema, name) {
            return Ok(cached);
        }
        find_synonym(self.conn, schema, name)
    }

    pub fn find_table_cached(&self, schema: &str, name: &str) -> Result<Option<TableMeta>, SqlError> {
        if let Some(cached) = self.vars.cached_find_table(schema, name) {
            return Ok(cached);
        }
        find_table(self.conn, schema, name)
    }

    pub fn find_module_cached(
        &self,
        schema: &str,
        name: &str,
        obj_type: Option<&str>,
    ) -> Result<Option<ModuleMeta>, SqlError> {
        if let Some(cached) = self.vars.cached_find_module(schema, name, obj_type) {
            return Ok(cached);
        }
        find_module(self.conn, schema, name, obj_type)
    }

    pub fn find_rls_cached(&self, object_id: i64) -> Result<Vec<SecurityPolicyMeta>, SqlError> {
        if let Some(cached) = self.vars.cached_rls_policies(object_id) {
            return Ok(cached);
        }
        find_active_rls_policies(self.conn, object_id)
    }

    pub fn table_crypto_map_cached(
        &self,
        db_id: u32,
        object_id: i64,
    ) -> Result<HashMap<String, ColumnCryptoMeta>, SqlError> {
        if let Some(cached) = self.vars.cached_table_crypto_map(object_id) {
            return Ok(cached);
        }
        pockettsql_catalog::tde::load_table_column_crypto_map(self.conn, db_id, object_id)
    }

    pub(crate) fn is_encrypted_column(&self, expr: &Expr) -> Result<bool, SqlError> {
        let (qualifier, name) = match expr {
            Expr::Ident(name) | Expr::QuotedIdent(name) => (None, name),
            Expr::CompoundIdent(parts) if let Some(name) = parts.last() => (parts.iter().rev().nth(1), name),
            _ => return Ok(false),
        };
        let table = self.table_aliases.iter().rev()
            .filter(|(alias, _)| qualifier.is_none_or(|q| alias.same_name(q)))
            .find(|(_, meta)| meta.columns.iter().any(|c| c.name.same_name(name)));
        let Some((_, meta)) = table else { return Ok(false) };
        let encrypted = self.table_crypto_map_cached(0, meta.object_id)?;
        Ok(encrypted.keys().any(|column| column.same_name(name)))
    }

    pub fn find_temporal_meta_cached(
        &self,
        object_id: i64,
    ) -> Result<Option<TemporalMeta>, SqlError> {
        if let Some(cached) = self.vars.cached_temporal_meta(object_id) {
            return Ok(cached);
        }
        pockettsql_catalog::find_temporal_meta(self.conn, object_id)
    }

    pub fn resolve_synonym_target(&self, obj: &ObjectName) -> Result<Option<ObjectName>, SqlError> {
        let mut cur = obj.clone();
        let mut resolved_any = false;
        for _ in 0..4 {
            if cur.parts.len() > 3 || cur.table_name().starts_with(['#', '@']) {
                break;
            }
            let Some(target) = self.find_named_synonym(&cur)? else { break };
            let mut target = pockettsql_parser::parse_object_name(&target)?;
            // The target belongs to the database of the synonym.
            if let Some(database) = cur.db_name() && target.parts.len() < 3 {
                if target.parts.len() == 1 {
                    target.parts.insert(0, "dbo".into());
                }
                target.parts.insert(0, database.to_owned());
            }
            cur = target;
            resolved_any = true;
        }
        Ok(if resolved_any { Some(cur) } else { None })
    }

    /// Object ids are unique only within one catalog. Keep the counter
    /// namespace together with the physical table through INSERT binding.
    pub fn resolve_insert_target(&self, obj: &ObjectName) -> Result<InsertTarget, SqlError> {
        match self.resolve_relation(obj)? {
            Relation::Table(target) => Ok(target),
            Relation::View(..) => Err(SqlError::invalid_object(&obj.display())),
        }
    }

    pub fn resolve_table_or_view(
        &self,
        obj: &ObjectName,
    ) -> Result<(String, Vec<ColumnCatalogMeta>, Option<TableMeta>), SqlError> {
        Ok(match self.resolve_relation(obj)? {
            Relation::Table(t) => (t.sql, t.table.columns.clone(), Some(t.table)),
            Relation::View(sql, cols) => (sql, cols, None),
        })
    }

    fn resolve_relation(&self, obj: &ObjectName) -> Result<Relation, SqlError> {
        let resolved_storage;
        let obj = match self.resolve_synonym_target(obj)? {
            Some(target) => {
                resolved_storage = target;
                &resolved_storage
            }
            None => obj,
        };
        let table = obj.table_name();
        let schema = obj.schema_name().unwrap_or(self.default_schema);

        let temporary = obj.parts.len() == 1 || obj.db_name().is_some_and(|db| db.eq_ignore_ascii_case("tempdb"));
        if temporary && table.starts_with("##") {
            if let Some(own) = self.vars.find_temp_table(table) {
                return Ok(Relation::table(own, None));
            }
            if self.vars.is_dropped_global(table) {
                return Err(SqlError::invalid_object(&obj.display()));
            }
            let alias = self.vars.attach_external_db("tempdb")?
                .ok_or_else(|| SqlError::invalid_object(&obj.display()))?;
            let tm = pockettsql_catalog::schema::find_table_in_catalog(self.conn, &alias, "dbo", table)?
                .ok_or_else(|| SqlError::invalid_object(&obj.display()))?;
            return Ok(Relation::table(tm, Some(alias)));
        }
        if (temporary && table.starts_with('#') || obj.parts.len() == 1
            && (table.starts_with('@') || table.eq_ignore_ascii_case("INSERTED") || table.eq_ignore_ascii_case("DELETED")))
            && let Some(tm) = self.vars.find_temp_table(table)
        {
            return Ok(Relation::table(tm, None));
        }

        let attached = match obj.db_name() {
            Some(db) => self.vars.attach_external_db(db)
                .map_err(|error| if error.number == 911 { SqlError::invalid_object(&obj.display()) } else { error })?,
            None => None,
        };
        if let Some(alias) = &attached
            && let Some(tm) = pockettsql_catalog::schema::find_table_in_catalog(self.conn, alias, schema, table)?
        {
            return Ok(Relation::table(tm, attached));
        }

        if let Some((view_name, cols)) = resolve_system_view(schema, table) {
            let db_alias = if obj.db_name().is_some() {
                let alias = attached.ok_or_else(|| SqlError::invalid_object(&obj.display()))?;
                (alias != "main").then_some(alias)
            } else {
                None
            };
            let sql = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                self.conn,
                view_name,
                db_alias.as_deref(),
            )?;
            return Ok(Relation::View(sql, cols));
        }

        if table.eq_ignore_ascii_case("spt_values") && schema.eq_ignore_ascii_case("dbo")
            && obj.db_name().map_or_else(|| self.vars.current_database().eq_ignore_ascii_case("master"), |db| db.same_name("master"))
        {
            let (view_name, columns) = pockettsql_catalog::schema::spt_values();
            let sql = pockettsql_catalog::schema::catalog_view_sql_for_conn(
                self.conn,
                view_name,
                None,
            )?;
            return Ok(Relation::View(sql, columns));
        }

        // A failed lookup in an explicit database must never redirect a
        // write to a same-named table in the current catalog.
        if obj.db_name().is_some_and(|db| !db.same_name(&self.vars.current_database()))
            || table.starts_with("##")
        {
            return Err(SqlError::invalid_object(&obj.display()));
        }

        if let Some(tm) = self.find_table_cached(schema, table)? {
            return Ok(Relation::table(tm, None));
        }

        // Fallback: if schema omitted, check dbo
        if obj.schema_name().is_none()
            && let Some(tm) = self.find_table_cached("dbo", table)?
        {
            return Ok(Relation::table(tm, None));
        }

        Err(SqlError::invalid_object(&obj.display()))
    }
}

#[derive(Debug, Clone)]
pub struct BoundQuery {
    pub sql: String,
    pub params: Vec<SqlValue>,
    pub param_origins: Vec<BoundParamOrigin>,
    pub has_volatile_sysvar: bool,
    pub columns: Vec<ColumnMeta>,
    pub projection_semantics: Vec<ProjectionSemantics>,
    /// Evaluates the constants of the statement, before it runs.
    pub startup: Option<Box<str>>,
}

#[derive(Debug, Clone)]
pub struct InsertFlow {
    /// Both writes allocate from the same custom identity in alternating order.
    pub shared_identity: bool,
    pub identity: Option<pockettsql_types::IdentityRange>,
    /// Typed input relation, including defaults and TOP, before allocation.
    pub input: String,
    /// One physical assignment followed by its OUTPUT projection.
    pub write: String,
    pub width: usize,
}

#[derive(Debug, Clone)]
pub struct BoundOutputInto {
    pub diagnostic_input: Option<Box<SingleInsertInput>>,
    pub insert_flow: Option<Box<InsertFlow>>,
    /// Includes native rowid identities as well as catalog-managed ranges.
    pub generates_identity: bool,
    /// Counter metadata only. The range is acquired inside the statement's write scope.
    pub generated_identity: Option<Box<(i64, ColumnCatalogMeta)>>,
    pub sql: String,
    pub width: usize,
    pub diagnostics: Vec<SqlValue>,
    /// The values of INSERT … EXEC, with their types in the source and the table.
    pub conversions: Vec<(String, SqlType, SqlType)>,
}

#[derive(Debug, Clone)]
pub struct SingleInsertInput {
    pub object_id: i64,
    pub columns: Vec<(String, SqlType)>,
    /// Only the pure, typed VALUES projection. Never a write, default,
    /// subquery, user function, or sequence.
    pub sql: String,
}

/// Structural split of a bound `INSERT` that reads from a relation or subquery,
/// allowing the engine to spool raw SQLite values into a `TEMP` table before
/// writing to a target table with non-persisted computed columns.
#[derive(Debug, Clone)]
pub struct InsertSpool {
    /// `INSERT INTO <phys> (<fields>)`
    pub header: String,
    /// Lowered source query (with casts, defaults, TOP/ROWCOUNT, identity).
    pub source: String,
    /// Number of columns produced by `source` (matches `<fields>`).
    pub width: usize,
    /// Optional ` RETURNING ...` suffix from the original bound `INSERT`.
    pub returning: String,
}

#[derive(Default, Debug, Clone)]
pub struct BoundWrite {
    pub single_input: Option<std::sync::Arc<SingleInsertInput>>,
    pub sql: String,
    pub params: Vec<SqlValue>,
    pub param_origins: Vec<BoundParamOrigin>,
    pub has_volatile_sysvar: bool,
    pub output_columns: Vec<ColumnMeta>,
    pub output_into: Option<Box<BoundOutputInto>>,
    /// Only literal assignments proven representable without evaluating SQL.
    pub assignments_fit: bool,
    pub track_identity: bool,
    /// See [`BoundQuery::startup`].
    pub startup: Option<Box<str>>,
    /// Present for `INSERT` statements whose source reads a relation or subquery.
    pub insert_spool: Option<Box<InsertSpool>>,
}
// Internal positional CTEs must not shadow a caller's CTE or outer alias.
// Use one more underscore than any existing occurrence of this prefix.
pub(crate) fn private_cte_name(prefix: &str, sql: &str) -> String {
    let folded = sql.to_ascii_lowercase();
    let suffix = folded.match_indices(prefix)
        .map(|(i, _)| folded[i + prefix.len()..].bytes().take_while(|&b| b == b'_').count() + 1)
        .max().unwrap_or(0);
    format!("{prefix}{}", "_".repeat(suffix))
}
