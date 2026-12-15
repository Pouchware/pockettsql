use std::collections::{HashMap, HashSet};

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
use crate::subst::subst_select;

pub trait SessionVarsView {
    fn get_var(&self, name: &str) -> Option<(SqlType, SqlValue)>;
    fn get_sys_var(&self, name: &str) -> Option<(SqlType, SqlValue)>;
    fn last_identity(&self) -> Option<i64>;
    fn last_catch_error(&self) -> Option<&SqlError>;
    fn find_temp_table(&self, _name: &str) -> Option<TableMeta> {
        None
    }
    fn resolve_external_table(&self, _db: &str, _schema: &str, _table: &str) -> Option<(String, TableMeta)> {
        None
    }
    fn attach_external_db(&self, _db: &str) -> Option<String> {
        None
    }
    fn get_xml_doc(&self, _handle: i32) -> Option<String> {
        None
    }
    fn current_user(&self) -> &str {
        "dbo"
    }
    fn has_unmask(&self) -> bool {
        true
    }
    fn compat_level(&self) -> i32 {
        160
    }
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

#[derive(Debug, Clone)]
pub struct ScopeColumn {
    pub qualifier: Option<String>,
    pub display_name: String,
    pub physical_name: String,
    pub sql_type: SqlType,
    pub nullable: bool,
    pub is_identity: bool,
    pub computed_sql: Option<String>,
}

impl ScopeColumn {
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

#[derive(Debug, Clone)]
pub enum BoundParamOrigin {
    Literal,
    Var(String),
}

pub struct BindContext<'a> {
    pub conn: &'a Connection,
    pub vars: &'a dyn SessionVarsView,
    pub default_schema: &'a str,
    pub params: Vec<SqlValue>,
    pub param_origins: Vec<BoundParamOrigin>,
    pub has_volatile_sysvar: bool,
    pub ctes: HashMap<String, Vec<ScopeColumn>>,
    pub outer_scope: Vec<ScopeColumn>,
    pub table_aliases: Vec<(String, TableMeta)>,
    pub active_rls_objects: Vec<i64>,
    pub active_grouping_set: Option<Vec<Expr>>,
    pub window_defs: HashMap<String, pockettsql_parser::WindowSpec>,
    pub order_by_consumed_by_group_sets: bool,
    pub last_identity: Option<i64>,
    pub last_catch_error: Option<SqlError>,
    pub force_column_aliases: bool,
    pub ctes_raw_json: HashMap<String, Vec<bool>>,
    pub cur_raw_json_cols: HashMap<String, HashMap<String, bool>>,
    pub outer_raw_json_cols: Vec<HashMap<String, HashMap<String, bool>>>,
    pub last_subquery_is_raw_json: bool,
}

impl<'a> BindContext<'a> {
    pub fn new(conn: &'a Connection, vars: &'a dyn SessionVarsView) -> Self {
        Self {
            conn,
            vars,
            default_schema: "dbo",
            params: Vec::new(),
            param_origins: Vec::new(),
            has_volatile_sysvar: false,
            ctes: HashMap::new(),
            outer_scope: Vec::new(),
            table_aliases: Vec::new(),
            active_rls_objects: Vec::new(),
            active_grouping_set: None,
            window_defs: HashMap::new(),
            order_by_consumed_by_group_sets: false,
            last_identity: vars.last_identity(),
            last_catch_error: vars.last_catch_error().cloned(),
            force_column_aliases: false,
            ctes_raw_json: HashMap::new(),
            cur_raw_json_cols: HashMap::new(),
            outer_raw_json_cols: Vec::new(),
            last_subquery_is_raw_json: false,
        }
    }

    pub fn record_raw_json_cols(&mut self, qual: &str, col_names: &[String], flags: &[bool]) {
        if !flags.iter().any(|&f| f) {
            return;
        }
        let entry = self
            .cur_raw_json_cols
            .entry(qual.to_ascii_lowercase())
            .or_default();
        for (name, &flag) in col_names.iter().zip(flags.iter()) {
            if flag && !name.is_empty() {
                entry.insert(name.to_ascii_lowercase(), true);
            }
        }
    }

    pub fn lookup_raw_json_col(&self, qual: Option<&str>, col: &str) -> bool {
        let cname = col.to_ascii_lowercase();
        let qname = qual.map(|q| q.to_ascii_lowercase());
        let search_map = |m: &HashMap<String, HashMap<String, bool>>| -> bool {
            if let Some(ref q) = qname {
                m.get(q)
                    .and_then(|cols| cols.get(&cname))
                    .copied()
                    .unwrap_or(false)
            } else {
                m.values()
                    .any(|cols| cols.get(&cname).copied().unwrap_or(false))
            }
        };
        if search_map(&self.cur_raw_json_cols) {
            return true;
        }
        self.outer_raw_json_cols.iter().rev().any(search_map)
    }

    pub fn push_param(&mut self, val: SqlValue) -> usize {
        self.params.push(val);
        self.param_origins.push(BoundParamOrigin::Literal);
        self.params.len()
    }

    pub fn push_var_param(&mut self, name: &str, val: SqlValue) -> usize {
        self.params.push(val);
        self.param_origins
            .push(BoundParamOrigin::Var(name.to_ascii_lowercase()));
        self.params.len()
    }

    pub fn resolve_var(&self, name: &str) -> Result<(SqlType, SqlValue), SqlError> {
        self.vars
            .get_var(name)
            .ok_or_else(|| SqlError::undeclared_variable(&format!("@{name}")))
    }

    pub fn resolve_sys_var(&self, name: &str) -> Result<(SqlType, SqlValue), SqlError> {
        self.vars
            .get_sys_var(name)
            .ok_or_else(|| SqlError::syntax(format!("Unknown system variable '@@{name}'."), 1))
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
            let tbl = cur.table_name();
            if cur.db_name().is_some() || tbl.starts_with('#') || tbl.starts_with('@') {
                break;
            }
            let schema = cur.schema_name().unwrap_or(self.default_schema);
            let target_str = match self.find_synonym_cached(schema, tbl)? {
                Some(s) => Some(s),
                None if cur.schema_name().is_none() && !schema.eq_ignore_ascii_case("dbo") => {
                    self.find_synonym_cached("dbo", tbl)?
                }
                None => None,
            };
            let Some(ts) = target_str else {
                break;
            };
            let parts: Vec<String> = ts
                .split('.')
                .map(|p| {
                    let t = p.trim();
                    if t.starts_with('[') && t.ends_with(']') && t.len() >= 2 {
                        t[1..t.len() - 1].to_string()
                    } else {
                        t.to_string()
                    }
                })
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                break;
            }
            cur = ObjectName { parts };
            resolved_any = true;
        }
        Ok(if resolved_any { Some(cur) } else { None })
    }

    pub fn resolve_table_or_view(
        &self,
        obj: &ObjectName,
    ) -> Result<(String, Vec<ColumnCatalogMeta>, Option<TableMeta>), SqlError> {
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

        if obj.parts.len() == 1
            && (table.starts_with('#')
                || table.starts_with('@')
                || table.eq_ignore_ascii_case("INSERTED")
                || table.eq_ignore_ascii_case("DELETED"))
        {
            if table.starts_with("##")
                && let Some((attach_alias, tm)) = self.vars.resolve_external_table("tempdb", "dbo", table)
            {
                let cols = tm.columns.clone();
                let sql_ref = format!("{}.{}", sqlite_ident(&attach_alias), sqlite_ident(&tm.physical_name));
                return Ok((sql_ref, cols, Some(tm)));
            }
            if let Some(tm) = self.vars.find_temp_table(table) {
                let cols = tm.columns.clone();
                let sql_ref = sqlite_ident(&tm.physical_name);
                return Ok((sql_ref, cols, Some(tm)));
            }
        }

        if let Some(db) = obj.db_name() {
            if db.eq_ignore_ascii_case("tempdb") && table.starts_with('#') {
                if table.starts_with("##")
                    && let Some((attach_alias, tm)) = self.vars.resolve_external_table("tempdb", "dbo", table)
                {
                    let cols = tm.columns.clone();
                    let sql_ref = format!("{}.{}", sqlite_ident(&attach_alias), sqlite_ident(&tm.physical_name));
                    return Ok((sql_ref, cols, Some(tm)));
                }
                if let Some(tm) = self.vars.find_temp_table(table) {
                    let cols = tm.columns.clone();
                    return Ok((sqlite_ident(&tm.physical_name), cols, Some(tm)));
                }
            }
            if let Some((attach_alias, tm)) = self.vars.resolve_external_table(db, schema, table) {
                let cols = tm.columns.clone();
                let sql_ref = format!("{}.{}", sqlite_ident(&attach_alias), sqlite_ident(&tm.physical_name));
                return Ok((sql_ref, cols, Some(tm)));
            }
        }

        if let Some((view_name, cols)) = resolve_system_view(schema, table) {
            if let Some(db) = obj.db_name() {
                let Some(attach_alias) = self.vars.attach_external_db(db) else {
                    return Err(SqlError::invalid_object(&obj.display()));
                };
                if attach_alias == "main" {
                    return Ok((sqlite_ident(view_name), cols, None));
                }
                return Ok((
                    format!("{}.{}", sqlite_ident(&attach_alias), sqlite_ident(view_name)),
                    cols,
                    None,
                ));
            }
            return Ok((sqlite_ident(view_name), cols, None));
        }

        if let Some(tm) = self.find_table_cached(schema, table)? {
            let cols = tm.columns.clone();
            let sql_ref = sqlite_table_ref(&tm.physical_name);
            return Ok((sql_ref, cols, Some(tm)));
        }

        // Fallback: if schema omitted, check dbo
        if obj.schema_name().is_none()
            && let Some(tm) = self.find_table_cached("dbo", table)?
        {
            let cols = tm.columns.clone();
            let sql_ref = sqlite_table_ref(&tm.physical_name);
            return Ok((sql_ref, cols, Some(tm)));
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
    pub col_is_raw_json: Vec<bool>,
}

#[derive(Debug, Clone)]
pub struct BoundWrite {
    pub sql: String,
    pub params: Vec<SqlValue>,
    pub output_columns: Vec<ColumnMeta>,
    pub output_into: Option<(String, Vec<String>)>,
    pub track_identity: bool,
}

pub fn bind_select(
    stmt: &SelectStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<BoundQuery, SqlError> {
    let mut ctx = BindContext::new(conn, vars);
    let mut bound = lower_select_with_ctx(stmt, &mut ctx)?;
    bound.params = std::mem::take(&mut ctx.params);
    bound.param_origins = std::mem::take(&mut ctx.param_origins);
    bound.has_volatile_sysvar = ctx.has_volatile_sysvar;
    Ok(bound)
}

fn lower_ctes_into_prefix(
    ctes: &[Cte],
    max_recursion: Option<u32>,
    ctx: &mut BindContext<'_>,
) -> Result<(String, bool), SqlError> {
    if ctes.is_empty() {
        return Ok((String::new(), false));
    }
    let mut cte_sqls = Vec::with_capacity(ctes.len());
    let mut any_recursive = false;
    for cte in ctes {
        let mut hidden_depth_col = false;
        let sub_sql = if let SetExpr::SetOp {
            op: SetOp::Union,
            all,
            left,
            right,
        } = &cte.query.body
            && set_expr_references_name(right, &cte.name)
        {
            any_recursive = true;
            let (mut lsql, lcols, _, _, lraw) = lower_set_expr(left, ctx, &[])?;
            let cols: Vec<ScopeColumn> = lcols
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let cname = cte.columns.get(i).cloned().unwrap_or_else(|| c.name.clone());
                    ScopeColumn {
                        qualifier: None,
                        display_name: cname.clone(),
                        physical_name: cname,
                        sql_type: c.sql_type.clone(),
                        nullable: c.nullable,
                        is_identity: c.is_identity,
                        computed_sql: None,
                    }
                })
                .collect();
            let max_rec_opt = max_recursion.filter(|&n| n > 0);
            if let Some(max_rec) = max_rec_opt
                && let SetExpr::Query(rq) = right.as_ref()
            {
                hidden_depth_col = true;
                let mut cols_with_depth = cols.clone();
                cols_with_depth.push(ScopeColumn {
                    qualifier: None,
                    display_name: "__pockettsql_depth".into(),
                    physical_name: "__pockettsql_depth".into(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    is_identity: false,
                    computed_sql: None,
                });
                ctx.ctes.insert(cte.name.to_ascii_lowercase(), cols_with_depth);
                let mut rq_mod = rq.clone();
                rq_mod.projection.push(SelectItem::Expr {
                    expr: Expr::FunctionCall {
                        name: ObjectName {
                            parts: vec!["tsql_maxrec_step".into()],
                        },
                        distinct: false,
                        args: vec![
                            FunctionArg::Expr(Expr::Ident("__pockettsql_depth".into())),
                            FunctionArg::Expr(Expr::Int(max_rec.to_string())),
                        ],
                        within_group: None,
                        over: None,
                        ignore_nulls: false,
                    },
                    alias: Some("__pockettsql_depth".into()),
                });
                let (rsql, _, _, _, _) = lower_query_spec(&rq_mod, ctx, &[])?;
                lsql = format!("SELECT __rec_anc.*, 0 AS \"__pockettsql_depth\" FROM ({lsql}) AS __rec_anc");
                ctx.ctes.insert(cte.name.to_ascii_lowercase(), cols);
                ctx.ctes_raw_json.insert(cte.name.to_ascii_lowercase(), lraw);
                let kw = if *all { "UNION ALL" } else { "UNION" };
                format!("{lsql} {kw} {rsql}")
            } else {
                ctx.ctes.insert(cte.name.to_ascii_lowercase(), cols);
                ctx.ctes_raw_json.insert(cte.name.to_ascii_lowercase(), lraw);
                let (rsql, _, _, _, _) = lower_set_expr(right, ctx, &[])?;
                let kw = if *all { "UNION ALL" } else { "UNION" };
                format!("{lsql} {kw} {rsql}")
            }
        } else {
            let sub = lower_select_with_ctx(&cte.query, ctx)?;
            let cols: Vec<ScopeColumn> = sub
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let cname = cte.columns.get(i).cloned().unwrap_or_else(|| c.name.clone());
                    ScopeColumn {
                        qualifier: None,
                        display_name: cname.clone(),
                        physical_name: cname,
                        sql_type: c.sql_type.clone(),
                        nullable: c.nullable,
                        is_identity: c.is_identity,
                        computed_sql: None,
                    }
                })
                .collect();
            ctx.ctes.insert(cte.name.to_ascii_lowercase(), cols);
            ctx.ctes_raw_json.insert(cte.name.to_ascii_lowercase(), sub.col_is_raw_json);
            sub.sql
        };
        let col_list = if cte.columns.is_empty() {
            String::new()
        } else {
            let mut quoted: Vec<String> = cte.columns.iter().map(|c| sqlite_ident(c)).collect();
            if hidden_depth_col {
                quoted.push(sqlite_ident("__pockettsql_depth"));
            }
            format!(" ({})", quoted.join(", "))
        };
        cte_sqls.push(format!("{}{col_list} AS ({sub_sql})", sqlite_ident(&cte.name)));
    }
    let mut prefix = String::from(if any_recursive { "WITH RECURSIVE " } else { "WITH " });
    prefix.push_str(&cte_sqls.join(", "));
    prefix.push(' ');
    Ok((prefix, any_recursive))
}

pub fn lower_select_with_ctx(
    stmt: &SelectStmt,
    ctx: &mut BindContext<'_>,
) -> Result<BoundQuery, SqlError> {
    let (cte_prefix, _) = lower_ctes_into_prefix(&stmt.ctes, stmt.max_recursion, ctx)?;

    let prev_consumed = ctx.order_by_consumed_by_group_sets;
    ctx.order_by_consumed_by_group_sets = false;
    let (body_sql, columns, top_spec_opt, scope_for_order, col_is_raw_json) =
        lower_set_expr(&stmt.body, ctx, &stmt.order_by)?;
    let ob_consumed = ctx.order_by_consumed_by_group_sets;
    ctx.order_by_consumed_by_group_sets = prev_consumed;

    let mut sql = cte_prefix;
    let wrap_setop = matches!(stmt.body, SetExpr::SetOp { .. })
        && ((!stmt.order_by.is_empty() && !ob_consumed) || stmt.offset.is_some());
    if wrap_setop {
        sql.push_str(&format!("SELECT * FROM ({body_sql}) AS __setop"));
    } else {
        sql.push_str(&body_sql);
    }

    let mut order_clause = String::new();
    if !stmt.order_by.is_empty() && !ob_consumed {
        let mut obs = Vec::new();
        for o in &stmt.order_by {
            if let Expr::Int(n_str) = &o.expr
                && let Ok(ord) = n_str.parse::<usize>()
                && ord >= 1
                && ord <= columns.len()
            {
                let dir = if o.asc { "ASC" } else { "DESC" };
                obs.push(format!("{ord} {dir}"));
                continue;
            }
            let dir = if o.asc { "ASC" } else { "DESC" };
            let be = match lower_expr(&o.expr, ctx, &scope_for_order) {
                Ok(be) => be,
                Err(err) => {
                    if let Expr::Ident(col_name) = &o.expr {
                        let mut matches = columns
                            .iter()
                            .enumerate()
                            .filter(|(_, c)| c.name.eq_ignore_ascii_case(col_name));
                        if let (Some((idx, _)), None) = (matches.next(), matches.next()) {
                            obs.push(format!("{} {dir}", idx + 1));
                            continue;
                        }
                    } else if matches!(stmt.body, SetExpr::SetOp { .. })
                        && let Expr::CompoundIdent(parts) = &o.expr
                        && let Some(col_name) = parts.last()
                    {
                        let qual_opt = if parts.len() >= 2 {
                            Some(parts[parts.len() - 2].as_str())
                        } else {
                            None
                        };
                        let found_idx = if let Some(q) = qual_opt {
                            scope_for_order.iter().position(|sc| {
                                sc.qualifier
                                    .as_deref()
                                    .is_some_and(|sq| sq.eq_ignore_ascii_case(q))
                                    && sc.display_name.eq_ignore_ascii_case(col_name)
                            })
                        } else {
                            let mut matches = columns
                                .iter()
                                .enumerate()
                                .filter(|(_, c)| c.name.eq_ignore_ascii_case(col_name));
                            matches.next().map(|(i, _)| i)
                        };
                        if let Some(idx) = found_idx {
                            obs.push(format!("{} {dir}", idx + 1));
                            continue;
                        }
                    }
                    return Err(err);
                }
            };
            if matches!(stmt.body, SetExpr::SetOp { .. })
                && let Expr::CompoundIdent(parts) = &o.expr
                && let Some(col_name) = parts.last()
                && parts.len() >= 2
            {
                let q = parts[parts.len() - 2].as_str();
                if let Some(idx) = scope_for_order.iter().position(|sc| {
                    sc.qualifier
                        .as_deref()
                        .is_some_and(|sq| sq.eq_ignore_ascii_case(q))
                        && sc.display_name.eq_ignore_ascii_case(col_name)
                }) {
                    obs.push(format!("{} {dir}", idx + 1));
                    continue;
                }
            }
            let coll = if matches!(be.sql_type, SqlType::DateTimeOffset(_)) {
                " COLLATE DateTimeOffset_UTC"
            } else if matches!(be.sql_type, SqlType::HierarchyId) {
                " COLLATE TSQL_HIERARCHYID"
            } else if be.sql_type.is_string() && !matches!(o.expr, Expr::Collate { .. }) {
                " COLLATE SQL_Latin1_General_CP1_CI_AS"
            } else {
                ""
            };
            obs.push(format!("{}{coll} {dir}", be.sql));
        }
        order_clause = format!(" ORDER BY {}", obs.join(", "));
    }

    if let Some((ref top_sql, percent, with_ties)) = top_spec_opt
        && (with_ties || percent)
        && stmt.offset.is_none()
    {
        let out_select_cols: Vec<String> = columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let nm = if c.name.is_empty() {
                    format!("column_{}", i + 1)
                } else {
                    sqlite_ident(&c.name)
                };
                format!("__top.{nm}")
            })
            .collect();
        let filter_sql = if percent && with_ties {
            format!("((__top.\"__pockettsql_top_rnk\" - 1) * 100) < (__top.\"__pockettsql_top_tot\" * ({top_sql})) ORDER BY __top.\"__pockettsql_top_rnk\" ASC")
        } else if percent {
            format!("((__top.\"__pockettsql_top_rn\" - 1) * 100) < (__top.\"__pockettsql_top_tot\" * ({top_sql})) ORDER BY __top.\"__pockettsql_top_rn\" ASC")
        } else {
            format!("__top.\"__pockettsql_top_rnk\" <= ({top_sql}) ORDER BY __top.\"__pockettsql_top_rnk\" ASC")
        };
        let rc_limit = if ctx.vars.rowcount_limit() > 0 {
            format!(" LIMIT {}", ctx.vars.rowcount_limit())
        } else {
            String::new()
        };
        let wrapped = format!(
            "SELECT {} FROM ({sql}) AS __top WHERE {filter_sql}{rc_limit}",
            out_select_cols.join(", ")
        );
        return Ok(BoundQuery {
            sql: wrapped,
            params: Vec::new(),
            param_origins: Vec::new(),
            has_volatile_sysvar: false,
            columns,
            col_is_raw_json,
        });
    }

    sql.push_str(&order_clause);

    let rc = ctx.vars.rowcount_limit();
    if let Some(off) = &stmt.offset {
        let bo = lower_expr(off, ctx, &scope_for_order)?;
        if let Some(fet) = &stmt.fetch {
            let bf = lower_expr(fet, ctx, &scope_for_order)?;
            if rc > 0 {
                sql.push_str(&format!(" LIMIT MIN({}, {rc}) OFFSET {}", bf.sql, bo.sql));
            } else {
                sql.push_str(&format!(" LIMIT {} OFFSET {}", bf.sql, bo.sql));
            }
        } else if rc > 0 {
            sql.push_str(&format!(" LIMIT {rc} OFFSET {}", bo.sql));
        } else {
            sql.push_str(&format!(" LIMIT -1 OFFSET {}", bo.sql));
        }
    } else if let Some((top_sql, _, _)) = top_spec_opt {
        if rc > 0 {
            sql.push_str(&format!(" LIMIT MIN(CAST(({top_sql}) AS INTEGER), {rc})"));
        } else {
            sql.push_str(&format!(" LIMIT {top_sql}"));
        }
    } else if rc > 0 {
        sql.push_str(&format!(" LIMIT {rc}"));
    }

    Ok(BoundQuery {
        sql,
        params: Vec::new(),
        param_origins: Vec::new(),
        has_volatile_sysvar: false,
        columns,
        col_is_raw_json,
    })
}

type TopSpec = (String, bool, bool);
type LowerSetResult = (String, Vec<ColumnMeta>, Option<TopSpec>, Vec<ScopeColumn>, Vec<bool>);

fn lower_set_expr(
    set_expr: &SetExpr,
    ctx: &mut BindContext<'_>,
    outer_order_by: &[OrderByExpr],
) -> Result<LowerSetResult, SqlError> {
    match set_expr {
        SetExpr::Query(q) => lower_query_spec(q, ctx, outer_order_by),
        SetExpr::Parenthesized(inner) => {
            let prev_force = ctx.force_column_aliases;
            ctx.force_column_aliases = true;
            let sub_res = lower_select_with_ctx(inner, ctx);
            ctx.force_column_aliases = prev_force;
            let sub = sub_res?;
            let scope = sub
                .columns
                .iter()
                .map(|c| ScopeColumn {
                    qualifier: None,
                    display_name: c.name.clone(),
                    physical_name: c.name.clone(),
                    sql_type: c.sql_type.clone(),
                    nullable: c.nullable,
                    is_identity: c.is_identity,
                    computed_sql: None,
                })
                .collect();
            Ok((
                format!("SELECT * FROM ({})", sub.sql),
                sub.columns,
                None,
                scope,
                sub.col_is_raw_json,
            ))
        }
        SetExpr::SetOp {
            op,
            all,
            left,
            right,
        } => {
            let (lsql, mut lcols, _, lscope, lraw) = lower_set_expr(left, ctx, &[])?;
            let (rsql, rcols, _, _, rraw) = lower_set_expr(right, ctx, &[])?;
            let out_raw: Vec<bool> = lraw
                .into_iter()
                .zip(rraw)
                .map(|(l, r)| l && r)
                .collect();
            for (lc, rc) in lcols.iter_mut().zip(rcols.iter()) {
                lc.sql_type = crate::expr::widen_branch_type(lc.sql_type.clone(), &rc.sql_type);
                lc.nullable |= rc.nullable;
            }
            let kw = match (op, *all) {
                (SetOp::Union, true) => "UNION ALL",
                (SetOp::Union, false) => "UNION",
                (SetOp::Intersect, _) => "INTERSECT",
                (SetOp::Except, _) => "EXCEPT",
            };
            let mut used = vec![false; lscope.len()];
            let mut name_counts: HashMap<String, usize> = HashMap::new();
            for c in &lcols {
                if !c.name.is_empty() {
                    *name_counts.entry(c.name.to_ascii_lowercase()).or_insert(0) += 1;
                }
            }
            let out_scope: Vec<ScopeColumn> = lcols
                .iter()
                .map(|c| {
                    let matched_qual = lscope.iter().enumerate().find_map(|(si, sc)| {
                        if !used[si]
                            && sc.qualifier.is_some()
                            && (sc.display_name.eq_ignore_ascii_case(&c.name)
                                || sc.physical_name.eq_ignore_ascii_case(&c.name))
                        {
                            used[si] = true;
                            sc.qualifier.clone()
                        } else {
                            None
                        }
                    });
                    let computed_sql = if !c.name.is_empty()
                        && name_counts
                            .get(&c.name.to_ascii_lowercase())
                            .copied()
                            .unwrap_or(0)
                            == 1
                    {
                        Some(format!("__setop.{}", sqlite_ident(&c.name)))
                    } else {
                        None
                    };
                    ScopeColumn {
                        qualifier: matched_qual,
                        display_name: c.name.clone(),
                        physical_name: c.name.clone(),
                        sql_type: c.sql_type.clone(),
                        nullable: c.nullable,
                        is_identity: c.is_identity,
                        computed_sql,
                    }
                })
                .collect();
            Ok((format!("{lsql} {kw} {rsql}"), lcols, None, out_scope, out_raw))
        }
    }
}

fn expr_has_grouping(e: &Expr) -> bool {
    match e {
        Expr::FunctionCall { name, args, .. } => {
            let up = name.table_name().to_ascii_uppercase();
            if up == "GROUPING" || up == "GROUPING_ID" {
                return true;
            }
            args.iter().any(|a| match a {
                FunctionArg::Expr(sub) => expr_has_grouping(sub),
                FunctionArg::Star => false,
            })
        }
        Expr::BinaryOp { left, right, .. } => expr_has_grouping(left) || expr_has_grouping(right),
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::Convert { expr, .. } | Expr::Collate { expr, .. } => expr_has_grouping(expr),
        Expr::Case { operand, when_clauses, else_clause } => {
            operand.as_deref().is_some_and(expr_has_grouping)
                || when_clauses.iter().any(|(w, t)| expr_has_grouping(w) || expr_has_grouping(t))
                || else_clause.as_deref().is_some_and(expr_has_grouping)
        }
        _ => false,
    }
}

fn nullify_inactive_group_expr(expr: &mut Expr, all_groups: &[Expr], active_set: &[Expr]) {
    if let Expr::FunctionCall { name, .. } = expr {
        let up = name.table_name().to_ascii_uppercase();
        if up == "GROUPING" || up == "GROUPING_ID" {
            return;
        }
    }
    if all_groups.iter().any(|g| exprs_match_group(g, expr))
        && !active_set.iter().any(|a| exprs_match_group(a, expr))
    {
        *expr = Expr::Null;
        return;
    }
    match expr {
        Expr::BinaryOp { left, right, .. } => {
            nullify_inactive_group_expr(left, all_groups, active_set);
            nullify_inactive_group_expr(right, all_groups, active_set);
        }
        Expr::Unary { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::Convert { expr: inner, .. }
        | Expr::Collate { expr: inner, .. } => {
            nullify_inactive_group_expr(inner, all_groups, active_set);
        }
        Expr::IsNull { expr: inner, .. } => {
            nullify_inactive_group_expr(inner, all_groups, active_set);
        }
        Expr::FunctionCall { args, .. } => {
            for a in args {
                if let FunctionArg::Expr(sub) = a {
                    nullify_inactive_group_expr(sub, all_groups, active_set);
                }
            }
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            if let Some(op) = operand {
                nullify_inactive_group_expr(op, all_groups, active_set);
            }
            for (w, t) in when_clauses {
                nullify_inactive_group_expr(w, all_groups, active_set);
                nullify_inactive_group_expr(t, all_groups, active_set);
            }
            if let Some(el) = else_clause {
                nullify_inactive_group_expr(el, all_groups, active_set);
            }
        }
        _ => {}
    }
}

fn lower_query_spec(
    q: &QuerySpec,
    ctx: &mut BindContext<'_>,
    outer_order_by: &[OrderByExpr],
) -> Result<LowerSetResult, SqlError> {
    if let Some(sets) = &q.group_by_sets
        && !sets.is_empty()
    {
        let has_grouping_ob = outer_order_by.iter().any(|o| expr_has_grouping(&o.expr));
        let mut hidden_ob_aliases: Vec<(usize, String)> = Vec::new();
        if has_grouping_ob {
            for (oi, o) in outer_order_by.iter().enumerate() {
                if expr_has_grouping(&o.expr) {
                    hidden_ob_aliases.push((oi, format!("__grp_ord_{oi}")));
                }
            }
        }
        let mut union_sqls = Vec::with_capacity(sets.len());
        let mut first_cols = Vec::new();
        let mut first_scope = Vec::new();
        let mut first_raw = Vec::new();
        for (idx, active_set) in sets.iter().enumerate() {
            let prev_gs = ctx.active_grouping_set.replace(active_set.clone());
            let mut sub_q = q.clone();
            sub_q.group_by = active_set.clone();
            sub_q.group_by_sets = None;
            for item in &mut sub_q.projection {
                if let SelectItem::Expr { expr, alias } = item {
                    if alias.is_none()
                        && q.group_by.iter().any(|g| exprs_match_group(g, expr))
                        && !active_set.iter().any(|a| exprs_match_group(a, expr))
                    {
                        *alias = match expr {
                            Expr::Ident(id) => Some(id.clone()),
                            Expr::CompoundIdent(p) => p.last().cloned(),
                            _ => None,
                        };
                    }
                    nullify_inactive_group_expr(expr, &q.group_by, active_set);
                }
            }
            for (oi, hname) in &hidden_ob_aliases {
                let mut gexpr = outer_order_by[*oi].expr.clone();
                nullify_inactive_group_expr(&mut gexpr, &q.group_by, active_set);
                sub_q.projection.push(SelectItem::Expr {
                    expr: gexpr,
                    alias: Some(hname.clone()),
                });
            }
            let (s_sql, s_cols, _, _s_scope, s_raw) = lower_single_query_spec(&sub_q, ctx, &[])?;
            ctx.active_grouping_set = prev_gs;
            let visible_len = s_cols.len().saturating_sub(hidden_ob_aliases.len());
            if idx == 0 {
                first_cols = s_cols[..visible_len].to_vec();
                first_raw = s_raw.into_iter().take(visible_len).collect();
                first_scope = first_cols
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let n = if c.name.is_empty() {
                            format!("column_{}", i + 1)
                        } else {
                            c.name.clone()
                        };
                        ScopeColumn {
                            qualifier: None,
                            display_name: n.clone(),
                            physical_name: n,
                            sql_type: c.sql_type.clone(),
                            nullable: c.nullable,
                            is_identity: c.is_identity,
                            computed_sql: None,
                        }
                    })
                    .collect();
            } else {
                for (fc, sc) in first_cols.iter_mut().zip(s_cols[..visible_len].iter()) {
                    if matches!(fc.sql_type, SqlType::Null) && !matches!(sc.sql_type, SqlType::Null) {
                        fc.sql_type = sc.sql_type.clone();
                    }
                }
                for (fs, ss) in first_scope.iter_mut().zip(s_cols[..visible_len].iter()) {
                    if matches!(fs.sql_type, SqlType::Null) && !matches!(ss.sql_type, SqlType::Null) {
                        fs.sql_type = ss.sql_type.clone();
                    }
                }
            }
            union_sqls.push(s_sql);
        }
        let visible_idents: Vec<String> = first_cols
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let n = if c.name.is_empty() {
                    format!("column_{}", i + 1)
                } else {
                    c.name.clone()
                };
                format!("__gs.{}", sqlite_ident(&n))
            })
            .collect();
        if has_grouping_ob {
            let mut full_scope = first_scope.clone();
            for sc in &mut full_scope {
                sc.qualifier = Some("__gs".into());
            }
            for (_, hname) in &hidden_ob_aliases {
                full_scope.push(ScopeColumn {
                    qualifier: Some("__gs".into()),
                    display_name: hname.clone(),
                    physical_name: hname.clone(),
                    sql_type: SqlType::Int,
                    nullable: false,
                    is_identity: false,
                    computed_sql: None,
                });
            }
            let mut obs = Vec::new();
            for (oi, o) in outer_order_by.iter().enumerate() {
                let dir = if o.asc { "ASC" } else { "DESC" };
                if let Some((_, hname)) = hidden_ob_aliases.iter().find(|(hi, _)| *hi == oi) {
                    obs.push(format!("__gs.{} {dir}", sqlite_ident(hname)));
                } else {
                    let be = lower_expr(&o.expr, ctx, &full_scope)?;
                    let coll = if matches!(be.sql_type, SqlType::DateTimeOffset(_)) {
                        " COLLATE DateTimeOffset_UTC"
                    } else if be.sql_type.is_string() && !matches!(o.expr, Expr::Collate { .. }) {
                        " COLLATE SQL_Latin1_General_CP1_CI_AS"
                    } else {
                        ""
                    };
                    obs.push(format!("{}{coll} {dir}", be.sql));
                }
            }
            ctx.order_by_consumed_by_group_sets = true;
            return Ok((
                format!(
                    "SELECT {} FROM ({}) AS __gs ORDER BY {}",
                    visible_idents.join(", "),
                    union_sqls.join(" UNION ALL "),
                    obs.join(", ")
                ),
                first_cols,
                None,
                first_scope,
                first_raw.clone(),
            ));
        }
        return Ok((
            format!("SELECT * FROM ({})", union_sqls.join(" UNION ALL ")),
            first_cols,
            None,
            first_scope,
            first_raw,
        ));
    }
    lower_single_query_spec(q, ctx, outer_order_by)
}

pub(crate) fn exprs_match_group(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Expr::Ident(x), Expr::Ident(y)) => x.eq_ignore_ascii_case(y),
        (Expr::CompoundIdent(x), Expr::CompoundIdent(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(l, r)| l.eq_ignore_ascii_case(r))
        }
        (Expr::Ident(x), Expr::CompoundIdent(y)) | (Expr::CompoundIdent(y), Expr::Ident(x)) => y
            .last()
            .map(|last| last.eq_ignore_ascii_case(x))
            .unwrap_or(false),
        _ => a == b,
    }
}

fn find_mask_fn<'a>(
    aliases: &'a [(String, TableMeta)],
    qual: Option<&str>,
    col_name: &str,
) -> Option<(&'a str, &'a SqlType)> {
    if let Some(q) = qual {
        for (a, meta) in aliases {
            if a.eq_ignore_ascii_case(q)
                && let Some(c) = meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(col_name))
            {
                return c.masking_function.as_deref().map(|mf| (mf, &c.sql_type));
            }
        }
    } else {
        for (_, meta) in aliases {
            if let Some(c) = meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(col_name))
                && let Some(mf) = c.masking_function.as_deref()
            {
                return Some((mf, &c.sql_type));
            }
        }
    }
    None
}

fn apply_ddm_if_needed(
    raw_sql: String,
    aliases: &[(String, TableMeta)],
    qual: Option<&str>,
    col_name: &str,
    ctx: &mut BindContext<'_>,
) -> String {
    if ctx.vars.has_unmask() {
        return raw_sql;
    }
    if let Some((mf, ty)) = find_mask_fn(aliases, qual, col_name) {
        let mf_idx = ctx.push_param(SqlValue::String(mf.to_string()));
        let ty_idx = ctx.push_param(SqlValue::String(ty.serialize_spec()));
        format!("tsql_mask_value({raw_sql}, ?{mf_idx}, ?{ty_idx})")
    } else {
        raw_sql
    }
}

fn collect_rls_predicates(
    aliases: &[(Option<String>, TableMeta)],
    scope: &[ScopeColumn],
    ctx: &mut BindContext<'_>,
) -> Result<Vec<String>, SqlError> {
    let mut conds = Vec::new();
    for (qual_opt, meta) in aliases {
        if ctx.active_rls_objects.contains(&meta.object_id) {
            continue;
        }
        let policies = ctx.find_rls_cached(meta.object_id)?;
        if policies.is_empty() {
            continue;
        }
        ctx.active_rls_objects.push(meta.object_id);
        let mut next_outer = ctx.outer_scope.clone();
        next_outer.extend(scope.iter().cloned());
        let saved_outer = std::mem::replace(&mut ctx.outer_scope, next_outer);
        for pol in policies {
            let parts: Vec<&str> = pol.predicate_func.split('.').collect();
            let (f_schema, f_name) = if parts.len() >= 2 {
                (parts[parts.len() - 2], parts[parts.len() - 1])
            } else {
                ("dbo", parts[0])
            };
            if let Some(m) = ctx.find_module_cached(f_schema, f_name, Some("IF"))?
                && let Ok(batch) = pockettsql_parser::parse_batch(&m.definition)
                && let Some(Stmt::CreateFunction(cf)) = batch.statements.first()
                && let FunctionKind::InlineTable { query } = &cf.kind
            {
                let mut subst = HashMap::new();
                if let Some(first_param) = cf.params.first() {
                    let arg_expr = if let Some(q) = qual_opt {
                        Expr::CompoundIdent(vec![q.clone(), pol.predicate_arg_col.clone()])
                    } else {
                        Expr::Ident(pol.predicate_arg_col.clone())
                    };
                    let cast_arg = Expr::Cast {
                        expr: Box::new(arg_expr),
                        sql_type: first_param.sql_type.clone(),
                        is_try: false,
                    };
                    subst.insert(first_param.name.to_ascii_lowercase(), cast_arg);
                }
                let rewritten = subst_select(query, &subst);
                let sub = lower_select_with_ctx(&rewritten, ctx)?;
                conds.push(format!("EXISTS ({})", sub.sql));
            }
        }
        ctx.outer_scope = saved_outer;
        ctx.active_rls_objects.pop();
    }
    Ok(conds)
}

fn lower_single_query_spec(
    q: &QuerySpec,
    ctx: &mut BindContext<'_>,
    outer_order_by: &[OrderByExpr],
) -> Result<LowerSetResult, SqlError> {
    let mut from_parts = Vec::new();
    let mut scope = Vec::new();
    let aliases_start = ctx.table_aliases.len();
    let saved_cur_raw = std::mem::take(&mut ctx.cur_raw_json_cols);

    let query_outer = ctx.outer_scope.clone();
    for tref in &q.from {
        let (part_sql, part_scope) = lower_table_ref(tref, ctx, &query_outer)?;
        from_parts.push(part_sql);
        scope.extend(part_scope);
    }
    let local_aliases: Vec<(String, TableMeta)> = ctx.table_aliases[aliases_start..].to_vec();
    let mut alias_crypto: HashMap<String, HashMap<String, ColumnCryptoMeta>> = HashMap::new();
    if !local_aliases.is_empty() {
        let db_id = ctx
            .vars
            .cached_database_id()
            .unwrap_or_else(|| pockettsql_catalog::tde::lookup_database_id(ctx.conn, &ctx.vars.current_database()));
        for (alias_name, tmeta) in &local_aliases {
            if let Ok(cmap) = ctx.table_crypto_map_cached(db_id, tmeta.object_id)
                && !cmap.is_empty()
            {
                alias_crypto.insert(alias_name.to_ascii_lowercase(), cmap);
            }
        }
    }
    let find_col_crypto = |qual: Option<&str>, phys_col: &str| -> Option<ColumnCryptoMeta> {
        let key = phys_col.to_ascii_lowercase();
        if let Some(q) = qual {
            alias_crypto
                .get(&q.to_ascii_lowercase())
                .and_then(|m| m.get(&key))
                .cloned()
        } else {
            for (aname, _) in &local_aliases {
                if let Some(cm) = alias_crypto
                    .get(&aname.to_ascii_lowercase())
                    .and_then(|m| m.get(&key))
                {
                    return Some(cm.clone());
                }
            }
            None
        }
    };

    let saved_windows = std::mem::take(&mut ctx.window_defs);
    for nw in &q.window_defs {
        ctx.window_defs
            .insert(nw.name.to_ascii_lowercase(), nw.spec.clone());
    }

    let mut expr_scope = scope.clone();
    expr_scope.extend(ctx.outer_scope.iter().cloned());

    let mut proj_sqls = Vec::new();
    let mut out_cols = Vec::new();
    let mut out_raw_json = Vec::new();
    let mut anon_counter = 0usize;

    for item in &q.projection {
        match item {
            SelectItem::Wildcard => {
                if scope.is_empty() {
                    return Err(SqlError::syntax(
                        "Must specify table to select from.",
                        1,
                    ));
                }
                for col in &scope {
                    let ref_sql = apply_ddm_if_needed(
                        col.sql_ref(),
                        &local_aliases,
                        col.qualifier.as_deref(),
                        &col.physical_name,
                        ctx,
                    );
                    proj_sqls.push(format!("{ref_sql} AS {}", sqlite_ident(&col.display_name)));
                    let cm = find_col_crypto(col.qualifier.as_deref(), &col.physical_name);
                    out_raw_json.push(ctx.lookup_raw_json_col(col.qualifier.as_deref(), &col.display_name));
                    out_cols.push(ColumnMeta {
                        name: col.display_name.clone(),
                        sql_type: col.sql_type.clone(),
                        nullable: col.nullable,
                        is_identity: col.is_identity,
                        crypto_meta: cm,
                    });
                }
            }
            SelectItem::QualifiedWildcard(obj) => {
                let qname = obj.table_name();
                let matching: Vec<&ScopeColumn> = scope
                    .iter()
                    .filter(|c| {
                        c.qualifier
                            .as_deref()
                            .map(|cq| cq.eq_ignore_ascii_case(qname))
                            .unwrap_or(false)
                    })
                    .collect();
                if matching.is_empty() {
                    return Err(SqlError::invalid_object(&obj.display()));
                }
                for col in matching {
                    let ref_sql = apply_ddm_if_needed(
                        col.sql_ref(),
                        &local_aliases,
                        col.qualifier.as_deref(),
                        &col.physical_name,
                        ctx,
                    );
                    proj_sqls.push(format!("{ref_sql} AS {}", sqlite_ident(&col.display_name)));
                    let cm = find_col_crypto(col.qualifier.as_deref(), &col.physical_name);
                    out_raw_json.push(ctx.lookup_raw_json_col(col.qualifier.as_deref(), &col.display_name));
                    out_cols.push(ColumnMeta {
                        name: col.display_name.clone(),
                        sql_type: col.sql_type.clone(),
                        nullable: col.nullable,
                        is_identity: col.is_identity,
                        crypto_meta: cm,
                    });
                }
            }
            SelectItem::Expr { expr, alias } => {
                ctx.last_subquery_is_raw_json = false;
                let mut be = lower_expr(expr, ctx, &expr_scope)?;
                let is_raw = expr_is_raw_json_in_ctx(expr, ctx);
                out_raw_json.push(is_raw);
                let cm = match expr {
                    Expr::Ident(id) => {
                        be.sql = apply_ddm_if_needed(be.sql, &local_aliases, None, id, ctx);
                        find_col_crypto(None, id)
                    }
                    Expr::CompoundIdent(parts) if !parts.is_empty() => {
                        let cname = parts[parts.len() - 1].as_str();
                        let q = if parts.len() >= 2 {
                            Some(parts[parts.len() - 2].as_str())
                        } else {
                            None
                        };
                        be.sql = apply_ddm_if_needed(be.sql, &local_aliases, q, cname, ctx);
                        find_col_crypto(q, cname)
                    }
                    _ => None,
                };
                let col_name = if let Some(a) = alias {
                    a.clone()
                } else {
                    match expr {
                        Expr::Ident(id) => id.clone(),
                        Expr::CompoundIdent(parts) => {
                            parts.last().cloned().unwrap_or_default()
                        }
                        _ => {
                            anon_counter += 1;
                            if anon_counter == 1 && !ctx.force_column_aliases {
                                String::new()
                            } else {
                                format!("column_{anon_counter}")
                            }
                        }
                    }
                };
                if col_name.is_empty() {
                    let sql_alias = format!("column_{}", out_cols.len() + 1);
                    proj_sqls.push(format!("{} AS {}", be.sql, sqlite_ident(&sql_alias)));
                } else {
                    proj_sqls.push(format!("{} AS {}", be.sql, sqlite_ident(&col_name)));
                }
                out_cols.push(ColumnMeta {
                    name: col_name,
                    sql_type: be.sql_type,
                    nullable: be.nullable,
                    is_identity: false,
                    crypto_meta: cm,
                });
            }
        }
    }

    let top_spec = if let Some(top) = &q.top {
        let limit_sql = if let Expr::Subquery(sq) = &*top.expr {
            let sub = crate::expr::lower_correlated_subquery(sq, ctx, &expr_scope)?;
            if sub.columns.len() != 1 {
                return Err(SqlError::new(
                    116,
                    16,
                    1,
                    "Only one expression can be specified in the select list when the subquery is not introduced with EXISTS.",
                ));
            }
            let raw_sub = format!("({})", sub.sql);
            let checked = format!(
                "(CASE WHEN (SELECT COUNT(*) FROM (SELECT 1 FROM {raw_sub} LIMIT 2)) > 1 THEN tsql_err_512() ELSE {raw_sub} END)"
            );
            if top.percent || top.with_ties {
                checked
            } else {
                format!("tsql_top_limit({checked})")
            }
        } else {
            let lsql = lower_expr(&top.expr, ctx, &expr_scope)?.sql;
            if !matches!(&*top.expr, Expr::Int(_)) && !top.percent && !top.with_ties {
                format!("tsql_top_limit({lsql})")
            } else {
                lsql
            }
        };
        if top.with_ties && !outer_order_by.is_empty() {
            let mut obs = Vec::new();
            for o in outer_order_by {
                let bo = lower_expr(&o.expr, ctx, &expr_scope)?;
                let dir = if o.asc { "ASC" } else { "DESC" };
                obs.push(format!("{} {dir}", bo.sql));
            }
            proj_sqls.push(format!(
                "RANK() OVER (ORDER BY {}) AS \"__pockettsql_top_rnk\"",
                obs.join(", ")
            ));
            if top.percent {
                proj_sqls.push("COUNT(*) OVER () AS \"__pockettsql_top_tot\"".to_string());
            }
        } else if top.percent {
            let order_clause = if outer_order_by.is_empty() {
                String::from("ORDER BY (SELECT 1)")
            } else {
                let mut obs = Vec::new();
                for o in outer_order_by {
                    let bo = lower_expr(&o.expr, ctx, &expr_scope)?;
                    let dir = if o.asc { "ASC" } else { "DESC" };
                    obs.push(format!("{} {dir}", bo.sql));
                }
                format!("ORDER BY {}", obs.join(", "))
            };
            proj_sqls.push(format!(
                "ROW_NUMBER() OVER ({order_clause}) AS \"__pockettsql_top_rn\""
            ));
            proj_sqls.push("COUNT(*) OVER () AS \"__pockettsql_top_tot\"".to_string());
        }
        Some((limit_sql, top.percent, top.with_ties))
    } else {
        None
    };

    let mut sql = String::from("SELECT ");
    if q.distinct {
        sql.push_str("DISTINCT ");
    }
    sql.push_str(&proj_sqls.join(", "));

    if !from_parts.is_empty() {
        sql.push_str(" FROM ");
        sql.push_str(&from_parts.join(", "));
    }

    let rls_aliases: Vec<(Option<String>, TableMeta)> = local_aliases
        .iter()
        .map(|(q, m)| (Some(q.clone()), m.clone()))
        .collect();
    let rls_conds = collect_rls_predicates(&rls_aliases, &expr_scope, ctx)?;
    let mut where_parts = Vec::new();
    if let Some(w) = &q.where_clause {
        let bw = lower_expr(w, ctx, &expr_scope)?;
        where_parts.push(bw.sql);
    }
    where_parts.extend(rls_conds);
    if !where_parts.is_empty() {
        sql.push_str(&format!(" WHERE {}", where_parts.join(" AND ")));
    }

    if !q.group_by.is_empty() {
        let mut gs = Vec::new();
        for g in &q.group_by {
            gs.push(lower_expr(g, ctx, &expr_scope)?.sql);
        }
        sql.push_str(&format!(" GROUP BY {}", gs.join(", ")));
    }

    if let Some(h) = &q.having {
        let bh = lower_expr(h, ctx, &expr_scope)?;
        sql.push_str(&format!(" HAVING {}", bh.sql));
    }

    // Scope for ORDER BY includes output aliases too
    let mut order_scope = scope;
    for col in &out_cols {
        if !col.name.is_empty()
            && !order_scope
                .iter()
                .any(|c| c.display_name.eq_ignore_ascii_case(&col.name))
        {
            order_scope.push(ScopeColumn {
                qualifier: None,
                display_name: col.name.clone(),
                physical_name: col.name.clone(),
                sql_type: col.sql_type.clone(),
                nullable: col.nullable,
                is_identity: col.is_identity,
                computed_sql: None,
            });
        }
    }

    ctx.cur_raw_json_cols = saved_cur_raw;
    ctx.window_defs = saved_windows;
    ctx.table_aliases.truncate(aliases_start);
    Ok((sql, out_cols, top_spec, order_scope, out_raw_json))
}

pub(crate) fn lower_for_xml_scalar(
    sq: &SelectStmt,
    fx: &ForXmlSpec,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<crate::expr::BoundExpr, SqlError> {
    if matches!(fx.mode, ForXmlMode::Path(Some(ref p)) if p.is_empty())
        && let SetExpr::Query(q) = &sq.body
        && q.projection.len() == 1
        && fx.root.is_none()
    {
        return lower_for_xml_path_scalar(q, &sq.order_by, ctx, outer_scope);
    }

    let mut inner_sel = sq.clone();
    inner_sel.for_xml = None;
    let sub = lower_correlated_subquery(&inner_sel, ctx, outer_scope)?;
    let row_tag: Option<String> = match &fx.mode {
        ForXmlMode::Raw(opt) => Some(opt.clone().unwrap_or_else(|| "row".into())),
        ForXmlMode::Auto | ForXmlMode::Explicit => Some("row".into()),
        ForXmlMode::Path(None) => Some("row".into()),
        ForXmlMode::Path(Some(p)) => {
            if p.is_empty() {
                None
            } else {
                Some(p.clone())
            }
        }
    };
    let use_elements = matches!(fx.mode, ForXmlMode::Path(_)) || fx.elements;
    let json_esc = |s: &str| {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    };
    let opt_str = |o: Option<&str>| match o {
        Some(s) => json_esc(s),
        None => "null".into(),
    };
    let cols_json: Vec<String> = sub.columns.iter().map(|c| json_esc(&c.name)).collect();
    let spec_json = format!(
        "{{\"row_tag\":{},\"root\":{},\"use_elements\":{},\"xsinil\":{},\"cols\":[{}]}}",
        opt_str(row_tag.as_deref()),
        opt_str(fx.root.as_deref()),
        use_elements,
        fx.elements_xsinil,
        cols_json.join(",")
    );
    let spec_idx = ctx.push_param(SqlValue::String(spec_json));
    let arr_args: Vec<String> = sub
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let cname = if c.name.is_empty() {
                format!("column_{}", i + 1)
            } else {
                c.name.clone()
            };
            format!("tsql_json_safe(__fx.{})", sqlite_ident(&cname))
        })
        .collect();
    let sql = format!(
        "tsql_for_xml(?{spec_idx}, COALESCE((SELECT json_group_array(json_array({})) FROM ({}) AS __fx), '[]'))",
        arr_args.join(", "),
        sub.sql
    );
    Ok(crate::expr::BoundExpr {
        sql,
        sql_type: SqlType::Xml,
        nullable: true,
    })
}

pub fn expr_is_raw_json_in_ctx(e: &Expr, ctx: &BindContext<'_>) -> bool {
    match e {
        Expr::FunctionCall { name, .. } => matches!(
            name.table_name().to_ascii_uppercase().as_str(),
            "JSON_QUERY" | "JSON_MODIFY" | "JSON_OBJECT" | "JSON_ARRAY"
        ),
        Expr::Subquery(sel) => {
            sel.for_json
                .as_ref()
                .is_some_and(|fj| !fj.without_array_wrapper)
                || ctx.last_subquery_is_raw_json
        }
        Expr::Ident(id) => ctx.lookup_raw_json_col(None, id),
        Expr::CompoundIdent(parts) if !parts.is_empty() => {
            let cname = parts[parts.len() - 1].as_str();
            let qual = if parts.len() >= 2 {
                Some(parts[parts.len() - 2].as_str())
            } else {
                None
            };
            ctx.lookup_raw_json_col(qual, cname)
        }
        _ => false,
    }
}

pub fn expr_is_raw_json(e: &Expr) -> bool {
    match e {
        Expr::FunctionCall { name, .. } => matches!(
            name.table_name().to_ascii_uppercase().as_str(),
            "JSON_QUERY" | "JSON_MODIFY" | "JSON_OBJECT" | "JSON_ARRAY"
        ),
        Expr::Subquery(sel) => sel
            .for_json
            .as_ref()
            .is_some_and(|fj| !fj.without_array_wrapper),
        _ => false,
    }
}

pub fn select_json_col_flags(sel: &SelectStmt) -> Vec<bool> {
    if let SetExpr::Query(q) = &sel.body
        && q.projection
            .iter()
            .all(|item| matches!(item, SelectItem::Expr { .. }))
    {
        q.projection
            .iter()
            .filter_map(|item| match item {
                SelectItem::Expr { expr, .. } => Some(expr_is_raw_json(expr)),
                _ => None,
            })
            .collect()
    } else {
        Vec::new()
    }
}

pub(crate) fn lower_for_json_scalar(
    sq: &SelectStmt,
    fj: &ForJsonSpec,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<crate::expr::BoundExpr, SqlError> {
    let mut inner_sel = sq.clone();
    inner_sel.for_json = None;
    let sub = lower_correlated_subquery(&inner_sel, ctx, outer_scope)?;
    if !fj.auto_mode && sub.columns.iter().any(|c| c.name.is_empty()) {
        return Err(SqlError::new(
            13600,
            16,
            1,
            "Column expressions and data sources without names or aliases cannot be formatted as JSON text using FOR JSON clause. Add alias to the unnamed column or table.",
        ));
    }
    let json_flags = &sub.col_is_raw_json;
    let json_esc = |s: &str| {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for ch in s.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    };
    let opt_str = |o: Option<&str>| match o {
        Some(s) => json_esc(s),
        None => "null".into(),
    };
    let cols_json: Vec<String> = sub
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let kind = if json_flags.get(i).copied().unwrap_or(false) {
                "json"
            } else {
                match &c.sql_type {
                    SqlType::Bit => "bit",
                    SqlType::UniqueIdentifier => "guid",
                    _ => "other",
                }
            };
            format!("{{\"name\":{},\"kind\":\"{kind}\"}}", json_esc(&c.name))
        })
        .collect();
    let arr_args: Vec<String> = sub
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let cname = if c.name.is_empty() {
                format!("column_{}", i + 1)
            } else {
                c.name.clone()
            };
            format!("tsql_json_safe(__fj.{})", sqlite_ident(&cname))
        })
        .collect();
    let chunked = arr_args.len() > 80;
    let row_expr = if !chunked {
        format!("json_array({})", arr_args.join(", "))
    } else {
        let chunk_exprs: Vec<String> = arr_args
            .chunks(80)
            .map(|ch| format!("json_array({})", ch.join(", ")))
            .collect();
        format!("json_array({})", chunk_exprs.join(", "))
    };
    let spec_json = format!(
        "{{\"auto_mode\":{},\"include_null_values\":{},\"without_array_wrapper\":{},\"root\":{},\"chunked\":{},\"cols\":[{}]}}",
        fj.auto_mode,
        fj.include_null_values,
        fj.without_array_wrapper,
        opt_str(fj.root.as_deref()),
        chunked,
        cols_json.join(",")
    );
    let spec_idx = ctx.push_param(SqlValue::String(spec_json));
    let sql = format!(
        "tsql_for_json(?{spec_idx}, COALESCE((SELECT json_group_array({row_expr}) FROM ({}) AS __fj), '[]'))",
        sub.sql
    );
    Ok(crate::expr::BoundExpr {
        sql,
        sql_type: SqlType::NVarChar(None),
        nullable: true,
    })
}

pub(crate) fn lower_for_xml_path_scalar(
    q: &QuerySpec,
    order_by: &[OrderByExpr],
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<crate::expr::BoundExpr, SqlError> {
    let mut from_parts = Vec::new();
    let mut scope = Vec::new();
    let aliases_start = ctx.table_aliases.len();
    let saved_cur_raw = std::mem::take(&mut ctx.cur_raw_json_cols);
    for tref in &q.from {
        let (part_sql, part_scope) = lower_table_ref(tref, ctx, outer_scope)?;
        from_parts.push(part_sql);
        scope.extend(part_scope);
    }
    let local_aliases: Vec<(String, TableMeta)> = ctx.table_aliases[aliases_start..].to_vec();
    let mut expr_scope = scope.clone();
    expr_scope.extend(outer_scope.iter().cloned());
    expr_scope.extend(ctx.outer_scope.iter().cloned());

    let val_expr = match q.projection.first() {
        Some(SelectItem::Expr { expr, .. }) => lower_expr(expr, ctx, &expr_scope)?.sql,
        _ => "''".into(),
    };
    let order_clause = if order_by.is_empty() {
        String::new()
    } else {
        let mut obs = Vec::new();
        for o in order_by {
            let bo = lower_expr(&o.expr, ctx, &expr_scope)?;
            let dir = if o.asc { "ASC" } else { "DESC" };
            obs.push(format!("{} {dir}", bo.sql));
        }
        format!(" ORDER BY {}", obs.join(", "))
    };
    let mut sql = format!("(SELECT COALESCE(GROUP_CONCAT(COALESCE(({val_expr}), ''), ''{order_clause}), '')");
    if !from_parts.is_empty() {
        sql.push_str(" FROM ");
        sql.push_str(&from_parts.join(", "));
    }
    let rls_aliases: Vec<(Option<String>, TableMeta)> = local_aliases
        .iter()
        .map(|(q, m)| (Some(q.clone()), m.clone()))
        .collect();
    let rls_conds = collect_rls_predicates(&rls_aliases, &expr_scope, ctx)?;
    let mut where_parts = Vec::new();
    if let Some(w) = &q.where_clause {
        let bw = lower_expr(w, ctx, &expr_scope)?;
        where_parts.push(bw.sql);
    }
    where_parts.extend(rls_conds);
    if !where_parts.is_empty() {
        sql.push_str(&format!(" WHERE {}", where_parts.join(" AND ")));
    }
    sql.push(')');
    ctx.cur_raw_json_cols = saved_cur_raw;
    ctx.table_aliases.truncate(aliases_start);
    Ok(crate::expr::BoundExpr {
        sql,
        sql_type: SqlType::NVarChar(None),
        nullable: true,
    })
}

fn lower_table_ref(
    tref: &TableRef,
    ctx: &mut BindContext<'_>,
    initial_outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    let (mut sql, mut scope) = lower_table_factor(&tref.factor, ctx, initial_outer_scope)?;

    for j in &tref.joins {
        if matches!(j.join_type, JoinType::CrossApply | JoinType::OuterApply) {
            let join_kw = if matches!(j.join_type, JoinType::OuterApply) {
                "LEFT JOIN"
            } else {
                "JOIN"
            };
            let mut combined_outer = scope.clone();
            combined_outer.extend(initial_outer_scope.iter().cloned());
            combined_outer.extend(ctx.outer_scope.iter().cloned());
            match &j.right {
                TableFactor::Derived {
                    query,
                    alias,
                    columns,
                } => {
                    let (rsql, rscope) =
                        lower_apply_derived(query, alias, columns, ctx, &combined_outer)?;
                    scope.extend(rscope);
                    sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                    continue;
                }
                TableFactor::Values {
                    rows,
                    alias,
                    columns,
                } => {
                    let (rsql, rscope) =
                        lower_apply_values(rows, alias, columns, ctx, &combined_outer)?;
                    scope.extend(rscope);
                    sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                    continue;
                }
                TableFactor::TableFunction { name, args, alias, .. } => {
                    let fn_upper = name.table_name().to_ascii_uppercase();
                    if fn_upper != "OPENJSON"
                        && fn_upper != "STRING_SPLIT"
                        && fn_upper != "MAX_CONNECTIONS"
                        && fn_upper != "REGEXP_MATCHES"
                        && fn_upper != "REGEXP_SPLIT_TO_TABLE"
                        && !fn_upper.starts_with("CHANGETABLE")
                        && !fn_upper.starts_with("FN_CDC_")
                        && fn_upper != "GENERATE_SERIES"
                        && fn_upper != "OPENXML"
                        && fn_upper != "FN_LISTEXTENDEDPROPERTY"
                        && fn_upper != "DM_DB_INDEX_PHYSICAL_STATS"
                    {
                        let schema = name.schema_name().unwrap_or(ctx.default_schema);
                        let tbl = name.table_name();
                        let tvf_opt = ctx.find_module_cached(schema, tbl, Some("IF"))?.or_else(|| {
                            if name.schema_name().is_none() {
                                ctx.find_module_cached("dbo", tbl, Some("IF")).ok().flatten()
                            } else {
                                None
                            }
                        });
                        if let Some(m) = tvf_opt
                            && let Ok(batch) = pockettsql_parser::parse_batch(&m.definition)
                            && let Some(Stmt::CreateFunction(cf)) = batch.statements.first()
                            && let FunctionKind::InlineTable { query } = &cf.kind
                        {
                            let mut subst = HashMap::new();
                            for (i, p) in cf.params.iter().enumerate() {
                                let arg_e = args
                                    .get(i)
                                    .cloned()
                                    .or_else(|| p.default.clone())
                                    .unwrap_or(Expr::Null);
                                let bound_arg = if matches!(arg_e, Expr::Null) {
                                    arg_e
                                } else {
                                    Expr::Cast {
                                        expr: Box::new(arg_e),
                                        sql_type: p.sql_type.clone(),
                                        is_try: false,
                                    }
                                };
                                subst.insert(p.name.to_ascii_lowercase(), bound_arg);
                            }
                            let rewritten = subst_select(query, &subst);
                            let qual = alias.clone().unwrap_or_else(|| tbl.to_string());
                            let (rsql, rscope) =
                                lower_apply_derived(&rewritten, &qual, &[], ctx, &combined_outer)?;
                            scope.extend(rscope);
                            sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                            continue;
                        }
                        let mstv_opt = ctx.find_module_cached(schema, tbl, Some("TF"))?.or_else(|| {
                            if name.schema_name().is_none() {
                                ctx.find_module_cached("dbo", tbl, Some("TF")).ok().flatten()
                            } else {
                                None
                            }
                        });
                        if let Some(m) = mstv_opt
                            && let Ok(batch) = pockettsql_parser::parse_batch(&m.definition)
                            && let Some(Stmt::CreateFunction(cf)) = batch.statements.first()
                            && matches!(cf.kind, FunctionKind::MultiStatementTable { .. })
                        {
                            let qual = alias.clone().unwrap_or_else(|| tbl.to_string());
                            let (rsql, rscope) = lower_mstvf_table_factor(
                                &m,
                                cf,
                                args,
                                &qual,
                                ctx,
                                &combined_outer,
                            )?;
                            scope.extend(rscope);
                            sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                            continue;
                        }
                        let qual = alias.clone().unwrap_or_else(|| tbl.to_string());
                        if let Some(res) = try_lower_scalar_fn_as_table_factor(
                            name,
                            args,
                            &qual,
                            ctx,
                            &combined_outer,
                        ) {
                            let (rsql, rscope) = res?;
                            scope.extend(rscope);
                            sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                            continue;
                        }
                    } else if matches!(
                        fn_upper.as_str(),
                        "FN_LISTEXTENDEDPROPERTY"
                            | "FN_HELPCOLLATIONS"
                            | "FN_MAPPED_SYSTEM_ERROR_LIST"
                    ) {
                        let qual = alias
                            .clone()
                            .unwrap_or_else(|| name.table_name().to_string());
                        let (inner_sql, cols) = lower_builtin_catalog_tvf(
                            &fn_upper,
                            args,
                            ctx,
                            &combined_outer,
                        )?
                        .unwrap();
                        let (rsql, rscope) = wrap_inner_subquery_apply(
                            &inner_sql,
                            &cols,
                            &qual,
                            ctx,
                        );
                        scope.extend(rscope);
                        sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
                        continue;
                    }
                }
                _ => {}
            }
        }
        let join_kw = match j.join_type {
            JoinType::Inner => "INNER JOIN",
            JoinType::Left => "LEFT JOIN",
            JoinType::Right => "RIGHT JOIN",
            JoinType::Full => "FULL OUTER JOIN",
            JoinType::Cross | JoinType::CrossApply => "CROSS JOIN",
            JoinType::OuterApply => "LEFT JOIN",
        };
        let (rsql, rscope) = lower_table_factor(&j.right, ctx, &scope)?;
        scope.extend(rscope);
        sql.push_str(&format!(" {join_kw} {rsql}"));
        if let Some(on) = &j.on {
            let bon = lower_expr(on, ctx, &scope)?;
            sql.push_str(&format!(" ON {}", bon.sql));
        } else if matches!(j.join_type, JoinType::OuterApply) {
            sql.push_str(" ON 1=1");
        }
    }

    Ok((sql, scope))
}

type TvfColSpec = (String, SqlType, bool);

fn lower_apply_derived(
    query: &SelectStmt,
    alias: &str,
    columns: &[String],
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    if let Some(fx) = &query.for_xml {
        let bx = lower_for_xml_scalar(query, fx, ctx, outer_scope)?;
        let cname = columns
            .first()
            .cloned()
            .unwrap_or_else(|| "XML_F52E2B61-18A1-11d1-B105-00805F49916B".into());
        let inner_sql = format!("SELECT ({}) AS {}", bx.sql, sqlite_ident(&cname));
        return Ok(wrap_inner_subquery_apply(
            &inner_sql,
            &[(cname, SqlType::NVarChar(None), true)],
            alias,
            ctx,
        ));
    }
    if let Some(fj) = &query.for_json {
        let bx = lower_for_json_scalar(query, fj, ctx, outer_scope)?;
        let cname = columns
            .first()
            .cloned()
            .unwrap_or_else(|| "JSON_F52E2B61-18A1-11d1-B105-00805F49916B".into());
        ctx.record_raw_json_cols(
            alias,
            std::slice::from_ref(&cname),
            &[!fj.without_array_wrapper],
        );
        let inner_sql = format!("SELECT ({}) AS {}", bx.sql, sqlite_ident(&cname));
        return Ok(wrap_inner_subquery_apply(
            &inner_sql,
            &[(cname, SqlType::NVarChar(None), true)],
            alias,
            ctx,
        ));
    }
    let sub = lower_correlated_subquery(query, ctx, outer_scope)?;
    let cols: Vec<TvfColSpec> = sub
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let src_col = if c.name.is_empty() {
                format!("column_{}", i + 1)
            } else {
                c.name.clone()
            };
            (src_col, c.sql_type.clone(), c.nullable)
        })
        .collect();
    let dst_names: Vec<String> = sub
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| columns.get(i).cloned().unwrap_or_else(|| c.name.clone()))
        .collect();
    ctx.record_raw_json_cols(alias, &dst_names, &sub.col_is_raw_json);
    let (sql, mut scope) = wrap_inner_subquery_apply(&sub.sql, &cols, alias, ctx);
    for (sc, dst) in scope.iter_mut().zip(columns.iter()) {
        sc.display_name = dst.clone();
        sc.physical_name = dst.clone();
    }
    Ok((sql, scope))
}

fn wrap_inner_subquery_apply(
    inner_sql: &str,
    cols: &[TvfColSpec],
    alias: &str,
    ctx: &mut BindContext<'_>,
) -> (String, Vec<ScopeColumn>) {
    let q_ident = sqlite_ident(alias);
    let mut pairs = Vec::with_capacity(cols.len());
    let mut scope = Vec::with_capacity(cols.len());
    for (i, (cname, sql_type, _nullable)) in cols.iter().enumerate() {
        let key = format!("c{i}");
        pairs.push(format!("'{key}', tsql_json_safe(__ap_row.{})", sqlite_ident(cname)));
        let path_idx = ctx.push_param(SqlValue::String(format!("$.{key}")));
        let spec_idx = ctx.push_param(SqlValue::String(sql_type.serialize_spec()));
        scope.push(ScopeColumn {
            qualifier: Some(alias.to_string()),
            display_name: cname.clone(),
            physical_name: cname.clone(),
            sql_type: sql_type.clone(),
            nullable: true,
            is_identity: false,
            computed_sql: Some(format!(
                "tsql_convert(?{spec_idx}, tsql_json_unbox(json_extract({q_ident}.\"value\", ?{path_idx})), 0, 0)"
            )),
        });
    }
    let sql = format!(
        "json_each((SELECT COALESCE(json_group_array(json_object({})), '[]') FROM ({inner_sql}) AS __ap_row)) AS {q_ident}",
        pairs.join(", "),
    );
    (sql, scope)
}

fn lower_builtin_catalog_tvf(
    fn_upper: &str,
    args: &[Expr],
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<Option<(String, Vec<TvfColSpec>)>, SqlError> {
    match fn_upper {
        "FN_LISTEXTENDEDPROPERTY" => {
            lower_fn_listextendedproperty_inner(args, ctx, outer_scope).map(Some)
        }
        "FN_HELPCOLLATIONS" => {
            let rows = [
                ("SQL_Latin1_General_CP1_CI_AS", "Latin1-General, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive for Unicode Data, SQL Server Sort Order 52 on Code Page 1252 for non-Unicode Data"),
                ("SQL_Latin1_General_CP1_CS_AS", "Latin1-General, case-sensitive, accent-sensitive, kanatype-insensitive, width-insensitive for Unicode Data, SQL Server Sort Order 51 on Code Page 1252 for non-Unicode Data"),
                ("SQL_Latin1_General_CP1_CI_AI", "Latin1-General, case-insensitive, accent-insensitive, kanatype-insensitive, width-insensitive for Unicode Data"),
                ("Latin1_General_CI_AS", "Latin1-General, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive"),
                ("Latin1_General_CS_AS", "Latin1-General, case-sensitive, accent-sensitive, kanatype-insensitive, width-insensitive"),
                ("Latin1_General_BIN", "Latin1-General, binary sort"),
                ("Latin1_General_BIN2", "Latin1-General, binary code point comparison sort"),
                ("Latin1_General_100_CI_AS_SC_UTF8", "Latin1-General-100, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive, supplementary characters, UTF8"),
                ("Turkish_CI_AS", "Turkish, case-insensitive, accent-sensitive, kanatype-insensitive, width-insensitive"),
                ("Turkish_CS_AS", "Turkish, case-sensitive, accent-sensitive, kanatype-insensitive, width-insensitive"),
            ];
            let mut union_parts = Vec::with_capacity(rows.len());
            for (cname, cdesc) in rows {
                let i1 = ctx.push_param(SqlValue::String(cname.into()));
                let i2 = ctx.push_param(SqlValue::String(cdesc.into()));
                union_parts.push(format!("SELECT ?{i1} AS \"name\", ?{i2} AS \"description\""));
            }
            let cols = vec![
                ("name".into(), SqlType::NVarChar(Some(128)), false),
                ("description".into(), SqlType::NVarChar(Some(1000)), false),
            ];
            Ok(Some((union_parts.join(" UNION ALL "), cols)))
        }
        "FN_MAPPED_SYSTEM_ERROR_LIST" => {
            let rows = [
                ("22012", "Divide by zero error encountered.", 8134i32),
                ("23505", "Violation of PRIMARY KEY/UNIQUE constraint.", 2627),
                ("23503", "The statement conflicted with the FOREIGN KEY constraint.", 547),
                ("23502", "Cannot insert the value NULL into column.", 515),
                ("22001", "String or binary data would be truncated.", 8152),
                ("22003", "Arithmetic overflow error converting expression.", 8115),
                ("40P01", "Transaction was deadlocked on lock resources.", 1205),
                ("42P01", "Invalid object name.", 208),
                ("42703", "Invalid column name.", 207),
                ("42501", "The permission was denied on the object.", 229),
            ];
            let mut union_parts = Vec::with_capacity(rows.len());
            for (sqlstate, msg, code) in rows {
                let i1 = ctx.push_param(SqlValue::String(sqlstate.into()));
                let i2 = ctx.push_param(SqlValue::String(msg.into()));
                let i3 = ctx.push_param(SqlValue::Int(code));
                union_parts.push(format!(
                    "SELECT ?{i1} AS \"pg_sql_state\", ?{i2} AS \"error_message\", ?{i3} AS \"sql_error_code\""
                ));
            }
            let cols = vec![
                ("pg_sql_state".into(), SqlType::VarChar(Some(5)), false),
                ("error_message".into(), SqlType::NVarChar(Some(4000)), false),
                ("sql_error_code".into(), SqlType::Int, false),
            ];
            Ok(Some((union_parts.join(" UNION ALL "), cols)))
        }
        _ => Ok(None),
    }
}

fn lower_fn_listextendedproperty_inner(
    args: &[Expr],
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<TvfColSpec>), SqlError> {
    if args.len() < 7 {
        return Err(SqlError::new(
            313,
            16,
            2,
            "An insufficient number of arguments were supplied for the procedure or function sys.fn_listextendedproperty.",
        ));
    }
    if args.len() > 7 {
        return Err(SqlError::new(
            8144,
            16,
            10,
            "Procedure or function sys.fn_listextendedproperty has too many arguments specified.",
        ));
    }
    let p_name = lower_expr(&args[0], ctx, outer_scope)?.sql;
    let l0_t = lower_expr(&args[1], ctx, outer_scope)?.sql;
    let l0_n = lower_expr(&args[2], ctx, outer_scope)?.sql;
    let l1_t = lower_expr(&args[3], ctx, outer_scope)?.sql;
    let l1_n = lower_expr(&args[4], ctx, outer_scope)?.sql;
    let l2_t = lower_expr(&args[5], ctx, outer_scope)?.sql;
    let l2_n = lower_expr(&args[6], ctx, outer_scope)?.sql;

    let inner_sql = format!(
        "SELECT \
            CASE \
                WHEN ep.class = 0 THEN NULL \
                WHEN ep.class = 3 THEN 'SCHEMA' \
                WHEN ep.class = 1 AND ep.minor_id > 0 THEN 'COLUMN' \
                WHEN t1.object_id IS NOT NULL THEN 'TABLE' \
                WHEN m1.object_type = 'V' THEN 'VIEW' \
                WHEN m1.object_type = 'P' THEN 'PROCEDURE' \
                WHEN m1.object_type IN ('FN','IF','TF') THEN 'FUNCTION' \
                WHEN m1.object_type = 'TR' THEN 'TRIGGER' \
                ELSE UPPER(CAST(COALESCE(({l1_t}), 'OBJECT') AS TEXT)) \
            END AS \"objtype\", \
            CASE \
                WHEN ep.class = 0 THEN NULL \
                WHEN ep.class = 3 THEN s0.name \
                WHEN ep.minor_id > 0 THEN c2.name \
                ELSE COALESCE(t1.name, m1.name) \
            END AS \"objname\", \
            ep.name AS \"name\", \
            ep.value AS \"value\" \
         FROM __sys_extended_properties ep \
         LEFT JOIN __sys_schemas s0 ON ep.class = 3 AND s0.schema_id = ep.major_id \
         LEFT JOIN __sys_tables t1 ON ep.class = 1 AND t1.object_id = ep.major_id \
         LEFT JOIN __sys_modules m1 ON ep.class = 1 AND m1.object_id = ep.major_id \
         LEFT JOIN __sys_schemas s1 ON s1.schema_id = COALESCE(t1.schema_id, m1.schema_id) \
         LEFT JOIN __sys_columns c2 ON ep.class = 1 AND ep.minor_id > 0 AND c2.object_id = ep.major_id AND c2.column_id = ep.minor_id \
         WHERE (({p_name}) IS NULL OR ep.name = ({p_name}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
           AND ( \
               (({l0_t}) IS NULL AND ({l0_n}) IS NULL AND ({l1_t}) IS NULL AND ({l1_n}) IS NULL AND ({l2_t}) IS NULL AND ({l2_n}) IS NULL AND ep.class = 0) \
               OR (({l0_t}) IS NOT NULL AND ({l1_t}) IS NULL AND ({l1_n}) IS NULL AND ({l2_t}) IS NULL AND ({l2_n}) IS NULL AND ep.class = 3 \
                   AND (({l0_n}) IS NULL OR s0.name = ({l0_n}) COLLATE SQL_Latin1_General_CP1_CI_AS)) \
               OR (({l0_t}) IS NOT NULL AND ({l1_t}) IS NOT NULL AND ({l2_t}) IS NULL AND ({l2_n}) IS NULL \
                   AND ep.class = 1 AND ep.minor_id = 0 AND (t1.object_id IS NOT NULL OR m1.object_id IS NOT NULL) \
                   AND (({l0_n}) IS NULL OR s1.name = ({l0_n}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                   AND (({l1_n}) IS NULL OR COALESCE(t1.name, m1.name) = ({l1_n}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                   AND (UPPER(CAST(({l1_t}) AS TEXT)) = CASE WHEN t1.object_id IS NOT NULL THEN 'TABLE' WHEN m1.object_type = 'V' THEN 'VIEW' WHEN m1.object_type = 'P' THEN 'PROCEDURE' WHEN m1.object_type IN ('FN','IF','TF') THEN 'FUNCTION' WHEN m1.object_type = 'TR' THEN 'TRIGGER' ELSE UPPER(CAST(({l1_t}) AS TEXT)) END)) \
               OR (({l0_t}) IS NOT NULL AND ({l1_t}) IS NOT NULL AND ({l2_t}) IS NOT NULL \
                   AND ep.class = 1 AND ep.minor_id > 0 AND c2.object_id IS NOT NULL \
                   AND (({l0_n}) IS NULL OR s1.name = ({l0_n}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                   AND (({l1_n}) IS NULL OR COALESCE(t1.name, m1.name) = ({l1_n}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                   AND (({l2_n}) IS NULL OR c2.name = ({l2_n}) COLLATE SQL_Latin1_General_CP1_CI_AS) \
                   AND UPPER(CAST(({l2_t}) AS TEXT)) = 'COLUMN') \
           )"
    );
    let cols = vec![
        ("objtype".into(), SqlType::NVarChar(Some(128)), true),
        ("objname".into(), SqlType::NVarChar(Some(128)), true),
        ("name".into(), SqlType::NVarChar(Some(128)), false),
        ("value".into(), SqlType::NVarChar(None), true),
    ];
    Ok((inner_sql, cols))
}

fn lower_apply_values(
    rows: &[Vec<Expr>],
    alias: &str,
    columns: &[String],
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    if rows.is_empty() {
        return Err(SqlError::syntax("VALUES clause cannot be empty.", 1));
    }
    let mut row_objs = Vec::with_capacity(rows.len());
    let mut col_types: Vec<(String, SqlType)> = Vec::new();
    for (r_idx, row) in rows.iter().enumerate() {
        let mut kv_pairs = Vec::with_capacity(row.len());
        for (c_idx, expr) in row.iter().enumerate() {
            let be = lower_expr(expr, ctx, outer_scope)?;
            let key = format!("c{c_idx}");
            kv_pairs.push(format!("'{key}', tsql_json_safe({})", be.sql));
            if r_idx == 0 {
                let cname = columns
                    .get(c_idx)
                    .cloned()
                    .unwrap_or_else(|| format!("col_{}", c_idx + 1));
                col_types.push((cname, be.sql_type));
            }
        }
        row_objs.push(format!("json_object({})", kv_pairs.join(", ")));
    }
    let q_ident = sqlite_ident(alias);
    let mut scope = Vec::with_capacity(col_types.len());
    for (i, (cname, sql_type)) in col_types.into_iter().enumerate() {
        let path_idx = ctx.push_param(SqlValue::String(format!("$.c{i}")));
        let spec_idx = ctx.push_param(SqlValue::String(sql_type.serialize_spec()));
        scope.push(ScopeColumn {
            qualifier: Some(alias.to_string()),
            display_name: cname.clone(),
            physical_name: cname,
            sql_type,
            nullable: true,
            is_identity: false,
            computed_sql: Some(format!(
                "tsql_convert(?{spec_idx}, tsql_json_unbox(json_extract({q_ident}.\"value\", ?{path_idx})), 0, 0)"
            )),
        });
    }
    let sql = format!("json_each(json_array({})) AS {q_ident}", row_objs.join(", "));
    Ok((sql, scope))
}

fn try_lower_scalar_fn_as_table_factor(
    name: &ObjectName,
    args: &[Expr],
    qual: &str,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Option<Result<(String, Vec<ScopeColumn>), SqlError>> {
    let schema = name.schema_name().unwrap_or(ctx.default_schema);
    let tbl = name.table_name();
    let is_user_scalar_fn = ctx
        .find_module_cached(schema, tbl, Some("FN"))
        .ok()
        .flatten()
        .is_some()
        || (name.schema_name().is_none()
            && ctx
                .find_module_cached("dbo", tbl, Some("FN"))
                .ok()
                .flatten()
                .is_some());
    let is_builtin_candidate = name.schema_name().is_none()
        || name
            .schema_name()
            .is_some_and(|s| s.eq_ignore_ascii_case("sys") || s.eq_ignore_ascii_case("dbo"));
    if !is_user_scalar_fn && !is_builtin_candidate {
        return None;
    }
    let fn_expr = Expr::FunctionCall {
        name: name.clone(),
        distinct: false,
        args: args.iter().cloned().map(FunctionArg::Expr).collect(),
        within_group: None,
        over: None,
        ignore_nulls: false,
    };
    match lower_expr(&fn_expr, ctx, outer_scope) {
        Ok(be) => {
            let sql = format!("(SELECT {} AS \"col1\") AS {}", be.sql, sqlite_ident(qual));
            let scope = vec![ScopeColumn {
                qualifier: Some(qual.to_string()),
                display_name: String::new(),
                physical_name: "col1".into(),
                sql_type: be.sql_type,
                nullable: be.nullable,
                is_identity: false,
                computed_sql: None,
            }];
            Some(Ok((sql, scope)))
        }
        Err(e) => {
            if is_user_scalar_fn {
                Some(Err(e))
            } else {
                None
            }
        }
    }
}

fn lower_mstvf_table_factor(
    m: &ModuleMeta,
    cf: &pockettsql_parser::CreateFunctionStmt,
    args: &[Expr],
    qual: &str,
    ctx: &mut BindContext<'_>,
    arg_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    let FunctionKind::MultiStatementTable { columns, .. } = &cf.kind else {
        return Err(SqlError::invalid_object(&m.name));
    };
    let mut sql_args = Vec::with_capacity(cf.params.len() + 2);
    let s_idx = ctx.push_param(SqlValue::String(m.schema_name.clone()));
    let n_idx = ctx.push_param(SqlValue::String(m.name.clone()));
    sql_args.push(format!("?{s_idx}"));
    sql_args.push(format!("?{n_idx}"));
    for (i, p) in cf.params.iter().enumerate() {
        let explicit = args.get(i).and_then(|e| match e {
            Expr::Default => None,
            Expr::Ident(s) if s.eq_ignore_ascii_case("DEFAULT") => None,
            other => Some(other),
        });
        if let Some(arg_e) = explicit {
            sql_args.push(lower_expr(arg_e, ctx, arg_scope)?.sql);
        } else if let Some(def_e) = &p.default {
            sql_args.push(lower_expr(def_e, ctx, arg_scope)?.sql);
        } else {
            sql_args.push("NULL".into());
        }
    }
    let q_ident = sqlite_ident(qual);
    let sql = format!(
        "json_each(tsql_eval_mstvf_json({})) AS {q_ident}",
        sql_args.join(", ")
    );
    let scope = columns
        .iter()
        .enumerate()
        .map(|(i, col)| ScopeColumn {
            qualifier: Some(qual.to_string()),
            display_name: col.name.clone(),
            physical_name: col.name.clone(),
            sql_type: col.sql_type.clone(),
            nullable: col.nullable.unwrap_or(true),
            is_identity: col.identity.is_some(),
            computed_sql: Some(format!(
                "tsql_json_unbox(json_extract({q_ident}.\"value\", '$[{i}]'))"
            )),
        })
        .collect();
    Ok((sql, scope))
}

fn lower_table_factor(
    factor: &TableFactor,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    match factor {
        TableFactor::Table {
            name,
            system_time,
            tablesample,
            alias,
            ..
        } => {
            if name.parts.len() == 1 {
                let key = name.table_name().to_ascii_lowercase();
                if let Some(cte_cols) = ctx.ctes.get(&key) {
                    let qual = alias
                        .clone()
                        .unwrap_or_else(|| name.table_name().to_string());
                    let scope: Vec<ScopeColumn> = cte_cols
                        .iter()
                        .map(|c| ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: c.display_name.clone(),
                            physical_name: c.physical_name.clone(),
                            sql_type: c.sql_type.clone(),
                            nullable: c.nullable,
                            is_identity: c.is_identity,
                            computed_sql: None,
                        })
                        .collect();
                    if let Some(cte_raw) = ctx.ctes_raw_json.get(&key).cloned() {
                        let cte_names: Vec<String> =
                            scope.iter().map(|c| c.display_name.clone()).collect();
                        ctx.record_raw_json_cols(&qual, &cte_names, &cte_raw);
                    }
                    let sql = format!("{} AS {}", sqlite_ident(name.table_name()), sqlite_ident(&qual));
                    return Ok((sql, scope));
                }
            }

            match ctx.resolve_table_or_view(name) {
                Ok((phys, cols, meta_opt)) => {
                    let qual = alias
                        .clone()
                        .unwrap_or_else(|| name.table_name().to_string());
                    let temporal_opt = if system_time.is_some()
                        && let Some(meta) = &meta_opt
                    {
                        ctx.find_temporal_meta_cached(meta.object_id)?
                    } else {
                        None
                    };
                    if let Some(meta) = meta_opt {
                        ctx.table_aliases.push((qual.clone(), meta));
                    }
                    let sql = if let (Some(st_clause), Some(tm)) = (system_time, temporal_opt) {
                        let hist_ident = sqlite_ident(&tm.history_physical_name);
                        let sc = sqlite_ident(&tm.start_col);
                        let ec = sqlite_ident(&tm.end_col);
                        let col_list: Vec<String> =
                            cols.iter().map(|c| sqlite_ident(&c.name)).collect();
                        let col_csv = col_list.join(", ");
                        let union_src = format!(
                            "(SELECT {col_csv} FROM {phys} UNION ALL SELECT {col_csv} FROM {hist_ident})"
                        );
                        let pred = match st_clause {
                            pockettsql_parser::SystemTimeClause::All => "1 = 1".to_string(),
                            pockettsql_parser::SystemTimeClause::AsOf(e) => {
                                let eb = lower_expr(e, ctx, outer_scope)?;
                                format!("({sc} <= {} AND {} < {ec})", eb.sql, eb.sql)
                            }
                            pockettsql_parser::SystemTimeClause::FromTo(s, e) => {
                                let sb = lower_expr(s, ctx, outer_scope)?;
                                let eb = lower_expr(e, ctx, outer_scope)?;
                                format!("({sc} < {} AND {ec} > {})", eb.sql, sb.sql)
                            }
                            pockettsql_parser::SystemTimeClause::Between(s, e) => {
                                let sb = lower_expr(s, ctx, outer_scope)?;
                                let eb = lower_expr(e, ctx, outer_scope)?;
                                format!("({sc} <= {} AND {ec} > {})", eb.sql, sb.sql)
                            }
                            pockettsql_parser::SystemTimeClause::ContainedIn(s, e) => {
                                let sb = lower_expr(s, ctx, outer_scope)?;
                                let eb = lower_expr(e, ctx, outer_scope)?;
                                format!("({sc} >= {} AND {ec} <= {})", sb.sql, eb.sql)
                            }
                        };
                        format!(
                            "(SELECT {col_csv} FROM {union_src} WHERE {pred}) AS {}",
                            sqlite_ident(&qual)
                        )
                    } else if let Some(ts) = tablesample {
                        let val_sql = lower_expr(&ts.expr, ctx, outer_scope)?.sql;
                        let seed_sql = match &ts.repeatable {
                            Some(se) => lower_expr(se, ctx, outer_scope)?.sql,
                            None => "NULL".to_string(),
                        };
                        let col_list: Vec<String> =
                            cols.iter().map(|c| sqlite_ident(&c.name)).collect();
                        let col_csv = if col_list.is_empty() {
                            "*".to_string()
                        } else {
                            col_list.join(", ")
                        };
                        let sub_sql = if ts.is_percent {
                            format!(
                                "(SELECT {col_csv} FROM {phys} WHERE tsql_tablesample_keep(rowid, {val_sql}, 1, {seed_sql}) = 1)"
                            )
                        } else {
                            format!(
                                "(SELECT {col_csv} FROM {phys} ORDER BY tsql_tablesample_keep(rowid, 0, 0, {seed_sql}), rowid LIMIT CAST(({val_sql}) AS INTEGER))"
                            )
                        };
                        format!("{sub_sql} AS {}", sqlite_ident(&qual))
                    } else {
                        format!("{phys} AS {}", sqlite_ident(&qual))
                    };
                    let scope = cols
                        .into_iter()
                        .map(|c| ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: c.name.clone(),
                            physical_name: c.name,
                            sql_type: c.sql_type,
                            nullable: c.nullable,
                            is_identity: c.is_identity,
                            computed_sql: None,
                        })
                        .collect();
                    Ok((sql, scope))
                }
                Err(orig_err) => {
                    // Check user-defined VIEW in __sys_modules (following synonyms if any)
                    let view_obj = ctx.resolve_synonym_target(name)?.unwrap_or_else(|| name.clone());
                    let schema = view_obj.schema_name().unwrap_or(ctx.default_schema);
                    let tbl = view_obj.table_name();
                    let mod_opt = ctx.find_module_cached(schema, tbl, Some("V"))?.or_else(|| {
                        if view_obj.schema_name().is_none() {
                            ctx.find_module_cached("dbo", tbl, Some("V"))
                                .ok()
                                .flatten()
                        } else {
                            None
                        }
                    });
                    let Some(m) = mod_opt else {
                        if view_obj.schema_name().is_none()
                            && let Some((view_name, cols)) = resolve_system_view("sys", tbl)
                        {
                            let qual = alias
                                .clone()
                                .unwrap_or_else(|| name.table_name().to_string());
                            let sql = format!(
                                "{} AS {}",
                                sqlite_ident(view_name),
                                sqlite_ident(&qual)
                            );
                            let scope = cols
                                .into_iter()
                                .map(|c| ScopeColumn {
                                    qualifier: Some(qual.clone()),
                                    display_name: c.name.clone(),
                                    physical_name: c.name,
                                    sql_type: c.sql_type,
                                    nullable: c.nullable,
                                    is_identity: c.is_identity,
                                    computed_sql: None,
                                })
                                .collect();
                            return Ok((sql, scope));
                        }
                        return Err(orig_err);
                    };
                    let batch = pockettsql_parser::parse_batch(&m.definition)?;
                    let Some(pockettsql_parser::Stmt::CreateView(cv)) = batch.statements.first() else {
                        return Err(orig_err);
                    };
                    let prev_force = ctx.force_column_aliases;
                    ctx.force_column_aliases = true;
                    let sub_res = lower_select_with_ctx(&cv.query, ctx);
                    ctx.force_column_aliases = prev_force;
                    let sub = sub_res?;
                    let qual = alias.clone().unwrap_or_else(|| tbl.to_string());
                    let view_col_names: Vec<String> = sub
                        .columns
                        .iter()
                        .enumerate()
                        .map(|(i, c)| cv.columns.get(i).cloned().unwrap_or_else(|| c.name.clone()))
                        .collect();
                    ctx.record_raw_json_cols(&qual, &view_col_names, &sub.col_is_raw_json);
                    let scope = sub
                        .columns
                        .iter()
                        .enumerate()
                        .map(|(i, c)| {
                            let cname = cv.columns.get(i).cloned().unwrap_or_else(|| c.name.clone());
                            ScopeColumn {
                                qualifier: Some(qual.clone()),
                                display_name: cname,
                                physical_name: c.name.clone(),
                                sql_type: c.sql_type.clone(),
                                nullable: c.nullable,
                                is_identity: c.is_identity,
                                computed_sql: None,
                            }
                        })
                        .collect();
                    let sql = format!("({}) AS {}", sub.sql, sqlite_ident(&qual));
                    Ok((sql, scope))
                }
            }
        }
        TableFactor::Derived {
            query,
            alias,
            columns,
        } => {
            if let Some(fx) = &query.for_xml {
                let bx = lower_for_xml_scalar(query, fx, ctx, &[])?;
                let cname = columns
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "XML_F52E2B61-18A1-11d1-B105-00805F49916B".into());
                let sql = format!(
                    "(SELECT ({}) AS {}) AS {}",
                    bx.sql,
                    sqlite_ident(&cname),
                    sqlite_ident(alias)
                );
                let scope = vec![ScopeColumn {
                    qualifier: Some(alias.clone()),
                    display_name: cname.clone(),
                    physical_name: cname,
                    sql_type: SqlType::NVarChar(None),
                    nullable: true,
                    is_identity: false,
                    computed_sql: None,
                }];
                return Ok((sql, scope));
            }
            if let Some(fj) = &query.for_json {
                let bx = lower_for_json_scalar(query, fj, ctx, &[])?;
                let cname = columns
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "JSON_F52E2B61-18A1-11d1-B105-00805F49916B".into());
                ctx.record_raw_json_cols(
                    alias,
                    std::slice::from_ref(&cname),
                    &[!fj.without_array_wrapper],
                );
                let sql = format!(
                    "(SELECT ({}) AS {}) AS {}",
                    bx.sql,
                    sqlite_ident(&cname),
                    sqlite_ident(alias)
                );
                let scope = vec![ScopeColumn {
                    qualifier: Some(alias.clone()),
                    display_name: cname.clone(),
                    physical_name: cname,
                    sql_type: SqlType::NVarChar(None),
                    nullable: true,
                    is_identity: false,
                    computed_sql: None,
                }];
                return Ok((sql, scope));
            }
            let prev_force = ctx.force_column_aliases;
            ctx.force_column_aliases = true;
            let sub_res = lower_select_with_ctx(query, ctx);
            ctx.force_column_aliases = prev_force;
            let sub = sub_res?;
            if !columns.is_empty() {
                let dst_names: Vec<String> = sub
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| columns.get(i).cloned().unwrap_or_else(|| c.name.clone()))
                    .collect();
                ctx.record_raw_json_cols(alias, &dst_names, &sub.col_is_raw_json);
                let mut proj_parts = Vec::with_capacity(sub.columns.len());
                let mut scope = Vec::with_capacity(sub.columns.len());
                for (i, c) in sub.columns.iter().enumerate() {
                    let dst = columns.get(i).cloned().unwrap_or_else(|| c.name.clone());
                    proj_parts.push(format!(
                        "__d.{} AS {}",
                        sqlite_ident(&c.name),
                        sqlite_ident(&dst)
                    ));
                    scope.push(ScopeColumn {
                        qualifier: Some(alias.clone()),
                        display_name: dst.clone(),
                        physical_name: dst,
                        sql_type: c.sql_type.clone(),
                        nullable: c.nullable,
                        is_identity: c.is_identity,
                        computed_sql: None,
                    });
                }
                let sql = format!(
                    "(SELECT {} FROM ({}) AS __d) AS {}",
                    proj_parts.join(", "),
                    sub.sql,
                    sqlite_ident(alias)
                );
                Ok((sql, scope))
            } else {
                let col_names: Vec<String> = sub.columns.iter().map(|c| c.name.clone()).collect();
                ctx.record_raw_json_cols(alias, &col_names, &sub.col_is_raw_json);
                let scope = sub
                    .columns
                    .iter()
                    .map(|c| ScopeColumn {
                        qualifier: Some(alias.clone()),
                        display_name: c.name.clone(),
                        physical_name: c.name.clone(),
                        sql_type: c.sql_type.clone(),
                        nullable: c.nullable,
                        is_identity: c.is_identity,
                        computed_sql: None,
                    })
                    .collect();
                let sql = format!("({}) AS {}", sub.sql, sqlite_ident(alias));
                Ok((sql, scope))
            }
        }
        TableFactor::Values {
            rows,
            alias,
            columns,
        } => {
            if rows.is_empty() {
                return Err(SqlError::syntax("VALUES clause cannot be empty.", 1));
            }
            let mut combined_scope = outer_scope.to_vec();
            combined_scope.extend(ctx.outer_scope.iter().cloned());
            let mut row_selects = Vec::with_capacity(rows.len());
            let mut col_types = Vec::new();
            for (r_idx, row) in rows.iter().enumerate() {
                let mut proj = Vec::with_capacity(row.len());
                for (c_idx, expr) in row.iter().enumerate() {
                    let be = lower_expr(expr, ctx, &combined_scope)?;
                    if r_idx == 0 {
                        let cname = columns
                            .get(c_idx)
                            .cloned()
                            .unwrap_or_else(|| format!("col_{}", c_idx + 1));
                        col_types.push((cname.clone(), be.sql_type, be.nullable));
                        proj.push(format!("{} AS {}", be.sql, sqlite_ident(&cname)));
                    } else {
                        proj.push(be.sql);
                    }
                }
                row_selects.push(format!("SELECT {}", proj.join(", ")));
            }
            let scope = col_types
                .into_iter()
                .map(|(cname, sql_type, nullable)| ScopeColumn {
                    qualifier: Some(alias.clone()),
                    display_name: cname.clone(),
                    physical_name: cname,
                    sql_type,
                    nullable,
                    is_identity: false,
                    computed_sql: None,
                })
                .collect();
            let sql = format!("({}) AS {}", row_selects.join(" UNION ALL "), sqlite_ident(alias));
            Ok((sql, scope))
        }
        TableFactor::TableFunction {
            name,
            args,
            with_schema,
            alias,
        } => {
            let fn_upper = name.table_name().to_ascii_uppercase();
            let qual = alias
                .clone()
                .unwrap_or_else(|| name.table_name().to_string());
            match fn_upper.as_str() {
                "OPENJSON" => {
                    if ctx.vars.compat_level() < 130 {
                        return Err(SqlError::invalid_object("OPENJSON"));
                    }
                    if args.is_empty() {
                        return Err(SqlError::syntax("OPENJSON requires at least 1 argument.", 1));
                    }
                    let mut lowered_args = Vec::with_capacity(args.len());
                    for a in args {
                        lowered_args.push(lower_expr(a, ctx, outer_scope)?.sql);
                    }
                    let q_ident = sqlite_ident(&qual);
                    if with_schema.is_empty() {
                        let sql = format!(
                            "json_each(tsql_openjson_raw({})) AS {q_ident}",
                            lowered_args.join(", "),
                        );
                        let scope = vec![
                            ScopeColumn {
                                qualifier: Some(qual.clone()),
                                display_name: "key".into(),
                                physical_name: "key".into(),
                                sql_type: SqlType::NVarChar(Some(4000)),
                                nullable: true,
                                is_identity: false,
                                computed_sql: Some(format!("CAST({q_ident}.\"key\" AS TEXT)")),
                            },
                            ScopeColumn {
                                qualifier: Some(qual.clone()),
                                display_name: "value".into(),
                                physical_name: "value".into(),
                                sql_type: SqlType::NVarChar(None),
                                nullable: true,
                                is_identity: false,
                                computed_sql: Some(format!(
                                    "CASE {q_ident}.\"type\" WHEN 'true' THEN 'true' WHEN 'false' THEN 'false' ELSE CAST({q_ident}.\"value\" AS TEXT) END"
                                )),
                            },
                            ScopeColumn {
                                qualifier: Some(qual),
                                display_name: "type".into(),
                                physical_name: "type".into(),
                                sql_type: SqlType::TinyInt,
                                nullable: false,
                                is_identity: false,
                                computed_sql: Some(format!(
                                    "CASE {q_ident}.\"type\" WHEN 'null' THEN 0 WHEN 'text' THEN 1 WHEN 'integer' THEN 2 WHEN 'real' THEN 2 WHEN 'true' THEN 3 WHEN 'false' THEN 3 WHEN 'array' THEN 4 WHEN 'object' THEN 5 ELSE 1 END"
                                )),
                            },
                        ];
                        Ok((sql, scope))
                    } else {
                        let mut scope = Vec::with_capacity(with_schema.len());
                        for col in with_schema {
                            if col.as_json
                                && !matches!(col.sql_type, SqlType::NVarChar(None) | SqlType::Json)
                            {
                                return Err(SqlError::new(
                                    13618,
                                    16,
                                    1,
                                    "AS JSON option can be specified only for column of nvarchar(max) type in WITH clause.",
                                ));
                            }
                            let jpath = col
                                .path
                                .clone()
                                .unwrap_or_else(|| format!("$.{}", col.name));
                            let path_idx = ctx.push_param(SqlValue::String(jpath));
                            let spec_idx =
                                ctx.push_param(SqlValue::String(col.sql_type.serialize_spec()));
                            let as_json_flag = if col.as_json { 1 } else { 0 };
                            let computed_sql = format!(
                                "tsql_openjson_col({q_ident}.\"value\", {q_ident}.\"type\", ?{path_idx}, ?{spec_idx}, {as_json_flag})"
                            );
                            scope.push(ScopeColumn {
                                qualifier: Some(qual.clone()),
                                display_name: col.name.clone(),
                                physical_name: col.name.clone(),
                                sql_type: col.sql_type.clone(),
                                nullable: true,
                                is_identity: false,
                                computed_sql: Some(computed_sql),
                            });
                        }
                        let sql = format!(
                            "json_each(tsql_openjson_iter({})) AS {q_ident}",
                            lowered_args.join(", "),
                        );
                        Ok((sql, scope))
                    }
                }
                "STRING_SPLIT" => {
                    if args.len() < 2 {
                        return Err(SqlError::syntax(
                            "STRING_SPLIT requires string and separator arguments.",
                            1,
                        ));
                    }
                    if args.len() >= 3 && ctx.vars.compat_level() < 160 {
                        return Err(SqlError::new(
                            8144,
                            16,
                            10,
                            "Procedure or function STRING_SPLIT has too many arguments specified.",
                        ));
                    }
                    let s_sql = lower_expr(&args[0], ctx, outer_scope)?.sql;
                    let sep_sql = lower_expr(&args[1], ctx, outer_scope)?.sql;
                    let call_sql = if let Some(ord_arg) = args.get(2) {
                        let ord_sql = lower_expr(ord_arg, ctx, outer_scope)?.sql;
                        format!("tsql_split_json({s_sql}, {sep_sql}, {ord_sql})")
                    } else {
                        format!("tsql_split_json({s_sql}, {sep_sql})")
                    };
                    let q_ident = sqlite_ident(&qual);
                    let sql = format!("json_each({call_sql}) AS {q_ident}");
                    let scope = vec![
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "value".into(),
                            physical_name: "value".into(),
                            sql_type: SqlType::NVarChar(None),
                            nullable: false,
                            is_identity: false,
                            computed_sql: Some(format!("CAST({q_ident}.\"value\" AS TEXT)")),
                        },
                        ScopeColumn {
                            qualifier: Some(qual),
                            display_name: "ordinal".into(),
                            physical_name: "ordinal".into(),
                            sql_type: SqlType::BigInt,
                            nullable: false,
                            is_identity: false,
                            computed_sql: Some(format!("(CAST({q_ident}.\"key\" AS INTEGER) + 1)")),
                        },
                    ];
                    Ok((sql, scope))
                }
                "MAX_CONNECTIONS" => {
                    let q_ident = sqlite_ident(&qual);
                    let sql = format!("(SELECT 32767 AS max_connections) AS {q_ident}");
                    let scope = vec![ScopeColumn {
                        qualifier: Some(qual),
                        display_name: "max_connections".into(),
                        physical_name: "max_connections".into(),
                        sql_type: SqlType::Int,
                        nullable: false,
                        is_identity: false,
                        computed_sql: None,
                    }];
                    Ok((sql, scope))
                }
                "REGEXP_MATCHES" => {
                    if ctx.vars.compat_level() < 170 {
                        return Err(SqlError::invalid_object("REGEXP_MATCHES"));
                    }
                    if args.len() < 2 {
                        return Err(SqlError::syntax(
                            "REGEXP_MATCHES requires string and pattern arguments.",
                            1,
                        ));
                    }
                    let mut l_args = Vec::with_capacity(args.len());
                    for a in args {
                        l_args.push(lower_expr(a, ctx, outer_scope)?.sql);
                    }
                    let q_ident = sqlite_ident(&qual);
                    let sql = format!(
                        "json_each(tsql_regexp_matches_json({})) AS {q_ident}",
                        l_args.join(", ")
                    );
                    let scope = vec![
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "match_id".into(),
                            physical_name: "match_id".into(),
                            sql_type: SqlType::Int,
                            nullable: false,
                            is_identity: false,
                            computed_sql: Some(format!("CAST(json_extract({q_ident}.\"value\", '$.match_id') AS INTEGER)")),
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "start_position".into(),
                            physical_name: "start_position".into(),
                            sql_type: SqlType::Int,
                            nullable: false,
                            is_identity: false,
                            computed_sql: Some(format!("CAST(json_extract({q_ident}.\"value\", '$.start_position') AS INTEGER)")),
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "end_position".into(),
                            physical_name: "end_position".into(),
                            sql_type: SqlType::Int,
                            nullable: false,
                            is_identity: false,
                            computed_sql: Some(format!("CAST(json_extract({q_ident}.\"value\", '$.end_position') AS INTEGER)")),
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "match_value".into(),
                            physical_name: "match_value".into(),
                            sql_type: SqlType::NVarChar(None),
                            nullable: true,
                            is_identity: false,
                            computed_sql: Some(format!("json_extract({q_ident}.\"value\", '$.match_value')")),
                        },
                        ScopeColumn {
                            qualifier: Some(qual),
                            display_name: "substring_matches".into(),
                            physical_name: "substring_matches".into(),
                            sql_type: SqlType::NVarChar(None),
                            nullable: true,
                            is_identity: false,
                            computed_sql: Some(format!("json_extract({q_ident}.\"value\", '$.substring_matches')")),
                        },
                    ];
                    Ok((sql, scope))
                }
                "REGEXP_SPLIT_TO_TABLE" => {
                    if ctx.vars.compat_level() < 170 {
                        return Err(SqlError::invalid_object("REGEXP_SPLIT_TO_TABLE"));
                    }
                    if args.len() < 2 {
                        return Err(SqlError::syntax(
                            "REGEXP_SPLIT_TO_TABLE requires string and pattern arguments.",
                            1,
                        ));
                    }
                    let mut l_args = Vec::with_capacity(args.len());
                    for a in args {
                        l_args.push(lower_expr(a, ctx, outer_scope)?.sql);
                    }
                    let q_ident = sqlite_ident(&qual);
                    let sql = format!(
                        "json_each(tsql_regexp_split_json({})) AS {q_ident}",
                        l_args.join(", ")
                    );
                    let scope = vec![
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "value".into(),
                            physical_name: "value".into(),
                            sql_type: SqlType::NVarChar(None),
                            nullable: true,
                            is_identity: false,
                            computed_sql: Some(format!("json_extract({q_ident}.\"value\", '$.value')")),
                        },
                        ScopeColumn {
                            qualifier: Some(qual),
                            display_name: "ordinal".into(),
                            physical_name: "ordinal".into(),
                            sql_type: SqlType::BigInt,
                            nullable: false,
                            is_identity: false,
                            computed_sql: Some(format!("CAST(json_extract({q_ident}.\"value\", '$.ordinal') AS INTEGER)")),
                        },
                    ];
                    Ok((sql, scope))
                }
                "GENERATE_SERIES" => {
                    if ctx.vars.compat_level() < 160 {
                        return Err(SqlError::invalid_object("GENERATE_SERIES"));
                    }
                    if args.len() < 2 || args.len() > 3 {
                        return Err(SqlError::new(
                            8144,
                            16,
                            10,
                            "Procedure or function GENERATE_SERIES has wrong number of arguments specified.",
                        ));
                    }
                    let b_start = lower_expr(&args[0], ctx, outer_scope)?;
                    let b_stop = lower_expr(&args[1], ctx, outer_scope)?;
                    let b_step = if let Some(s) = args.get(2) {
                        Some(lower_expr(s, ctx, outer_scope)?)
                    } else {
                        None
                    };
                    let val_ty = if matches!(b_start.sql_type, SqlType::Decimal { .. }) {
                        b_start.sql_type.clone()
                    } else if matches!(b_stop.sql_type, SqlType::Decimal { .. }) {
                        b_stop.sql_type.clone()
                    } else if matches!(b_start.sql_type, SqlType::Float | SqlType::Real)
                        || matches!(b_stop.sql_type, SqlType::Float | SqlType::Real)
                    {
                        SqlType::Float
                    } else if matches!(b_start.sql_type, SqlType::BigInt)
                        || matches!(b_stop.sql_type, SqlType::BigInt)
                    {
                        SqlType::BigInt
                    } else {
                        SqlType::Int
                    };
                    let use_dec = matches!(val_ty, SqlType::Decimal { .. });
                    let step_sql = match &b_step {
                        Some(bs) => bs.sql.clone(),
                        None => format!("(CASE WHEN ({}) <= ({}) THEN 1 ELSE -1 END)", b_start.sql, b_stop.sql),
                    };
                    let q_ident = sqlite_ident(&qual);
                    let cte_sql = if use_dec {
                        format!(
                            "(WITH RECURSIVE __gs(value, stop_v, step_v) AS (\
                             SELECT ({s}), ({e}), ({st}) WHERE (tsql_dec_cmp(({st}), 0) > 0 AND tsql_dec_cmp(({s}), ({e})) <= 0) OR (tsql_dec_cmp(({st}), 0) < 0 AND tsql_dec_cmp(({s}), ({e})) >= 0) \
                             UNION ALL \
                             SELECT tsql_dec_add(value, step_v), stop_v, step_v FROM __gs WHERE (tsql_dec_cmp(step_v, 0) > 0 AND tsql_dec_cmp(tsql_dec_add(value, step_v), stop_v) <= 0) OR (tsql_dec_cmp(step_v, 0) < 0 AND tsql_dec_cmp(tsql_dec_add(value, step_v), stop_v) >= 0)\
                             ) SELECT value FROM __gs) AS {q_ident}",
                            s = b_start.sql,
                            e = b_stop.sql,
                            st = step_sql,
                        )
                    } else {
                        format!(
                            "(WITH RECURSIVE __gs(value, stop_v, step_v) AS (\
                             SELECT ({s}), ({e}), ({st}) WHERE ((({st}) > 0 AND ({s}) <= ({e})) OR (({st}) < 0 AND ({s}) >= ({e}))) \
                             UNION ALL \
                             SELECT value + step_v, stop_v, step_v FROM __gs WHERE (step_v > 0 AND value + step_v <= stop_v) OR (step_v < 0 AND value + step_v >= stop_v)\
                             ) SELECT value FROM __gs) AS {q_ident}",
                            s = b_start.sql,
                            e = b_stop.sql,
                            st = step_sql,
                        )
                    };
                    let scope = vec![ScopeColumn {
                        qualifier: Some(qual),
                        display_name: "value".into(),
                        physical_name: "value".into(),
                        sql_type: val_ty,
                        nullable: false,
                        is_identity: false,
                        computed_sql: None,
                    }];
                    Ok((cte_sql, scope))
                }
                "CONTAINSTABLE" | "FREETEXTTABLE" => {
                    if args.len() < 3 {
                        return Err(SqlError::syntax(
                            format!("{fn_upper} requires (table, column, search_condition)."),
                            1,
                        ));
                    }
                    let tbl_obj = match &args[0] {
                        Expr::Ident(s) => ObjectName::single(s.clone()),
                        Expr::CompoundIdent(parts) => ObjectName { parts: parts.clone() },
                        _ => return Err(SqlError::syntax("First argument to fulltext table must be table name.", 1)),
                    };
                    let (_, _, meta_opt) = ctx.resolve_table_or_view(&tbl_obj)?;
                    let meta = meta_opt.ok_or_else(|| SqlError::invalid_object(&tbl_obj.display()))?;
                    let ft_meta = find_fulltext_index(ctx.conn, meta.object_id)?.ok_or_else(|| {
                        SqlError::new(
                            7601,
                            16,
                            2,
                            format!(
                                "Cannot use a CONTAINS or FREETEXT predicate on table or indexed view '{}' because it is not full-text indexed.",
                                tbl_obj.display()
                            ),
                        )
                    })?;
                    let pk_col = meta
                        .columns
                        .iter()
                        .find(|c| c.is_primary_key)
                        .or_else(|| meta.columns.first())
                        .ok_or_else(|| SqlError::invalid_object(&tbl_obj.display()))?;

                    let col_filter_prefix = match &args[1] {
                        Expr::Ident(c) if c == "*" => None,
                        Expr::Ident(c) => Some(c.clone()),
                        Expr::String { value, .. } if value.starts_with("__COLS__:") => {
                            let cols_space = value["__COLS__:".len()..].replace(',', " ");
                            Some(format!("{{{cols_space}}}"))
                        }
                        _ => None,
                    };
                    let search_be = lower_expr(&args[2], ctx, outer_scope)?;
                    let match_udf = if fn_upper == "FREETEXTTABLE" {
                        "tsql_freetext_match_expr"
                    } else {
                        "tsql_fts_match_expr"
                    };
                    let match_expr = match col_filter_prefix {
                        Some(cf) => {
                            let p_idx = ctx.push_param(SqlValue::String(format!("{cf} : (")));
                            format!("(?{p_idx} || {match_udf}({}) || ')')", search_be.sql)
                        }
                        None => format!("{match_udf}({})", search_be.sql),
                    };
                    let limit_clause = if let Some(top_e) = args.get(3) {
                        let tb = lower_expr(top_e, ctx, outer_scope)?;
                        format!(" LIMIT CAST(({}) AS INTEGER)", tb.sql)
                    } else {
                        String::new()
                    };
                    let fts_ident = sqlite_ident(&ft_meta.fts_table_name);
                    let phys_ident = sqlite_ident(&meta.physical_name);
                    let pk_ident = sqlite_ident(&pk_col.name);
                    let q_ident = sqlite_ident(&qual);
                    let sql = format!(
                        "(SELECT t.{pk_ident} AS \"KEY\", CAST(ROUND(-bm25({fts_ident}) * 100.0) AS INTEGER) AS \"RANK\" FROM {fts_ident} JOIN {phys_ident} AS t ON t.rowid = {fts_ident}.rowid WHERE {fts_ident} MATCH {match_expr} ORDER BY bm25({fts_ident}) ASC{limit_clause}) AS {q_ident}"
                    );
                    let scope = vec![
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "KEY".into(),
                            physical_name: "KEY".into(),
                            sql_type: pk_col.sql_type.clone(),
                            nullable: false,
                            is_identity: false,
                            computed_sql: None,
                        },
                        ScopeColumn {
                            qualifier: Some(qual),
                            display_name: "RANK".into(),
                            physical_name: "RANK".into(),
                            sql_type: SqlType::Int,
                            nullable: false,
                            is_identity: false,
                            computed_sql: None,
                        },
                    ];
                    Ok((sql, scope))
                }
                "OPENXML" => {
                    if args.len() < 2 {
                        return Err(SqlError::syntax("OPENXML requires (@idoc, rowpattern [, flags]).", 1));
                    }
                    let handle_i32 = match &args[0] {
                        Expr::Var(v) => ctx
                            .vars
                            .get_var(v)
                            .and_then(|(_, val)| val.as_i64().ok().flatten())
                            .unwrap_or(0) as i32,
                        Expr::Int(s) => s.parse::<i32>().unwrap_or(0),
                        _ => 0,
                    };
                    let xml_doc = ctx.vars.get_xml_doc(handle_i32).ok_or_else(|| {
                        SqlError::internal(format!("Invalid XML document handle {handle_i32}."))
                    })?;
                    let xml_idx = ctx.push_param(SqlValue::String(xml_doc));
                    let pat_be = lower_expr(&args[1], ctx, outer_scope)?;
                    let flags_sql = if let Some(fe) = args.get(2) {
                        lower_expr(fe, ctx, outer_scope)?.sql
                    } else {
                        "1".into()
                    };
                    let specs_items: Vec<String> = with_schema
                        .iter()
                        .map(|c| {
                            let n = c.name.replace('\\', "\\\\").replace('"', "\\\"");
                            let p = c
                                .path
                                .as_deref()
                                .unwrap_or("")
                                .replace('\\', "\\\\")
                                .replace('"', "\\\"");
                            format!("[\"{n}\",\"{p}\"]")
                        })
                        .collect();
                    let specs_json = format!("[{}]", specs_items.join(","));
                    let specs_idx = ctx.push_param(SqlValue::String(specs_json));
                    let q_ident = sqlite_ident(&qual);
                    let sql = format!(
                        "json_each(tsql_openxml_json(?{xml_idx}, {}, {flags_sql}, ?{specs_idx})) AS {q_ident}",
                        pat_be.sql
                    );
                    let mut scope = Vec::with_capacity(with_schema.len());
                    for col in with_schema {
                        let jpath = format!("$.{}", col.name);
                        let path_idx = ctx.push_param(SqlValue::String(jpath));
                        let spec_idx = ctx.push_param(SqlValue::String(col.sql_type.serialize_spec()));
                        scope.push(ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: col.name.clone(),
                            physical_name: col.name.clone(),
                            sql_type: col.sql_type.clone(),
                            nullable: true,
                            is_identity: false,
                            computed_sql: Some(format!(
                                "tsql_convert(?{spec_idx}, json_extract({q_ident}.\"value\", ?{path_idx}), 0, 0)"
                            )),
                        });
                    }
                    Ok((sql, scope))
                }
                "CHANGETABLE" => {
                    if args.len() < 2 {
                        return Err(SqlError::syntax("CHANGETABLE requires (CHANGES table, sync_version).", 1));
                    }
                    let tbl_display = match &args[0] {
                        Expr::String { value, .. } => value.clone(),
                        _ => return Err(SqlError::syntax("Invalid CHANGETABLE table argument.", 1)),
                    };
                    let (sch, tbl_name) = match tbl_display.rsplit_once('.') {
                        Some((s, t)) => (s.trim_matches(|c| c == '[' || c == ']'), t.trim_matches(|c| c == '[' || c == ']')),
                        None => ("dbo", tbl_display.trim_matches(|c| c == '[' || c == ']')),
                    };
                    let meta = ctx
                        .find_table_cached(sch, tbl_name)?
                        .ok_or_else(|| SqlError::invalid_object(&tbl_display))?;
                    let oid = meta.object_id;
                    let ver_be = lower_expr(&args[1], ctx, outer_scope)?;
                    let pk_cols: Vec<_> = meta.columns.iter().filter(|c| c.is_primary_key).collect();
                    let mut pk_selects = Vec::with_capacity(pk_cols.len());
                    let mut scope = vec![
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "SYS_CHANGE_VERSION".into(),
                            physical_name: "SYS_CHANGE_VERSION".into(),
                            sql_type: SqlType::BigInt,
                            nullable: false,
                            is_identity: false,
                            computed_sql: None,
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "SYS_CHANGE_CREATION_VERSION".into(),
                            physical_name: "SYS_CHANGE_CREATION_VERSION".into(),
                            sql_type: SqlType::BigInt,
                            nullable: true,
                            is_identity: false,
                            computed_sql: None,
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "SYS_CHANGE_OPERATION".into(),
                            physical_name: "SYS_CHANGE_OPERATION".into(),
                            sql_type: SqlType::Char(1),
                            nullable: false,
                            is_identity: false,
                            computed_sql: None,
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "SYS_CHANGE_COLUMNS".into(),
                            physical_name: "SYS_CHANGE_COLUMNS".into(),
                            sql_type: SqlType::VarBinary(Some(4100)),
                            nullable: true,
                            is_identity: false,
                            computed_sql: None,
                        },
                        ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: "SYS_CHANGE_CONTEXT".into(),
                            physical_name: "SYS_CHANGE_CONTEXT".into(),
                            sql_type: SqlType::VarBinary(Some(128)),
                            nullable: true,
                            is_identity: false,
                            computed_sql: None,
                        },
                    ];
                    for c in &pk_cols {
                        let esc_key = c.name.replace('\'', "''");
                        let c_ident = sqlite_ident(&c.name);
                        pk_selects.push(format!(", json_extract(c.pk_json, '$.{esc_key}') AS {c_ident}"));
                        scope.push(ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: c.name.clone(),
                            physical_name: c.name.clone(),
                            sql_type: c.sql_type.clone(),
                            nullable: false,
                            is_identity: false,
                            computed_sql: None,
                        });
                    }
                    let ver_sql = &ver_be.sql;
                    let q_ident = sqlite_ident(&qual);
                    let sql = format!(
                        "(SELECT \
                            MAX(c.change_version) AS \"SYS_CHANGE_VERSION\", \
                            MAX(c.creation_version) AS \"SYS_CHANGE_CREATION_VERSION\", \
                            CASE \
                                WHEN MAX(CASE WHEN c.operation = 'D' THEN c.change_seq ELSE -1 END) >= MAX(c.change_seq) THEN 'D' \
                                WHEN MAX(CASE WHEN c.operation = 'I' THEN 1 ELSE 0 END) = 1 THEN 'I' \
                                ELSE 'U' \
                            END AS \"SYS_CHANGE_OPERATION\", \
                            CAST((SELECT c2.changed_cols FROM __sys_ct_changes c2 WHERE c2.object_id = {oid} AND c2.pk_json = c.pk_json AND ({ver_sql} IS NULL OR c2.change_version > ({ver_sql})) ORDER BY c2.change_seq DESC LIMIT 1) AS BLOB) AS \"SYS_CHANGE_COLUMNS\", \
                            CAST(NULL AS BLOB) AS \"SYS_CHANGE_CONTEXT\" \
                            {} \
                          FROM __sys_ct_changes c \
                          WHERE c.object_id = {oid} AND ({ver_sql} IS NULL OR c.change_version > ({ver_sql})) \
                          GROUP BY c.pk_json \
                          ORDER BY MAX(c.change_seq) ASC) AS {q_ident}",
                        pk_selects.join("")
                    );
                    Ok((sql, scope))
                }
                s if s.starts_with("FN_CDC_GET_ALL_CHANGES_") => {
                    if args.len() < 3 {
                        return Err(SqlError::syntax(
                            format!("{} requires (from_lsn, to_lsn, row_filter_option).", name.display()),
                            1,
                        ));
                    }
                    let ci = &name.table_name()["FN_CDC_GET_ALL_CHANGES_".len()..];
                    let (ct_phys, _) = pockettsql_catalog::lookup_cdc_capture_instance(ctx.conn, ci)?
                        .ok_or_else(|| SqlError::invalid_object(&name.display()))?;
                    let ct_meta = ctx
                        .find_table_cached("cdc", &format!("{ci}_CT"))?
                        .ok_or_else(|| SqlError::invalid_object(&name.display()))?;
                    let from_be = lower_expr(&args[0], ctx, outer_scope)?;
                    let to_be = lower_expr(&args[1], ctx, outer_scope)?;
                    let opt_be = lower_expr(&args[2], ctx, outer_scope)?;
                    let q_ident = sqlite_ident(&qual);
                    let ct_ident = sqlite_ident(&ct_phys);
                    let sql = format!(
                        "(SELECT * FROM {ct_ident} \
                          WHERE \"__$start_lsn\" >= ({}) AND \"__$start_lsn\" <= ({}) \
                            AND (LOWER(COALESCE({}, 'all')) = 'all update old' OR \"__$operation\" != 3) \
                          ORDER BY rowid ASC) AS {q_ident}",
                        from_be.sql, to_be.sql, opt_be.sql
                    );
                    let scope = ct_meta
                        .columns
                        .iter()
                        .map(|c| ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: c.name.clone(),
                            physical_name: c.name.clone(),
                            sql_type: c.sql_type.clone(),
                            nullable: c.nullable,
                            is_identity: false,
                            computed_sql: None,
                        })
                        .collect();
                    Ok((sql, scope))
                }
                "FN_LISTEXTENDEDPROPERTY"
                | "FN_HELPCOLLATIONS"
                | "FN_MAPPED_SYSTEM_ERROR_LIST" => {
                    let (inner_sql, cols) =
                        lower_builtin_catalog_tvf(&fn_upper, args, ctx, outer_scope)?.unwrap();
                    let q_ident = sqlite_ident(&qual);
                    let sql = format!("({inner_sql}) AS {q_ident}");
                    let scope = cols
                        .into_iter()
                        .map(|(cname, sql_type, nullable)| ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: cname.clone(),
                            physical_name: cname,
                            sql_type,
                            nullable,
                            is_identity: false,
                            computed_sql: None,
                        })
                        .collect();
                    Ok((sql, scope))
                }
                "DM_DB_INDEX_PHYSICAL_STATS" => {
                    for a in args {
                        let _ = lower_expr(a, ctx, outer_scope)?;
                    }
                    let q_ident = sqlite_ident(&qual);
                    let cols = [
                        ("database_id", SqlType::SmallInt),
                        ("object_id", SqlType::Int),
                        ("index_id", SqlType::Int),
                        ("partition_number", SqlType::Int),
                        ("index_type_desc", SqlType::NVarChar(Some(60))),
                        ("alloc_unit_type_desc", SqlType::NVarChar(Some(60))),
                        ("index_depth", SqlType::TinyInt),
                        ("index_level", SqlType::TinyInt),
                        ("avg_fragmentation_in_percent", SqlType::Float),
                        ("fragment_count", SqlType::BigInt),
                        ("avg_fragment_size_in_pages", SqlType::Float),
                        ("page_count", SqlType::BigInt),
                    ];
                    let select_cols: Vec<String> = cols
                        .iter()
                        .map(|(cname, _)| format!("NULL AS {}", sqlite_ident(cname)))
                        .collect();
                    let sql = format!("(SELECT {} WHERE 0 = 1) AS {q_ident}", select_cols.join(", "));
                    let scope = cols
                        .into_iter()
                        .map(|(cname, sql_type)| ScopeColumn {
                            qualifier: Some(qual.clone()),
                            display_name: cname.into(),
                            physical_name: cname.into(),
                            sql_type,
                            nullable: true,
                            is_identity: false,
                            computed_sql: None,
                        })
                        .collect();
                    Ok((sql, scope))
                }
                _ => {
                    let schema = name.schema_name().unwrap_or(ctx.default_schema);
                    let tbl = name.table_name();
                    let tvf_opt = ctx.find_module_cached(schema, tbl, Some("IF"))?.or_else(|| {
                        if name.schema_name().is_none() {
                            ctx.find_module_cached("dbo", tbl, Some("IF")).ok().flatten()
                        } else {
                            None
                        }
                    });
                    if let Some(m) = tvf_opt
                        && let Ok(batch) = pockettsql_parser::parse_batch(&m.definition)
                        && let Some(Stmt::CreateFunction(cf)) = batch.statements.first()
                        && let FunctionKind::InlineTable { query } = &cf.kind
                    {
                        let mut subst = HashMap::new();
                        for (i, p) in cf.params.iter().enumerate() {
                            let arg_e = args.get(i).cloned().or_else(|| p.default.clone()).unwrap_or(Expr::Null);
                            let bound_arg = if matches!(arg_e, Expr::Null) {
                                arg_e
                            } else {
                                Expr::Cast {
                                    expr: Box::new(arg_e),
                                    sql_type: p.sql_type.clone(),
                                    is_try: false,
                                }
                            };
                            subst.insert(p.name.to_ascii_lowercase(), bound_arg);
                        }
                        let rewritten = subst_select(query, &subst);
                        let sub = lower_select_with_ctx(&rewritten, ctx)?;
                        let scope = sub
                            .columns
                            .iter()
                            .map(|c| ScopeColumn {
                                qualifier: Some(qual.clone()),
                                display_name: c.name.clone(),
                                physical_name: c.name.clone(),
                                sql_type: c.sql_type.clone(),
                                nullable: c.nullable,
                                is_identity: c.is_identity,
                                computed_sql: None,
                            })
                            .collect();
                        let sql = format!("({}) AS {}", sub.sql, sqlite_ident(&qual));
                        return Ok((sql, scope));
                    }
                    let mstv_opt = ctx.find_module_cached(schema, tbl, Some("TF"))?.or_else(|| {
                        if name.schema_name().is_none() {
                            ctx.find_module_cached("dbo", tbl, Some("TF")).ok().flatten()
                        } else {
                            None
                        }
                    });
                    if let Some(m) = mstv_opt
                        && let Ok(batch) = pockettsql_parser::parse_batch(&m.definition)
                        && let Some(Stmt::CreateFunction(cf)) = batch.statements.first()
                        && matches!(cf.kind, FunctionKind::MultiStatementTable { .. })
                    {
                        let mut combined_arg_scope = outer_scope.to_vec();
                        combined_arg_scope.extend(ctx.outer_scope.iter().cloned());
                        return lower_mstvf_table_factor(
                            &m,
                            cf,
                            args,
                            &qual,
                            ctx,
                            &combined_arg_scope,
                        );
                    }
                    if let Some(res) = try_lower_scalar_fn_as_table_factor(
                        name,
                        args,
                        &qual,
                        ctx,
                        outer_scope,
                    ) {
                        return res;
                    }
                    Err(SqlError::invalid_object(&name.display()))
                }
            }
        }
        TableFactor::XmlNodes {
            source,
            xpath,
            alias,
            col_alias,
        } => {
            let src_be = lower_expr(source, ctx, outer_scope)?;
            let xp_be = lower_expr(xpath, ctx, outer_scope)?;
            let q_ident = sqlite_ident(alias);
            let sql = format!(
                "json_each(tsql_xml_nodes_json({}, {})) AS {q_ident}",
                src_be.sql, xp_be.sql
            );
            let scope = vec![ScopeColumn {
                qualifier: Some(alias.clone()),
                display_name: col_alias.clone(),
                physical_name: "value".into(),
                sql_type: SqlType::Xml,
                nullable: false,
                is_identity: false,
                computed_sql: Some(format!("CAST({q_ident}.\"value\" AS TEXT)")),
            }];
            Ok((sql, scope))
        }
        TableFactor::Pivot {
            source,
            agg_func,
            agg_col,
            for_col,
            in_values,
            alias,
        } => {
            let (src_sql, src_scope) = lower_table_factor(source, ctx, outer_scope)?;
            let agg_ident_name = match agg_col {
                Expr::Ident(id) => Some(id.as_str()),
                Expr::CompoundIdent(p) => p.last().map(|s| s.as_str()),
                _ => None,
            };
            let group_cols: Vec<&ScopeColumn> = src_scope
                .iter()
                .filter(|c| {
                    !c.display_name.eq_ignore_ascii_case(for_col)
                        && agg_ident_name
                            .map(|a| !c.display_name.eq_ignore_ascii_case(a))
                            .unwrap_or(true)
                })
                .collect();
            let agg_bound = lower_expr(agg_col, ctx, &src_scope)?;
            let for_col_ref = src_scope
                .iter()
                .find(|c| c.display_name.eq_ignore_ascii_case(for_col))
                .map(|c| c.sql_ref())
                .ok_or_else(|| SqlError::invalid_column(for_col))?;

            let qual = alias.clone().unwrap_or_else(|| "__piv".to_string());
            let mut proj_parts: Vec<String> = Vec::new();
            let mut group_refs: Vec<String> = Vec::new();
            let mut out_scope: Vec<ScopeColumn> = Vec::new();

            for gc in &group_cols {
                let r = gc.sql_ref();
                proj_parts.push(format!("{r} AS {}", sqlite_ident(&gc.display_name)));
                group_refs.push(r);
                out_scope.push(ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: gc.display_name.clone(),
                    physical_name: gc.display_name.clone(),
                    sql_type: gc.sql_type.clone(),
                    nullable: gc.nullable,
                    is_identity: gc.is_identity,
                    computed_sql: None,
                });
            }

            let agg_upper = agg_func.to_ascii_uppercase();
            for val in in_values {
                let v_idx = ctx.push_param(SqlValue::String(val.clone()));
                proj_parts.push(format!(
                    "{agg_upper}(CASE WHEN {for_col_ref} = ?{v_idx} COLLATE SQL_Latin1_General_CP1_CI_AS THEN {} END) AS {}",
                    agg_bound.sql,
                    sqlite_ident(val)
                ));
                out_scope.push(ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: val.clone(),
                    physical_name: val.clone(),
                    sql_type: agg_bound.sql_type.clone(),
                    nullable: true,
                    is_identity: false,
                    computed_sql: None,
                });
            }

            let group_clause = if group_refs.is_empty() {
                String::new()
            } else {
                format!(" GROUP BY {}", group_refs.join(", "))
            };
            let sql = format!(
                "(SELECT {} FROM {src_sql}{group_clause}) AS {}",
                proj_parts.join(", "),
                sqlite_ident(&qual)
            );
            Ok((sql, out_scope))
        }
        TableFactor::Unpivot {
            source,
            val_col,
            for_col,
            in_cols,
            alias,
        } => {
            let (src_sql, src_scope) = lower_table_factor(source, ctx, outer_scope)?;
            let keep_cols: Vec<&ScopeColumn> = src_scope
                .iter()
                .filter(|c| !in_cols.iter().any(|ic| ic.eq_ignore_ascii_case(&c.display_name)))
                .collect();
            let qual = alias.clone().unwrap_or_else(|| "__unpiv".to_string());
            let mut val_type = SqlType::NVarChar(None);
            let mut branches = Vec::with_capacity(in_cols.len());
            for (i, ic) in in_cols.iter().enumerate() {
                let target_col = src_scope
                    .iter()
                    .find(|c| c.display_name.eq_ignore_ascii_case(ic))
                    .ok_or_else(|| SqlError::invalid_column(ic))?;
                if i == 0 {
                    val_type = target_col.sql_type.clone();
                }
                let mut proj: Vec<String> = keep_cols
                    .iter()
                    .map(|kc| format!("{} AS {}", kc.sql_ref(), sqlite_ident(&kc.display_name)))
                    .collect();
                let k_idx = ctx.push_param(SqlValue::String(target_col.display_name.clone()));
                proj.push(format!("?{k_idx} AS {}", sqlite_ident(for_col)));
                proj.push(format!("{} AS {}", target_col.sql_ref(), sqlite_ident(val_col)));
                branches.push(format!(
                    "SELECT {} FROM {src_sql} WHERE {} IS NOT NULL",
                    proj.join(", "),
                    target_col.sql_ref()
                ));
            }
            let mut out_scope: Vec<ScopeColumn> = keep_cols
                .into_iter()
                .map(|kc| ScopeColumn {
                    qualifier: Some(qual.clone()),
                    display_name: kc.display_name.clone(),
                    physical_name: kc.display_name.clone(),
                    sql_type: kc.sql_type.clone(),
                    nullable: kc.nullable,
                    is_identity: kc.is_identity,
                    computed_sql: None,
                })
                .collect();
            out_scope.push(ScopeColumn {
                qualifier: Some(qual.clone()),
                display_name: for_col.clone(),
                physical_name: for_col.clone(),
                sql_type: SqlType::NVarChar(Some(128)),
                nullable: false,
                is_identity: false,
                computed_sql: None,
            });
            out_scope.push(ScopeColumn {
                qualifier: Some(qual.clone()),
                display_name: val_col.clone(),
                physical_name: val_col.clone(),
                sql_type: val_type,
                nullable: false,
                is_identity: false,
                computed_sql: None,
            });
            let sql = format!("({}) AS {}", branches.join(" UNION ALL "), sqlite_ident(&qual));
            Ok((sql, out_scope))
        }
    }
}

fn select_body_has_into(body: &SetExpr) -> bool {
    match body {
        SetExpr::Query(q) => q.into.is_some(),
        SetExpr::Parenthesized(s) => select_body_has_into(&s.body),
        SetExpr::SetOp { left, right, .. } => {
            select_body_has_into(left) || select_body_has_into(right)
        }
    }
}

pub fn bind_insert(
    stmt: &InsertStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<BoundWrite, SqlError> {
    bind_insert_with_identity(stmt, conn, vars, None)
}

pub fn bind_insert_with_identity(
    stmt: &InsertStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
    explicit_ident: Option<(&str, i64, i64)>,
) -> Result<BoundWrite, SqlError> {
    let mut ctx = BindContext::new(conn, vars);
    let (phys, cols, meta_opt) = ctx.resolve_table_or_view(&stmt.table)?;
    let meta = meta_opt
        .as_ref()
        .ok_or_else(|| SqlError::invalid_object(&stmt.table.display()))?;
    let temporal_opt = ctx.find_temporal_meta_cached(meta.object_id)?;
    let enc_cols = ctx.table_crypto_map_cached(0, meta.object_id).unwrap_or_default();

    let mut omitted_defaults: Vec<Result<(String, String), String>> = Vec::new();
    let target_cols: Vec<ColumnCatalogMeta> = if stmt.columns.is_empty() {
        cols.iter()
            .filter(|c| {
                !c.is_identity
                    && !c.is_computed
                    && temporal_opt.as_ref().is_none_or(|tm| {
                        !c.name.eq_ignore_ascii_case(&tm.start_col)
                            && !c.name.eq_ignore_ascii_case(&tm.end_col)
                    })
            })
            .cloned()
            .collect()
    } else {
        let mut resolved = Vec::with_capacity(stmt.columns.len());
        for cname in &stmt.columns {
            let found = cols
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(cname))
                .ok_or_else(|| SqlError::invalid_column(cname))?;
            resolved.push(found.clone());
        }
        for c in &cols {
            if !c.is_identity
                && !c.is_computed
                && !resolved.iter().any(|r| r.name.eq_ignore_ascii_case(&c.name))
                && let Some(def) = &c.default_expr
            {
                if let Some(seq_ref) = def.strip_prefix("NEXT VALUE FOR ") {
                    let mut parts = seq_ref.splitn(2, '.');
                    let s = parts.next().unwrap_or("dbo").to_string();
                    let n = parts.next().unwrap_or(seq_ref).to_string();
                    omitted_defaults.push(Ok((s, n)));
                    resolved.push(c.clone());
                } else if let Some(raw_sql) = def.strip_prefix("__SQL__:") {
                    omitted_defaults.push(Err(raw_sql.to_string()));
                    resolved.push(c.clone());
                }
            }
        }
        resolved
    };

    let explicit_col_count = target_cols.len() - omitted_defaults.len();
    let mut col_names: Vec<String> = target_cols.iter().map(|c| sqlite_ident(&c.name)).collect();

    let mut sql = format!("INSERT INTO {phys}");
    match &stmt.source {
        InsertSource::DefaultValues => {
            sql.push_str(" DEFAULT VALUES");
        }
        InsertSource::Values(rows) => {
            let mut row_sqls = Vec::with_capacity(rows.len());
            for row in rows {
                if row.len() != explicit_col_count {
                    return Err(SqlError::new(
                        213,
                        16,
                        1,
                        "Column name or number of supplied values does not match table definition.",
                    ));
                }
                let mut vals = Vec::with_capacity(target_cols.len());
                for (expr, col) in row.iter().zip(target_cols[..explicit_col_count].iter()) {
                    if matches!(expr, Expr::Default) {
                        if let Some(def) = &col.default_expr {
                            if let Some(seq_ref) = def.strip_prefix("NEXT VALUE FOR ") {
                                let mut parts = seq_ref.splitn(2, '.');
                                let s = parts.next().unwrap_or("dbo").to_string();
                                let n = parts.next().unwrap_or(seq_ref).to_string();
                                let si = ctx.push_param(SqlValue::String(s));
                                let ni = ctx.push_param(SqlValue::String(n));
                                vals.push(format!("tsql_next_seq(?{si}, ?{ni})"));
                            } else if let Some(raw_sql) = def.strip_prefix("__SQL__:") {
                                vals.push(raw_sql.to_string());
                            } else {
                                vals.push("NULL".into());
                            }
                        } else {
                            vals.push("NULL".into());
                        }
                    } else {
                        let is_enc = enc_cols.contains_key(&col.name.to_ascii_lowercase());
                        if is_enc {
                            let be = lower_expr(expr, &mut ctx, &[])?;
                            vals.push(be.sql);
                        } else {
                            let be = normalize_literal_for_column(expr, &col.sql_type, &mut ctx, &[])?;
                            let checked_sql = wrap_dml_len_check(
                                be.sql,
                                &col.sql_type,
                                stmt.table.schema_name().unwrap_or("dbo"),
                                stmt.table.table_name(),
                                &col.name,
                                &mut ctx,
                            );
                            vals.push(checked_sql);
                        }
                    }
                }
                for od in &omitted_defaults {
                    match od {
                        Ok((s, n)) => {
                            let si = ctx.push_param(SqlValue::String(s.clone()));
                            let ni = ctx.push_param(SqlValue::String(n.clone()));
                            vals.push(format!("tsql_next_seq(?{si}, ?{ni})"));
                        }
                        Err(raw_sql) => vals.push(raw_sql.clone()),
                    }
                }
                row_sqls.push(format!("({})", vals.join(", ")));
            }
            if let Some(top) = &stmt.top {
                let raw_limit = lower_expr(&top.expr, &mut ctx, &[])?.sql;
                let limit_sql = if top.percent {
                    format!(
                        "CAST(ROUND(({} * CAST(({raw_limit}) AS REAL) / 100.0) + 0.499999) AS INTEGER)",
                        row_sqls.len()
                    )
                } else if matches!(&*top.expr, Expr::Int(_)) {
                    raw_limit
                } else {
                    format!("tsql_top_limit({raw_limit})")
                };
                sql = format!(
                    "INSERT INTO {phys} ({}) SELECT * FROM (VALUES {}) LIMIT {limit_sql}",
                    col_names.join(", "),
                    row_sqls.join(", ")
                );
            } else {
                sql.push_str(&format!(" ({}) VALUES {}", col_names.join(", "), row_sqls.join(", ")));
            }
        }
        InsertSource::Select(sel) => {
            if select_body_has_into(&sel.body) {
                return Err(SqlError::new(
                    1097,
                    15,
                    1,
                    "SELECT ... INTO is not allowed here.",
                ));
            }
            let prev_force = ctx.force_column_aliases;
            ctx.force_column_aliases = true;
            let sub_res = lower_select_with_ctx(sel, &mut ctx);
            ctx.force_column_aliases = prev_force;
            let sub = sub_res?;

            let mut seen_names = HashSet::new();
            let can_project_cols = sub.columns.len() == explicit_col_count
                && sub.columns.iter().all(|c| {
                    !c.name.is_empty() && seen_names.insert(c.name.to_ascii_lowercase())
                });
            let coerced_cols: Option<Vec<String>> = if can_project_cols {
                let mut need_wrap = false;
                let mut proj = Vec::with_capacity(explicit_col_count);
                for (src_col, tgt_col) in sub.columns.iter().zip(target_cols[..explicit_col_count].iter()) {
                    let src_ref = format!("__ins_sub.{}", sqlite_ident(&src_col.name));
                    let is_enc = enc_cols.contains_key(&tgt_col.name.to_ascii_lowercase());
                    if !is_enc && needs_insert_select_coercion(&src_col.sql_type, &tgt_col.sql_type) {
                        need_wrap = true;
                        let spec_idx = ctx.push_param(SqlValue::String(tgt_col.sql_type.serialize_spec()));
                        proj.push(format!("tsql_convert(?{spec_idx}, {src_ref}, 0, 0)"));
                    } else {
                        proj.push(src_ref);
                    }
                }
                if need_wrap { Some(proj) } else { None }
            } else {
                None
            };

            let mut def_exprs = Vec::new();
            for od in &omitted_defaults {
                match od {
                    Ok((s, n)) => {
                        let si = ctx.push_param(SqlValue::String(s.clone()));
                        let ni = ctx.push_param(SqlValue::String(n.clone()));
                        def_exprs.push(format!("tsql_next_seq(?{si}, ?{ni})"));
                    }
                    Err(raw_sql) => def_exprs.push(raw_sql.clone()),
                }
            }

            let has_ident = explicit_ident
                .map(|(id_name, _, _)| {
                    !col_names
                        .iter()
                        .any(|cn| cn.trim_matches('"').eq_ignore_ascii_case(id_name))
                })
                .unwrap_or(false);

            let mut inner_sel = if let Some(proj) = coerced_cols {
                let mut all_exprs = proj;
                all_exprs.extend(def_exprs);
                format!("SELECT {} FROM ({}) AS __ins_sub", all_exprs.join(", "), sub.sql)
            } else if def_exprs.is_empty() {
                sub.sql
            } else {
                format!(
                    "SELECT __ins_sub.*, {} FROM ({}) AS __ins_sub",
                    def_exprs.join(", "),
                    sub.sql
                )
            };
            if let Some(top) = &stmt.top {
                let raw_limit = lower_expr(&top.expr, &mut ctx, &[])?.sql;
                let limit_sql = if top.percent {
                    format!(
                        "(SELECT CAST(ROUND((COUNT(*) * CAST(({raw_limit}) AS REAL) / 100.0) + 0.499999) AS INTEGER) FROM ({inner_sel}))"
                    )
                } else if matches!(&*top.expr, Expr::Int(_)) {
                    raw_limit
                } else {
                    format!("tsql_top_limit({raw_limit})")
                };
                inner_sel = format!("SELECT * FROM ({inner_sel}) LIMIT {limit_sql}");
            }
            if has_ident && let Some((id_name, start_val, inc)) = explicit_ident {
                col_names.push(sqlite_ident(id_name));
                inner_sel = format!(
                    "SELECT __id_sub.*, ({start_val} + (ROW_NUMBER() OVER () - 1) * {inc}) FROM ({inner_sel}) AS __id_sub"
                );
            }
            sql.push_str(&format!(" ({}) {inner_sel}", col_names.join(", ")));
        }
        InsertSource::Exec(_) => {
            return Err(SqlError::syntax("INSERT EXEC must be executed via session.", 1));
        }
    }

    let mut output_into = None;
    let output_columns = if let Some(out) = &stmt.output {
        if let Some((into_obj, into_cols)) = &out.into_table {
            let (into_phys, into_meta_cols, _) = ctx.resolve_table_or_view(into_obj)?;
            let target_col_names = if into_cols.is_empty() {
                into_meta_cols.iter().map(|c| c.name.clone()).collect()
            } else {
                into_cols.clone()
            };
            output_into = Some((into_phys, target_col_names));
        }
        let (ret_sql, ret_cols) = lower_output_clause(out, &cols, DmlOutputKind::Insert, Some(stmt.table.table_name()), &mut ctx)?;
        sql.push_str(&format!(" RETURNING {ret_sql}"));
        ret_cols
    } else {
        Vec::new()
    };

    let track_identity = cols.iter().any(|c| c.is_identity);

    Ok(BoundWrite {
        sql,
        params: ctx.params,
        output_columns,
        output_into,
        track_identity,
    })
}

fn extract_table_candidates(
    from: &[TableRef],
    ctx: &mut BindContext<'_>,
) -> Vec<(String, TableMeta, String)> {
    let mut out = Vec::new();
    let mut push_factor = |f: &TableFactor| {
        if let TableFactor::Table { name, alias, .. } = f
            && let Ok((phys, _, Some(meta))) = ctx.resolve_table_or_view(name)
        {
            let qual = alias.clone().unwrap_or_else(|| name.table_name().to_string());
            out.push((phys, meta, qual));
        }
    };
    for tref in from {
        push_factor(&tref.factor);
        for j in &tref.joins {
            push_factor(&j.right);
        }
    }
    out
}

fn find_view_def(
    ctx: &BindContext<'_>,
    obj: &ObjectName,
    default_schema: &str,
) -> Result<Option<CreateViewStmt>, SqlError> {
    let schema = obj.schema_name().unwrap_or(default_schema);
    let tbl = obj.table_name();
    let mod_opt = ctx.find_module_cached(schema, tbl, Some("V"))?.or_else(|| {
        if obj.schema_name().is_none() {
            ctx.find_module_cached("dbo", tbl, Some("V")).ok().flatten()
        } else {
            None
        }
    });
    let Some(m) = mod_opt else {
        return Ok(None);
    };
    let batch = pockettsql_parser::parse_batch(&m.definition)?;
    if let Some(Stmt::CreateView(cv)) = batch.statements.first() {
        Ok(Some(cv.clone()))
    } else {
        Ok(None)
    }
}

fn inject_tgt_rowid_into_select(
    sel: &SelectStmt,
    base_qual: &str,
) -> Result<SelectStmt, SqlError> {
    let mut cloned = sel.clone();
    match &mut cloned.body {
        SetExpr::Query(q) => {
            q.projection.push(SelectItem::Expr {
                expr: Expr::CompoundIdent(vec![base_qual.to_string(), "__pockettsql_tgt_rowid".into()]),
                alias: Some("__tgt_rowid".into()),
            });
            Ok(cloned)
        }
        _ => Err(SqlError::syntax(
            "Target CTE or view is not updatable because its query expression is not a simple SELECT.",
            1,
        )),
    }
}

fn resolve_base_col_for_alias<'a>(
    q: &QuerySpec,
    target_col: &str,
    base_meta: &'a TableMeta,
    view_cols: &[String],
) -> Option<&'a ColumnCatalogMeta> {
    if !view_cols.is_empty()
        && let Some(pos) = view_cols.iter().position(|vc| vc.eq_ignore_ascii_case(target_col))
        && let Some(SelectItem::Expr { expr, .. }) = q.projection.get(pos)
    {
        let src_name = match expr {
            Expr::Ident(id) => Some(id.as_str()),
            Expr::CompoundIdent(p) => p.last().map(|s| s.as_str()),
            _ => None,
        };
        if let Some(sn) = src_name
            && let Some(cm) = base_meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(sn))
        {
            return Some(cm);
        }
    }
    for item in &q.projection {
        if let SelectItem::Expr { expr, alias } = item {
            let eff_name = alias.as_deref().or(match expr {
                Expr::Ident(id) => Some(id.as_str()),
                Expr::CompoundIdent(p) => p.last().map(|s| s.as_str()),
                _ => None,
            });
            if let Some(en) = eff_name
                && en.eq_ignore_ascii_case(target_col)
            {
                let src_name = match expr {
                    Expr::Ident(id) => Some(id.as_str()),
                    Expr::CompoundIdent(p) => p.last().map(|s| s.as_str()),
                    _ => None,
                };
                if let Some(sn) = src_name
                    && let Some(cm) = base_meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(sn))
                {
                    return Some(cm);
                }
            }
        }
    }
    base_meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(target_col))
}

pub fn bind_update(
    stmt: &UpdateStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<BoundWrite, SqlError> {
    let mut ctx = BindContext::new(conn, vars);

    // Check if target is a CTE in `stmt.ctes`
    if stmt.target.parts.len() == 1
        && let Some(cte_idx) = stmt
            .ctes
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(stmt.target.table_name()))
    {
        let prefix_ctes = &stmt.ctes[..cte_idx];
        let _ = lower_ctes_into_prefix(prefix_ctes, None, &mut ctx)?;
        let target_cte = &stmt.ctes[cte_idx];
        let SetExpr::Query(cte_q) = &target_cte.query.body else {
            return Err(SqlError::syntax("CTE target is not updatable.", 1));
        };
        let candidates = extract_table_candidates(&cte_q.from, &mut ctx);
        let assigned_names: Vec<String> = stmt.assignments.iter().map(|(c, _)| c.clone()).collect();
        let (base_phys, base_meta, base_qual) = candidates
            .into_iter()
            .find(|(_, meta, _)| {
                assigned_names
                    .iter()
                    .all(|ac| resolve_base_col_for_alias(cte_q, ac, meta, &target_cte.columns).is_some())
            })
            .ok_or_else(|| SqlError::invalid_object(&stmt.target.display()))?;

        let mut mod_ctes = stmt.ctes.clone();
        *mod_ctes[cte_idx].query = inject_tgt_rowid_into_select(&target_cte.query, &base_qual)?;
        if !mod_ctes[cte_idx].columns.is_empty() {
            mod_ctes[cte_idx].columns.push("__tgt_rowid".into());
        }
        ctx.ctes.clear();
        ctx.params.clear();
        let (cte_prefix, _) = lower_ctes_into_prefix(&mod_ctes, None, &mut ctx)?;
        let cte_qual = stmt
            .alias
            .clone()
            .unwrap_or_else(|| target_cte.name.clone());
        let cte_cols = ctx
            .ctes
            .get(&target_cte.name.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default();
        let mut scope: Vec<ScopeColumn> = cte_cols
            .into_iter()
            .map(|mut sc| {
                sc.qualifier = Some(cte_qual.clone());
                sc
            })
            .collect();
        let mut from_list = vec![if cte_qual.eq_ignore_ascii_case(&target_cte.name) {
            sqlite_ident(&target_cte.name)
        } else {
            format!("{} AS {}", sqlite_ident(&target_cte.name), sqlite_ident(&cte_qual))
        }];
        for tref in &stmt.from {
            let (fs, sc) = lower_table_ref(tref, &mut ctx, &[])?;
            from_list.push(fs);
            scope.extend(sc);
        }
        let mut sets = Vec::with_capacity(stmt.assignments.len());
        for (col_name, expr) in &stmt.assignments {
            let cmeta = resolve_base_col_for_alias(cte_q, col_name, &base_meta, &target_cte.columns)
                .ok_or_else(|| SqlError::invalid_column(col_name))?;
            let be = normalize_literal_for_column(expr, &cmeta.sql_type, &mut ctx, &scope)?;
            let checked_sql = wrap_dml_len_check(
                be.sql,
                &cmeta.sql_type,
                "dbo",
                &base_meta.table_name,
                &cmeta.name,
                &mut ctx,
            );
            sets.push(format!("{} = {}", sqlite_ident(&cmeta.name), checked_sql));
        }
        let mut where_parts = vec![format!(
            "\"__tgt\".rowid = {}.\"__tgt_rowid\"",
            sqlite_ident(&cte_qual)
        )];
        if let Some(w) = &stmt.where_clause {
            where_parts.push(lower_expr(w, &mut ctx, &scope)?.sql);
        }
        let mut sql = format!(
            "{cte_prefix}UPDATE {base_phys} AS \"__tgt\" SET {} FROM {} WHERE {}",
            sets.join(", "),
            from_list.join(", "),
            where_parts.join(" AND ")
        );
        let mut output_into = None;
        let output_columns = if let Some(out) = &stmt.output {
            if let Some((into_obj, into_cols)) = &out.into_table {
                let (into_phys, into_meta_cols, _) = ctx.resolve_table_or_view(into_obj)?;
                let target_col_names = if into_cols.is_empty() {
                    into_meta_cols.iter().map(|c| c.name.clone()).collect()
                } else {
                    into_cols.clone()
                };
                output_into = Some((into_phys, target_col_names));
            }
            let (ret_sql, ret_cols) = lower_output_clause(out, &base_meta.columns, DmlOutputKind::Update, Some(&cte_qual), &mut ctx)?;
            sql.push_str(&format!(" RETURNING {ret_sql}"));
            ret_cols
        } else {
            Vec::new()
        };
        return Ok(BoundWrite {
            sql,
            params: ctx.params,
            output_columns,
            output_into,
            track_identity: false,
        });
    }

    let (cte_prefix, _) = lower_ctes_into_prefix(&stmt.ctes, None, &mut ctx)?;

    // Check if target is an updatable single-table view
    if ctx.resolve_table_or_view(&stmt.target).is_err()
        && let Some(cv) = find_view_def(&ctx, &stmt.target, ctx.default_schema)?
        && let SetExpr::Query(vq) = &cv.query.body
        && vq.from.len() == 1
        && vq.from[0].joins.is_empty()
    {
        let candidates = extract_table_candidates(&vq.from, &mut ctx);
        if let Some((base_phys, base_meta, base_qual)) = candidates.into_iter().next() {
            let view_sel = inject_tgt_rowid_into_select(&cv.query, &base_qual)?;
            let view_bound = lower_select_with_ctx(&view_sel, &mut ctx)?;
            let view_qual = stmt
                .alias
                .clone()
                .unwrap_or_else(|| "__view_tgt".to_string());
            let mut scope: Vec<ScopeColumn> = view_bound
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let cname = cv.columns.get(i).cloned().unwrap_or_else(|| c.name.clone());
                    ScopeColumn {
                        qualifier: Some(view_qual.clone()),
                        display_name: cname,
                        physical_name: c.name.clone(),
                        sql_type: c.sql_type.clone(),
                        nullable: c.nullable,
                        is_identity: c.is_identity,
                        computed_sql: None,
                    }
                })
                .collect();
            let mut from_list = vec![format!("({}) AS {}", view_bound.sql, sqlite_ident(&view_qual))];
            for tref in &stmt.from {
                let (fs, sc) = lower_table_ref(tref, &mut ctx, &[])?;
                from_list.push(fs);
                scope.extend(sc);
            }
            let mut sets = Vec::with_capacity(stmt.assignments.len());
            for (col_name, expr) in &stmt.assignments {
                let cmeta = resolve_base_col_for_alias(vq, col_name, &base_meta, &cv.columns)
                    .ok_or_else(|| SqlError::invalid_column(col_name))?;
                let be = normalize_literal_for_column(expr, &cmeta.sql_type, &mut ctx, &scope)?;
                let checked_sql = wrap_dml_len_check(
                    be.sql,
                    &cmeta.sql_type,
                    "dbo",
                    &base_meta.table_name,
                    &cmeta.name,
                    &mut ctx,
                );
                sets.push(format!("{} = {}", sqlite_ident(&cmeta.name), checked_sql));
            }
            let mut where_parts = vec![format!(
                "\"__tgt\".rowid = {}.\"__tgt_rowid\"",
                sqlite_ident(&view_qual)
            )];
            if let Some(w) = &stmt.where_clause {
                where_parts.push(lower_expr(w, &mut ctx, &scope)?.sql);
            }
            let sql = format!(
                "{cte_prefix}UPDATE {base_phys} AS \"__tgt\" SET {} FROM {} WHERE {}",
                sets.join(", "),
                from_list.join(", "),
                where_parts.join(" AND ")
            );
            return Ok(BoundWrite {
                sql,
                params: ctx.params,
                output_columns: Vec::new(),
                output_into: None,
                track_identity: false,
            });
        }
    }

    if stmt.from.is_empty() {
        let (phys, cols, meta_opt) = ctx.resolve_table_or_view(&stmt.target)?;
        let target_meta = meta_opt.ok_or_else(|| SqlError::invalid_object(&stmt.target.display()))?;
        let enc_cols = ctx
            .table_crypto_map_cached(0, target_meta.object_id)
            .unwrap_or_default();

        let target_qual = stmt
            .alias
            .clone()
            .unwrap_or_else(|| stmt.target.table_name().to_string());
        let scope: Vec<ScopeColumn> = cols
            .iter()
            .map(|c| ScopeColumn {
                qualifier: Some(target_qual.clone()),
                display_name: c.name.clone(),
                physical_name: c.name.clone(),
                sql_type: c.sql_type.clone(),
                nullable: c.nullable,
                is_identity: c.is_identity,
                computed_sql: Some(format!("{phys}.{}", sqlite_ident(&c.name))),
            })
            .collect();

        let mut sets = Vec::with_capacity(stmt.assignments.len());
        for (col_name, expr) in &stmt.assignments {
            let cmeta = cols
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(col_name))
                .ok_or_else(|| SqlError::invalid_column(col_name))?;
            if enc_cols.contains_key(&cmeta.name.to_ascii_lowercase()) {
                let be = lower_expr(expr, &mut ctx, &scope)?;
                sets.push(format!("{} = {}", sqlite_ident(&cmeta.name), be.sql));
            } else {
                let be = normalize_literal_for_column(expr, &cmeta.sql_type, &mut ctx, &scope)?;
                let checked_sql = wrap_dml_len_check(
                    be.sql,
                    &cmeta.sql_type,
                    stmt.target.schema_name().unwrap_or("dbo"),
                    stmt.target.table_name(),
                    &cmeta.name,
                    &mut ctx,
                );
                sets.push(format!("{} = {}", sqlite_ident(&cmeta.name), checked_sql));
            }
        }

        let rls_conds = collect_rls_predicates(&[(Some(target_qual.clone()), target_meta)], &scope, &mut ctx)?;

        let mut sql = format!("{cte_prefix}UPDATE {phys} SET {}", sets.join(", "));
        let rc = ctx.vars.rowcount_limit();
        if stmt.top.is_some() || rc > 0 {
            let mut sub = format!("SELECT rowid FROM {phys}");
            let mut sub_where = Vec::new();
            if let Some(w) = &stmt.where_clause {
                let bw = lower_expr(w, &mut ctx, &scope)?;
                sub_where.push(bw.sql);
            }
            sub_where.extend(rls_conds);
            if !sub_where.is_empty() {
                sub.push_str(&format!(" WHERE {}", sub_where.join(" AND ")));
            }
            let eff_limit = if let Some(top) = &stmt.top {
                let top_limit = lower_dml_top_limit(top, &phys, None, stmt.where_clause.as_ref(), &mut ctx, &scope)?;
                if rc > 0 {
                    format!("MIN({top_limit}, {rc})")
                } else {
                    top_limit
                }
            } else {
                rc.to_string()
            };
            sub.push_str(&format!(" LIMIT {eff_limit}"));
            sql.push_str(&format!(" WHERE rowid IN ({sub})"));
        } else {
            let mut w_parts = Vec::new();
            if let Some(w) = &stmt.where_clause {
                let bw = lower_expr(w, &mut ctx, &scope)?;
                w_parts.push(bw.sql);
            }
            w_parts.extend(rls_conds);
            if !w_parts.is_empty() {
                sql.push_str(&format!(" WHERE {}", w_parts.join(" AND ")));
            }
        }

        let mut output_into = None;
        let output_columns = if let Some(out) = &stmt.output {
            if let Some((into_obj, into_cols)) = &out.into_table {
                let (into_phys, into_meta_cols, _) = ctx.resolve_table_or_view(into_obj)?;
                let target_col_names = if into_cols.is_empty() {
                    into_meta_cols.iter().map(|c| c.name.clone()).collect()
                } else {
                    into_cols.clone()
                };
                output_into = Some((into_phys, target_col_names));
            }
            let (ret_sql, ret_cols) = lower_output_clause(out, &cols, DmlOutputKind::Update, Some(&target_qual), &mut ctx)?;
            sql.push_str(&format!(" RETURNING {ret_sql}"));
            ret_cols
        } else {
            Vec::new()
        };

        return Ok(BoundWrite {
            sql,
            params: ctx.params,
            output_columns,
            output_into,
            track_identity: false,
        });
    }

    // Multi-table UPDATE ... FROM ... [JOIN ...]
    let aliases_start = ctx.table_aliases.len();
    let (target_phys, target_cols, target_qual, other_from_sqls, join_conds, scope) =
        resolve_multi_table_target(&stmt.target, &stmt.from, &mut ctx)?;
    let local_rls_aliases: Vec<(Option<String>, TableMeta)> = ctx.table_aliases[aliases_start..]
        .iter()
        .map(|(q, m)| (Some(q.clone()), m.clone()))
        .collect();
    ctx.table_aliases.truncate(aliases_start);

    let mut sets = Vec::with_capacity(stmt.assignments.len());
    for (col_name, expr) in &stmt.assignments {
        let cmeta = target_cols
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col_name))
            .ok_or_else(|| SqlError::invalid_column(col_name))?;
        let be = normalize_literal_for_column(expr, &cmeta.sql_type, &mut ctx, &scope)?;
        let checked_sql = wrap_dml_len_check(
            be.sql,
            &cmeta.sql_type,
            stmt.target.schema_name().unwrap_or("dbo"),
            stmt.target.table_name(),
            &cmeta.name,
            &mut ctx,
        );
        sets.push(format!("{} = {}", sqlite_ident(&cmeta.name), checked_sql));
    }

    let mut sql = format!(
        "{cte_prefix}UPDATE {target_phys} AS {} SET {}",
        sqlite_ident(&target_qual),
        sets.join(", ")
    );
    if !other_from_sqls.is_empty() {
        sql.push_str(&format!(" FROM {}", other_from_sqls.join(", ")));
    }
    let mut where_parts = join_conds;
    if let Some(w) = &stmt.where_clause {
        where_parts.push(lower_expr(w, &mut ctx, &scope)?.sql);
    }
    where_parts.extend(collect_rls_predicates(&local_rls_aliases, &scope, &mut ctx)?);
    if !where_parts.is_empty() {
        sql.push_str(&format!(" WHERE {}", where_parts.join(" AND ")));
    }
    let rc = ctx.vars.rowcount_limit();
    if stmt.top.is_some() || rc > 0 {
        let mut sub_from = format!("{target_phys} AS {}", sqlite_ident(&target_qual));
        if !other_from_sqls.is_empty() {
            sub_from.push_str(&format!(", {}", other_from_sqls.join(", ")));
        }
        // Re-lower join/where cleanly after main WHERE if needed
        let mut sub_conds = Vec::new();
        for tref in &stmt.from {
            for j in &tref.joins {
                if let Some(on) = &j.on {
                    sub_conds.push(lower_expr(on, &mut ctx, &scope)?.sql);
                }
            }
        }
        if let Some(w) = &stmt.where_clause {
            sub_conds.push(lower_expr(w, &mut ctx, &scope)?.sql);
        }
        let sub_where = if sub_conds.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", sub_conds.join(" AND "))
        };
        let eff_limit = if let Some(top) = &stmt.top {
            let top_limit = lower_dml_top_limit(top, &target_phys, Some(&sub_from), stmt.where_clause.as_ref(), &mut ctx, &scope)?;
            if rc > 0 {
                format!("MIN({top_limit}, {rc})")
            } else {
                top_limit
            }
        } else {
            rc.to_string()
        };
        let sub = format!(
            "SELECT {}.rowid FROM {sub_from}{sub_where} LIMIT {eff_limit}",
            sqlite_ident(&target_qual)
        );
        if where_parts.is_empty() {
            sql.push_str(&format!(" WHERE {}.rowid IN ({sub})", sqlite_ident(&target_qual)));
        } else {
            sql.push_str(&format!(" AND {}.rowid IN ({sub})", sqlite_ident(&target_qual)));
        }
    }

    let mut output_into = None;
    let output_columns = if let Some(out) = &stmt.output {
        if let Some((into_obj, into_cols)) = &out.into_table {
            let (into_phys, into_meta_cols, _) = ctx.resolve_table_or_view(into_obj)?;
            let target_col_names = if into_cols.is_empty() {
                into_meta_cols.iter().map(|c| c.name.clone()).collect()
            } else {
                into_cols.clone()
            };
            output_into = Some((into_phys, target_col_names));
        }
        let (ret_sql, ret_cols) = lower_output_clause(out, &target_cols, DmlOutputKind::Update, Some(&target_qual), &mut ctx)?;
        sql.push_str(&format!(" RETURNING {ret_sql}"));
        ret_cols
    } else {
        Vec::new()
    };

    Ok(BoundWrite {
        sql,
        params: ctx.params,
        output_columns,
        output_into,
        track_identity: false,
    })
}

pub fn bind_delete(
    stmt: &DeleteStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<BoundWrite, SqlError> {
    let mut ctx = BindContext::new(conn, vars);

    if stmt.target.parts.len() == 1
        && let Some(cte_idx) = stmt
            .ctes
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(stmt.target.table_name()))
    {
        let _ = lower_ctes_into_prefix(&stmt.ctes[..cte_idx], None, &mut ctx)?;
        let target_cte = &stmt.ctes[cte_idx];
        let SetExpr::Query(cte_q) = &target_cte.query.body else {
            return Err(SqlError::syntax("CTE target is not updatable.", 1));
        };
        let candidates = extract_table_candidates(&cte_q.from, &mut ctx);
        let (base_phys, base_meta, base_qual) = candidates
            .into_iter()
            .next()
            .ok_or_else(|| SqlError::invalid_object(&stmt.target.display()))?;

        let mut mod_ctes = stmt.ctes.clone();
        *mod_ctes[cte_idx].query = inject_tgt_rowid_into_select(&target_cte.query, &base_qual)?;
        if !mod_ctes[cte_idx].columns.is_empty() {
            mod_ctes[cte_idx].columns.push("__tgt_rowid".into());
        }
        ctx.ctes.clear();
        ctx.params.clear();
        let (cte_prefix, _) = lower_ctes_into_prefix(&mod_ctes, None, &mut ctx)?;
        let cte_qual = stmt
            .alias
            .clone()
            .unwrap_or_else(|| target_cte.name.clone());
        let cte_cols = ctx
            .ctes
            .get(&target_cte.name.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default();
        let mut scope: Vec<ScopeColumn> = cte_cols
            .into_iter()
            .map(|mut sc| {
                sc.qualifier = Some(cte_qual.clone());
                sc
            })
            .collect();
        let mut sub_from = vec![if cte_qual.eq_ignore_ascii_case(&target_cte.name) {
            sqlite_ident(&target_cte.name)
        } else {
            format!("{} AS {}", sqlite_ident(&target_cte.name), sqlite_ident(&cte_qual))
        }];
        for tref in &stmt.from {
            let (fs, sc) = lower_table_ref(tref, &mut ctx, &[])?;
            sub_from.push(fs);
            scope.extend(sc);
        }
        let mut sub = format!("SELECT {}.\"__tgt_rowid\" FROM {}", sqlite_ident(&cte_qual), sub_from.join(", "));
        if let Some(w) = &stmt.where_clause {
            sub.push_str(&format!(" WHERE {}", lower_expr(w, &mut ctx, &scope)?.sql));
        }
        let mut sql = format!("{cte_prefix}DELETE FROM {base_phys} WHERE rowid IN ({sub})");
        let mut output_into = None;
        let output_columns = if let Some(out) = &stmt.output {
            if let Some((into_obj, into_cols)) = &out.into_table {
                let (into_phys, into_meta_cols, _) = ctx.resolve_table_or_view(into_obj)?;
                let target_col_names = if into_cols.is_empty() {
                    into_meta_cols.iter().map(|c| c.name.clone()).collect()
                } else {
                    into_cols.clone()
                };
                output_into = Some((into_phys, target_col_names));
            }
            let (ret_sql, ret_cols) = lower_output_clause(out, &base_meta.columns, DmlOutputKind::Delete, Some(&cte_qual), &mut ctx)?;
            sql.push_str(&format!(" RETURNING {ret_sql}"));
            ret_cols
        } else {
            Vec::new()
        };
        return Ok(BoundWrite {
            sql,
            params: ctx.params,
            output_columns,
            output_into,
            track_identity: false,
        });
    }

    let (cte_prefix, _) = lower_ctes_into_prefix(&stmt.ctes, None, &mut ctx)?;

    if ctx.resolve_table_or_view(&stmt.target).is_err()
        && let Some(cv) = find_view_def(&ctx, &stmt.target, ctx.default_schema)?
        && let SetExpr::Query(vq) = &cv.query.body
        && vq.from.len() == 1
        && vq.from[0].joins.is_empty()
    {
        let candidates = extract_table_candidates(&vq.from, &mut ctx);
        if let Some((base_phys, _, base_qual)) = candidates.into_iter().next() {
            let view_sel = inject_tgt_rowid_into_select(&cv.query, &base_qual)?;
            let view_bound = lower_select_with_ctx(&view_sel, &mut ctx)?;
            let view_qual = stmt
                .alias
                .clone()
                .unwrap_or_else(|| "__view_tgt".to_string());
            let mut scope: Vec<ScopeColumn> = view_bound
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let cname = cv.columns.get(i).cloned().unwrap_or_else(|| c.name.clone());
                    ScopeColumn {
                        qualifier: Some(view_qual.clone()),
                        display_name: cname,
                        physical_name: c.name.clone(),
                        sql_type: c.sql_type.clone(),
                        nullable: c.nullable,
                        is_identity: c.is_identity,
                        computed_sql: None,
                    }
                })
                .collect();
            let mut sub_from = vec![format!("({}) AS {}", view_bound.sql, sqlite_ident(&view_qual))];
            for tref in &stmt.from {
                let (fs, sc) = lower_table_ref(tref, &mut ctx, &[])?;
                sub_from.push(fs);
                scope.extend(sc);
            }
            let mut sub = format!("SELECT {}.\"__tgt_rowid\" FROM {}", sqlite_ident(&view_qual), sub_from.join(", "));
            if let Some(w) = &stmt.where_clause {
                sub.push_str(&format!(" WHERE {}", lower_expr(w, &mut ctx, &scope)?.sql));
            }
            let sql = format!("{cte_prefix}DELETE FROM {base_phys} WHERE rowid IN ({sub})");
            return Ok(BoundWrite {
                sql,
                params: ctx.params,
                output_columns: Vec::new(),
                output_into: None,
                track_identity: false,
            });
        }
    }

    if stmt.from.is_empty() {
        let (phys, cols, meta_opt) = ctx.resolve_table_or_view(&stmt.target)?;
        let target_meta = meta_opt.ok_or_else(|| SqlError::invalid_object(&stmt.target.display()))?;

        let target_qual = stmt
            .alias
            .clone()
            .unwrap_or_else(|| stmt.target.table_name().to_string());
        let scope: Vec<ScopeColumn> = cols
            .iter()
            .map(|c| ScopeColumn {
                qualifier: Some(target_qual.clone()),
                display_name: c.name.clone(),
                physical_name: c.name.clone(),
                sql_type: c.sql_type.clone(),
                nullable: c.nullable,
                is_identity: c.is_identity,
                computed_sql: Some(format!("{phys}.{}", sqlite_ident(&c.name))),
            })
            .collect();

        let rls_conds = collect_rls_predicates(&[(Some(target_qual.clone()), target_meta)], &scope, &mut ctx)?;
        let mut sql = format!("{cte_prefix}DELETE FROM {phys}");
        let rc = ctx.vars.rowcount_limit();
        if stmt.top.is_some() || rc > 0 {
            let mut sub = format!("SELECT rowid FROM {phys}");
            let mut sub_where = Vec::new();
            if let Some(w) = &stmt.where_clause {
                let bw = lower_expr(w, &mut ctx, &scope)?;
                sub_where.push(bw.sql);
            }
            sub_where.extend(rls_conds);
            if !sub_where.is_empty() {
                sub.push_str(&format!(" WHERE {}", sub_where.join(" AND ")));
            }
            let eff_limit = if let Some(top) = &stmt.top {
                let top_limit = lower_dml_top_limit(top, &phys, None, stmt.where_clause.as_ref(), &mut ctx, &scope)?;
                if rc > 0 {
                    format!("MIN({top_limit}, {rc})")
                } else {
                    top_limit
                }
            } else {
                rc.to_string()
            };
            sub.push_str(&format!(" LIMIT {eff_limit}"));
            sql.push_str(&format!(" WHERE rowid IN ({sub})"));
        } else {
            let mut w_parts = Vec::new();
            if let Some(w) = &stmt.where_clause {
                let bw = lower_expr(w, &mut ctx, &scope)?;
                w_parts.push(bw.sql);
            }
            w_parts.extend(rls_conds);
            if !w_parts.is_empty() {
                sql.push_str(&format!(" WHERE {}", w_parts.join(" AND ")));
            }
        }

        let mut output_into = None;
        let output_columns = if let Some(out) = &stmt.output {
            if let Some((into_obj, into_cols)) = &out.into_table {
                let (into_phys, into_meta_cols, _) = ctx.resolve_table_or_view(into_obj)?;
                let target_col_names = if into_cols.is_empty() {
                    into_meta_cols.iter().map(|c| c.name.clone()).collect()
                } else {
                    into_cols.clone()
                };
                output_into = Some((into_phys, target_col_names));
            }
            let (ret_sql, ret_cols) = lower_output_clause(out, &cols, DmlOutputKind::Delete, Some(&target_qual), &mut ctx)?;
            sql.push_str(&format!(" RETURNING {ret_sql}"));
            ret_cols
        } else {
            Vec::new()
        };

        return Ok(BoundWrite {
            sql,
            params: ctx.params,
            output_columns,
            output_into,
            track_identity: false,
        });
    }

    // Multi-table DELETE alias FROM ... [JOIN ...]
    let (target_phys, target_cols, target_qual, _, _, _) =
        resolve_multi_table_target(&stmt.target, &stmt.from, &mut ctx)?;
    // Reset params because we lower from_list cleanly for the IN subquery
    ctx.params.clear();
    ctx.ctes.clear();
    let (cte_prefix, _) = lower_ctes_into_prefix(&stmt.ctes, None, &mut ctx)?;
    let aliases_start = ctx.table_aliases.len();
    let mut from_sqls = Vec::new();
    let mut scope = Vec::new();
    for tref in &stmt.from {
        let (fs, sc) = lower_table_ref(tref, &mut ctx, &[])?;
        from_sqls.push(fs);
        scope.extend(sc);
    }
    if !scope.iter().any(|sc| {
        sc.qualifier
            .as_deref()
            .is_some_and(|q| q.eq_ignore_ascii_case(&target_qual))
    }) {
        from_sqls.push(format!("{target_phys} AS {}", sqlite_ident(&target_qual)));
        for c in &target_cols {
            scope.push(ScopeColumn {
                qualifier: Some(target_qual.clone()),
                display_name: c.name.clone(),
                physical_name: c.name.clone(),
                sql_type: c.sql_type.clone(),
                nullable: c.nullable,
                is_identity: c.is_identity,
                computed_sql: None,
            });
        }
    }
    let local_rls_aliases: Vec<(Option<String>, TableMeta)> = ctx.table_aliases[aliases_start..]
        .iter()
        .map(|(q, m)| (Some(q.clone()), m.clone()))
        .collect();
    ctx.table_aliases.truncate(aliases_start);
    let mut sub = format!(
        "SELECT {}.rowid FROM {}",
        sqlite_ident(&target_qual),
        from_sqls.join(", ")
    );
    let mut sub_where = Vec::new();
    if let Some(w) = &stmt.where_clause {
        let bw = lower_expr(w, &mut ctx, &scope)?;
        sub_where.push(bw.sql);
    }
    sub_where.extend(collect_rls_predicates(&local_rls_aliases, &scope, &mut ctx)?);
    if !sub_where.is_empty() {
        sub.push_str(&format!(" WHERE {}", sub_where.join(" AND ")));
    }
    let rc = ctx.vars.rowcount_limit();
    if let Some(top) = &stmt.top {
        let sub_from = from_sqls.join(", ");
        let top_limit = lower_dml_top_limit(top, &target_phys, Some(&sub_from), stmt.where_clause.as_ref(), &mut ctx, &scope)?;
        if rc > 0 {
            sub.push_str(&format!(" LIMIT MIN({top_limit}, {rc})"));
        } else {
            sub.push_str(&format!(" LIMIT {top_limit}"));
        }
    } else if rc > 0 {
        sub.push_str(&format!(" LIMIT {rc}"));
    }

    let mut sql = format!("{cte_prefix}DELETE FROM {target_phys} WHERE rowid IN ({sub})");
    let mut output_into = None;
    let output_columns = if let Some(out) = &stmt.output {
        if let Some((into_obj, into_cols)) = &out.into_table {
            let (into_phys, into_meta_cols, _) = ctx.resolve_table_or_view(into_obj)?;
            let target_col_names = if into_cols.is_empty() {
                into_meta_cols.iter().map(|c| c.name.clone()).collect()
            } else {
                into_cols.clone()
            };
            output_into = Some((into_phys, target_col_names));
        }
        let (ret_sql, ret_cols) = lower_output_clause(out, &target_cols, DmlOutputKind::Delete, Some(&target_qual), &mut ctx)?;
        sql.push_str(&format!(" RETURNING {ret_sql}"));
        ret_cols
    } else {
        Vec::new()
    };

    Ok(BoundWrite {
        sql,
        params: ctx.params,
        output_columns,
        output_into,
        track_identity: false,
    })
}

fn lower_dml_top_limit(
    top: &TopClause,
    phys: &str,
    from_override: Option<&str>,
    where_clause: Option<&Expr>,
    ctx: &mut BindContext<'_>,
    scope: &[ScopeColumn],
) -> Result<String, SqlError> {
    let top_be = lower_expr(&top.expr, ctx, scope)?;
    if !top.percent {
        return Ok(format!("CAST(({}) AS INTEGER)", top_be.sql));
    }
    let from_sql = from_override.unwrap_or(phys);
    let where_2 = if let Some(w) = where_clause {
        let bw = lower_expr(w, ctx, scope)?;
        format!(" WHERE {}", bw.sql)
    } else {
        String::new()
    };
    Ok(format!(
        "(SELECT CAST(ROUND((COUNT(*) * CAST(({}) AS REAL) / 100.0) + 0.499999) AS INTEGER) FROM {from_sql}{where_2})",
        top_be.sql
    ))
}

type MultiTargetResolved = (
    String,
    Vec<ColumnCatalogMeta>,
    String,
    Vec<String>,
    Vec<String>,
    Vec<ScopeColumn>,
);

fn resolve_multi_table_target(
    target: &ObjectName,
    from: &[TableRef],
    ctx: &mut BindContext<'_>,
) -> Result<MultiTargetResolved, SqlError> {
    let tgt_name = target.table_name();
    let mut found_target: Option<(String, Vec<ColumnCatalogMeta>, String)> = None;
    let mut other_froms = Vec::new();
    let mut join_conds = Vec::new();
    let mut scope = Vec::new();

    for tref in from {
        let mut include_factor_as_other = true;
        if let TableFactor::Table { name, alias, .. } = &tref.factor {
            let qual = alias.as_deref().unwrap_or(name.table_name());
            if found_target.is_none()
                && (qual.eq_ignore_ascii_case(tgt_name)
                    || name.table_name().eq_ignore_ascii_case(tgt_name))
            {
                let (phys, cols, meta_opt) = ctx.resolve_table_or_view(name)?;
                let meta = meta_opt.ok_or_else(|| SqlError::invalid_object(&name.display()))?;
                ctx.table_aliases.push((qual.to_string(), meta));
                for c in &cols {
                    scope.push(ScopeColumn {
                        qualifier: Some(qual.to_string()),
                        display_name: c.name.clone(),
                        physical_name: c.name.clone(),
                        sql_type: c.sql_type.clone(),
                        nullable: c.nullable,
                        is_identity: c.is_identity,
                        computed_sql: None,
                    });
                }
                found_target = Some((phys, cols, qual.to_string()));
                include_factor_as_other = false;
            }
        }

        if include_factor_as_other {
            let (fs, sc) = lower_table_factor(&tref.factor, ctx, &scope)?;
            scope.extend(sc);
            other_froms.push(fs);
        }

        for j in &tref.joins {
            let mut matched_join_target = false;
            if found_target.is_none()
                && let TableFactor::Table { name, alias, .. } = &j.right
            {
                let qual = alias.as_deref().unwrap_or(name.table_name());
                if qual.eq_ignore_ascii_case(tgt_name)
                    || name.table_name().eq_ignore_ascii_case(tgt_name)
                {
                    let (phys, cols, meta_opt) = ctx.resolve_table_or_view(name)?;
                    let meta = meta_opt.ok_or_else(|| SqlError::invalid_object(&name.display()))?;
                    ctx.table_aliases.push((qual.to_string(), meta));
                    for c in &cols {
                        scope.push(ScopeColumn {
                            qualifier: Some(qual.to_string()),
                            display_name: c.name.clone(),
                            physical_name: c.name.clone(),
                            sql_type: c.sql_type.clone(),
                            nullable: c.nullable,
                            is_identity: c.is_identity,
                            computed_sql: None,
                        });
                    }
                    found_target = Some((phys, cols, qual.to_string()));
                    matched_join_target = true;
                }
            }
            if !matched_join_target {
                let (rs, rsc) = lower_table_factor(&j.right, ctx, &scope)?;
                scope.extend(rsc);
                other_froms.push(rs);
            }
            if let Some(on) = &j.on {
                let bon = lower_expr(on, ctx, &scope)?;
                join_conds.push(bon.sql);
            }
        }
    }

    if let Some((phys, cols, qual)) = found_target {
        return Ok((phys, cols, qual, other_froms, join_conds, scope));
    }

    // Fallback: target table wasn't listed inside FROM, resolve target directly
    let (phys, cols, meta_opt) = ctx.resolve_table_or_view(target)?;
    let _ = meta_opt.ok_or_else(|| SqlError::invalid_object(&target.display()))?;
    let qual = target.table_name().to_string();
    for c in &cols {
        scope.push(ScopeColumn {
            qualifier: Some(qual.clone()),
            display_name: c.name.clone(),
            physical_name: c.name.clone(),
            sql_type: c.sql_type.clone(),
            nullable: c.nullable,
            is_identity: c.is_identity,
            computed_sql: None,
        });
    }
    Ok((phys, cols, qual, other_froms, join_conds, scope))
}

#[derive(Clone, Copy)]
enum DmlOutputKind {
    Insert,
    Update,
    Delete,
}

fn lower_output_clause(
    out: &OutputClause,
    table_cols: &[ColumnCatalogMeta],
    kind: DmlOutputKind,
    target_qual: Option<&str>,
    ctx: &mut BindContext<'_>,
) -> Result<(String, Vec<ColumnMeta>), SqlError> {
    let mut ret_parts = Vec::new();
    let mut out_cols = Vec::new();
    let mut scope: Vec<ScopeColumn> = Vec::with_capacity(table_cols.len() * 2);
    for c in table_cols {
        if matches!(kind, DmlOutputKind::Insert | DmlOutputKind::Update) {
            scope.push(ScopeColumn {
                qualifier: Some("INSERTED".into()),
                display_name: c.name.clone(),
                physical_name: c.name.clone(),
                sql_type: c.sql_type.clone(),
                nullable: c.nullable,
                is_identity: c.is_identity,
                computed_sql: Some(sqlite_ident(&c.name)),
            });
        }
        if matches!(kind, DmlOutputKind::Delete | DmlOutputKind::Update) {
            scope.push(ScopeColumn {
                qualifier: Some("DELETED".into()),
                display_name: c.name.clone(),
                physical_name: c.name.clone(),
                sql_type: c.sql_type.clone(),
                nullable: c.nullable,
                is_identity: c.is_identity,
                computed_sql: Some(sqlite_ident(&c.name)),
            });
        }
        if matches!(kind, DmlOutputKind::Delete)
            && let Some(tq) = target_qual
            && !tq.eq_ignore_ascii_case("DELETED")
            && !tq.eq_ignore_ascii_case("INSERTED")
        {
            scope.push(ScopeColumn {
                qualifier: Some(tq.to_string()),
                display_name: c.name.clone(),
                physical_name: c.name.clone(),
                sql_type: c.sql_type.clone(),
                nullable: c.nullable,
                is_identity: c.is_identity,
                computed_sql: Some(sqlite_ident(&c.name)),
            });
        }
    }

    for item in &out.items {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                for c in table_cols {
                    ret_parts.push(sqlite_ident(&c.name));
                    out_cols.push(ColumnMeta::new(
                        c.name.clone(),
                        c.sql_type.clone(),
                        c.nullable,
                        c.is_identity,
                    ));
                }
            }
            SelectItem::Expr { expr, alias } => {
                let be = lower_expr(expr, ctx, &scope)?;
                let cname = alias.clone().unwrap_or_else(|| match expr {
                    Expr::CompoundIdent(p) => p.last().cloned().unwrap_or_default(),
                    Expr::Ident(s) => s.clone(),
                    _ => String::new(),
                });
                if cname.is_empty() {
                    ret_parts.push(be.sql);
                } else {
                    ret_parts.push(format!("{} AS {}", be.sql, sqlite_ident(&cname)));
                }
                out_cols.push(ColumnMeta::new(cname, be.sql_type, be.nullable, false));
            }
        }
    }

    let _ = physical_table_name;
    let _ = ensure_schema;
    Ok((ret_parts.join(", "), out_cols))
}

/// Collect undeclared `@param` references in a T-SQL statement (used by `sp_describe_undeclared_parameters`).
pub fn describe_undeclared_parameters(sql_text: &str) -> Result<Vec<(String, SqlType)>, SqlError> {
    describe_undeclared_parameters_impl(None, sql_text, None)
}

pub fn describe_undeclared_parameters_with_conn(
    conn: &Connection,
    sql_text: &str,
    params_decl: Option<&str>,
) -> Result<Vec<(String, SqlType)>, SqlError> {
    describe_undeclared_parameters_impl(Some(conn), sql_text, params_decl)
}

fn describe_undeclared_parameters_impl(
    conn: Option<&Connection>,
    sql_text: &str,
    params_decl: Option<&str>,
) -> Result<Vec<(String, SqlType)>, SqlError> {
    let batch = pockettsql_parser::parse_batch(sql_text)?;
    let mut found: Vec<(String, SqlType)> = Vec::new();
    let mut declared: Vec<String> = Vec::new();

    if let Some(pdecl) = params_decl
        && !pdecl.trim().is_empty()
        && let Ok(pbatch) = pockettsql_parser::parse_batch(&format!("DECLARE {pdecl};"))
    {
        for st in &pbatch.statements {
            if let pockettsql_parser::Stmt::Declare(decls) = st {
                for d in decls {
                    declared.push(d.name.to_ascii_lowercase());
                }
            }
        }
    }

    for stmt in &batch.statements {
        if let pockettsql_parser::Stmt::Declare(decls) = stmt {
            for d in decls {
                declared.push(d.name.to_ascii_lowercase());
            }
        }
        collect_vars_in_stmt(stmt, conn, &declared, &mut found);
    }
    Ok(found)
}

pub fn infer_param_type_from_expr(_name: &str) -> SqlType {
    SqlType::NVarChar(Some(4000))
}

type DescScope = Vec<(Option<String>, Vec<ColumnCatalogMeta>)>;

fn resolve_tbl_cols_for_desc(conn: Option<&Connection>, obj: &ObjectName) -> Vec<ColumnCatalogMeta> {
    let Some(c) = conn else {
        return Vec::new();
    };
    let sch = obj.schema_name().unwrap_or("dbo");
    let tbl = obj.table_name();
    find_table(c, sch, tbl)
        .ok()
        .flatten()
        .map(|m| m.columns)
        .unwrap_or_default()
}

fn collect_from_scope_for_desc(conn: Option<&Connection>, from: &[TableRef]) -> DescScope {
    let mut scope = Vec::new();
    for tr in from {
        if let TableFactor::Table { name, alias, .. } = &tr.factor {
            let cols = resolve_tbl_cols_for_desc(conn, name);
            if !cols.is_empty() {
                scope.push((Some(alias.clone().unwrap_or_else(|| name.table_name().to_string())), cols));
            }
        }
        for j in &tr.joins {
            if let TableFactor::Table { name, alias, .. } = &j.right {
                let cols = resolve_tbl_cols_for_desc(conn, name);
                if !cols.is_empty() {
                    scope.push((Some(alias.clone().unwrap_or_else(|| name.table_name().to_string())), cols));
                }
            }
        }
    }
    scope
}

fn find_col_type_in_desc_scope(expr: &Expr, scope: &[(Option<String>, Vec<ColumnCatalogMeta>)]) -> Option<SqlType> {
    match expr {
        Expr::Ident(c) | Expr::QuotedIdent(c) => scope
            .iter()
            .flat_map(|(_, cols)| cols.iter())
            .find(|col| col.name.eq_ignore_ascii_case(c))
            .map(|col| col.sql_type.clone()),
        Expr::CompoundIdent(parts) if !parts.is_empty() => {
            let cname = parts.last()?.as_str();
            let qual = if parts.len() >= 2 {
                Some(parts[parts.len() - 2].as_str())
            } else {
                None
            };
            scope
                .iter()
                .filter(|(q, _)| {
                    qual.is_none()
                        || q.as_deref()
                            .is_some_and(|sq| sq.eq_ignore_ascii_case(qual.unwrap()))
                })
                .flat_map(|(_, cols)| cols.iter())
                .find(|col| col.name.eq_ignore_ascii_case(cname))
                .map(|col| col.sql_type.clone())
        }
        _ => None,
    }
}

fn unwrap_var_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Var(v) => Some(v.as_str()),
        Expr::Unary { expr, .. } => unwrap_var_name(expr),
        _ => None,
    }
}

fn record_desc_var(
    v: &str,
    inferred: Option<&SqlType>,
    declared: &[String],
    out: &mut Vec<(String, SqlType)>,
) {
    let lower = v.to_ascii_lowercase();
    if declared.contains(&lower) {
        return;
    }
    if let Some((_, existing)) = out
        .iter_mut()
        .find(|(n, _)| n.trim_start_matches('@').eq_ignore_ascii_case(v))
    {
        if matches!(existing, SqlType::NVarChar(Some(4000)))
            && let Some(concrete) = inferred
        {
            *existing = concrete.clone();
        }
    } else {
        out.push((
            format!("@{v}"),
            inferred.cloned().unwrap_or(SqlType::NVarChar(Some(4000))),
        ));
    }
}

fn collect_vars_in_stmt(
    stmt: &pockettsql_parser::Stmt,
    conn: Option<&Connection>,
    declared: &[String],
    out: &mut Vec<(String, SqlType)>,
) {
    use pockettsql_parser::Stmt;
    match stmt {
        Stmt::Select(s) => collect_vars_in_select(s, conn, declared, out),
        Stmt::Insert(i) => {
            let cols = resolve_tbl_cols_for_desc(conn, &i.table);
            let target_types: Vec<SqlType> = if !i.columns.is_empty() {
                i.columns
                    .iter()
                    .map(|cn| {
                        cols.iter()
                            .find(|c| c.name.eq_ignore_ascii_case(cn))
                            .map(|c| c.sql_type.clone())
                            .unwrap_or(SqlType::NVarChar(Some(4000)))
                    })
                    .collect()
            } else {
                cols.iter()
                    .filter(|c| {
                        !c.is_identity && !c.is_computed && !matches!(c.sql_type, SqlType::RowVersion)
                    })
                    .map(|c| c.sql_type.clone())
                    .collect()
            };
            let scope = vec![(Some(i.table.table_name().to_string()), cols)];
            match &i.source {
                InsertSource::Values(rows) => {
                    for r in rows {
                        for (ci, e) in r.iter().enumerate() {
                            if let Some(v) = unwrap_var_name(e) {
                                record_desc_var(v, target_types.get(ci), declared, out);
                            } else {
                                collect_vars_in_expr(e, &scope, conn, declared, out);
                            }
                        }
                    }
                }
                InsertSource::Select(s) => collect_vars_in_select(s, conn, declared, out),
                InsertSource::Exec(ex) => {
                    for a in &ex.args {
                        collect_vars_in_expr(&a.value, &scope, conn, declared, out);
                    }
                }
                InsertSource::DefaultValues => {}
            }
        }
        Stmt::Update(u) => {
            let tcols = resolve_tbl_cols_for_desc(conn, &u.target);
            let mut scope = collect_from_scope_for_desc(conn, &u.from);
            if !tcols.is_empty() {
                scope.insert(
                    0,
                    (
                        Some(u.alias.clone().unwrap_or_else(|| u.target.table_name().to_string())),
                        tcols.clone(),
                    ),
                );
            }
            for (col_name, e) in &u.assignments {
                if let Some(v) = unwrap_var_name(e)
                    && let Some(ty) = tcols.iter().find(|c| c.name.eq_ignore_ascii_case(col_name)).map(|c| &c.sql_type)
                {
                    record_desc_var(v, Some(ty), declared, out);
                } else {
                    collect_vars_in_expr(e, &scope, conn, declared, out);
                }
            }
            if let Some(w) = &u.where_clause {
                collect_vars_in_expr(w, &scope, conn, declared, out);
            }
        }
        Stmt::Delete(d) => {
            let tcols = resolve_tbl_cols_for_desc(conn, &d.target);
            let mut scope = collect_from_scope_for_desc(conn, &d.from);
            if !tcols.is_empty() {
                scope.insert(
                    0,
                    (
                        Some(d.alias.clone().unwrap_or_else(|| d.target.table_name().to_string())),
                        tcols,
                    ),
                );
            }
            if let Some(w) = &d.where_clause {
                collect_vars_in_expr(w, &scope, conn, declared, out);
            }
        }
        Stmt::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_vars_in_expr(condition, &[], conn, declared, out);
            collect_vars_in_stmt(then_branch, conn, declared, out);
            if let Some(el) = else_branch {
                collect_vars_in_stmt(el, conn, declared, out);
            }
        }
        Stmt::BeginEnd(stmts) => {
            for s in stmts {
                collect_vars_in_stmt(s, conn, declared, out);
            }
        }
        _ => {}
    }
}

fn collect_vars_in_set_expr(
    body: &SetExpr,
    conn: Option<&Connection>,
    declared: &[String],
    out: &mut Vec<(String, SqlType)>,
) {
    match body {
        SetExpr::Query(q) => {
            let scope = collect_from_scope_for_desc(conn, &q.from);
            for item in &q.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    collect_vars_in_expr(expr, &scope, conn, declared, out);
                }
            }
            for tr in &q.from {
                for j in &tr.joins {
                    if let Some(on) = &j.on {
                        collect_vars_in_expr(on, &scope, conn, declared, out);
                    }
                }
            }
            if let Some(w) = &q.where_clause {
                collect_vars_in_expr(w, &scope, conn, declared, out);
            }
            if let Some(h) = &q.having {
                collect_vars_in_expr(h, &scope, conn, declared, out);
            }
        }
        SetExpr::SetOp { left, right, .. } => {
            collect_vars_in_set_expr(left, conn, declared, out);
            collect_vars_in_set_expr(right, conn, declared, out);
        }
        SetExpr::Parenthesized(inner) => collect_vars_in_select(inner, conn, declared, out),
    }
}

fn collect_vars_in_select(
    sel: &SelectStmt,
    conn: Option<&Connection>,
    declared: &[String],
    out: &mut Vec<(String, SqlType)>,
) {
    collect_vars_in_set_expr(&sel.body, conn, declared, out);
}

fn collect_vars_in_expr(
    expr: &Expr,
    scope: &[(Option<String>, Vec<ColumnCatalogMeta>)],
    conn: Option<&Connection>,
    declared: &[String],
    out: &mut Vec<(String, SqlType)>,
) {
    match expr {
        Expr::Var(v) => record_desc_var(v, None, declared, out),
        Expr::Unary { expr, .. } => collect_vars_in_expr(expr, scope, conn, declared, out),
        Expr::BinaryOp { op, left, right } => {
            if matches!(
                op,
                BinaryOp::Eq | BinaryOp::Neq | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
            ) {
                if let Some(ty) = find_col_type_in_desc_scope(left, scope)
                    && let Some(v) = unwrap_var_name(right)
                {
                    record_desc_var(v, Some(&ty), declared, out);
                    return;
                }
                if let Some(ty) = find_col_type_in_desc_scope(right, scope)
                    && let Some(v) = unwrap_var_name(left)
                {
                    record_desc_var(v, Some(&ty), declared, out);
                    return;
                }
            }
            collect_vars_in_expr(left, scope, conn, declared, out);
            collect_vars_in_expr(right, scope, conn, declared, out);
        }
        Expr::IsNull { expr, .. } => collect_vars_in_expr(expr, scope, conn, declared, out),
        Expr::IsDistinctFrom { left, right, .. } => {
            collect_vars_in_expr(left, scope, conn, declared, out);
            collect_vars_in_expr(right, scope, conn, declared, out);
        }
        Expr::JsonObject { pairs, .. } => {
            for (k, v) in pairs {
                collect_vars_in_expr(k, scope, conn, declared, out);
                collect_vars_in_expr(v, scope, conn, declared, out);
            }
        }
        Expr::JsonArray { items, .. } => {
            for i in items {
                collect_vars_in_expr(i, scope, conn, declared, out);
            }
        }
        Expr::JsonObjectAgg { key, value, .. } => {
            collect_vars_in_expr(key, scope, conn, declared, out);
            collect_vars_in_expr(value, scope, conn, declared, out);
        }
        Expr::JsonArrayAgg {
            value, order_by, ..
        } => {
            collect_vars_in_expr(value, scope, conn, declared, out);
            for o in order_by {
                collect_vars_in_expr(&o.expr, scope, conn, declared, out);
            }
        }
        Expr::InList { expr, list, .. } => {
            let inferred = find_col_type_in_desc_scope(expr, scope);
            collect_vars_in_expr(expr, scope, conn, declared, out);
            for item in list {
                if let (Some(ty), Some(v)) = (&inferred, unwrap_var_name(item)) {
                    record_desc_var(v, Some(ty), declared, out);
                } else {
                    collect_vars_in_expr(item, scope, conn, declared, out);
                }
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            let inferred = find_col_type_in_desc_scope(expr, scope);
            collect_vars_in_expr(expr, scope, conn, declared, out);
            for bound_e in [low.as_ref(), high.as_ref()] {
                if let (Some(ty), Some(v)) = (&inferred, unwrap_var_name(bound_e)) {
                    record_desc_var(v, Some(ty), declared, out);
                } else {
                    collect_vars_in_expr(bound_e, scope, conn, declared, out);
                }
            }
        }
        Expr::Like { expr, pattern, .. } => {
            collect_vars_in_expr(expr, scope, conn, declared, out);
            collect_vars_in_expr(pattern, scope, conn, declared, out);
        }
        Expr::FunctionCall { args, .. } => {
            for a in args {
                if let FunctionArg::Expr(e) = a {
                    collect_vars_in_expr(e, scope, conn, declared, out);
                }
            }
        }
        Expr::Cast { expr, sql_type, .. } | Expr::Convert { expr, sql_type, .. } => {
            if let Some(v) = unwrap_var_name(expr) {
                record_desc_var(v, Some(sql_type), declared, out);
            } else {
                collect_vars_in_expr(expr, scope, conn, declared, out);
            }
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            if let Some(op) = operand {
                collect_vars_in_expr(op, scope, conn, declared, out);
            }
            for (w, t) in when_clauses {
                collect_vars_in_expr(w, scope, conn, declared, out);
                collect_vars_in_expr(t, scope, conn, declared, out);
            }
            if let Some(el) = else_clause {
                collect_vars_in_expr(el, scope, conn, declared, out);
            }
        }
        Expr::Subquery(s) => collect_vars_in_select(s, conn, declared, out),
        _ => {}
    }
}

fn wrap_dml_len_check(
    expr_sql: String,
    col_type: &SqlType,
    schema_name: &str,
    table_name: &str,
    col_name: &str,
    ctx: &mut BindContext<'_>,
) -> String {
    match col_type {
        SqlType::TinyInt => return format!("tsql_check_int_range({expr_sql}, 0, 255, 'tinyint')"),
        SqlType::SmallInt => return format!("tsql_check_int_range({expr_sql}, -32768, 32767, 'smallint')"),
        SqlType::Int => return format!("tsql_check_int_range({expr_sql}, -2147483648, 2147483647, 'int')"),
        SqlType::Binary(n) => {
            let stbl_idx = ctx.push_param(SqlValue::String(format!("{schema_name}.{table_name}")));
            let col_idx = ctx.push_param(SqlValue::String(col_name.to_string()));
            let compat = ctx.vars.compat_level();
            return format!(
                "tsql_check_bin_len({expr_sql}, {}, 1, tsql_db_name(), ?{stbl_idx}, ?{col_idx}, {compat})",
                *n
            );
        }
        SqlType::Decimal { precision, scale } => {
            return format!("tsql_convert('DECIMAL({precision},{scale})', {expr_sql}, 0, 0)");
        }
        SqlType::SmallMoney => return format!("tsql_convert('SMALLMONEY', {expr_sql}, 0, 0)"),
        SqlType::Money => return format!("tsql_convert('MONEY', {expr_sql}, 0, 0)"),
        SqlType::SmallDateTime => {
            return format!("tsql_convert('SMALLDATETIME', {expr_sql}, 0, 0)");
        }
        SqlType::VarBinary(Some(n)) => {
            let stbl_idx = ctx.push_param(SqlValue::String(format!("{schema_name}.{table_name}")));
            let col_idx = ctx.push_param(SqlValue::String(col_name.to_string()));
            let compat = ctx.vars.compat_level();
            return format!(
                "tsql_check_bin_len({expr_sql}, {}, 0, tsql_db_name(), ?{stbl_idx}, ?{col_idx}, {compat})",
                *n
            );
        }
        _ => {}
    }
    let (max_len, fixed_char_len) = match col_type {
        SqlType::Char(n) | SqlType::NChar(n) => (Some(*n as i64), Some(*n as i64)),
        SqlType::VarChar(Some(n)) | SqlType::NVarChar(Some(n)) => (Some(*n as i64), None),
        _ => (None, None),
    };
    let Some(limit) = max_len else {
        return expr_sql;
    };
    let stbl_idx = ctx.push_param(SqlValue::String(format!("{schema_name}.{table_name}")));
    let col_idx = ctx.push_param(SqlValue::String(col_name.to_string()));
    let compat = ctx.vars.compat_level();
    let checked = format!("tsql_check_str_len({expr_sql}, {limit}, tsql_db_name(), ?{stbl_idx}, ?{col_idx}, {compat})");
    if let Some(pad_len) = fixed_char_len {
        format!("tsql_pad_char({checked}, {pad_len})")
    } else {
        checked
    }
}

fn set_expr_references_name(se: &SetExpr, target: &str) -> bool {
    match se {
        SetExpr::Query(q) => q.from.iter().any(|tr| {
            let f_hit = match &tr.factor {
                TableFactor::Table { name, .. } => {
                    name.parts.len() == 1 && name.table_name().eq_ignore_ascii_case(target)
                }
                TableFactor::Derived { query, .. } => set_expr_references_name(&query.body, target),
                _ => false,
            };
            f_hit
                || tr.joins.iter().any(|j| match &j.right {
                    TableFactor::Table { name, .. } => {
                        name.parts.len() == 1 && name.table_name().eq_ignore_ascii_case(target)
                    }
                    TableFactor::Derived { query, .. } => {
                        set_expr_references_name(&query.body, target)
                    }
                    _ => false,
                })
        }),
        SetExpr::SetOp { left, right, .. } => {
            set_expr_references_name(left, target) || set_expr_references_name(right, target)
        }
        SetExpr::Parenthesized(s) => set_expr_references_name(&s.body, target),
    }
}

fn needs_insert_select_coercion(src: &SqlType, tgt: &SqlType) -> bool {
    if src == tgt || matches!(src, SqlType::Null) {
        return false;
    }
    matches!(
        tgt,
        SqlType::UniqueIdentifier
            | SqlType::Bit
            | SqlType::Decimal { .. }
            | SqlType::Money
            | SqlType::SmallMoney
            | SqlType::Date
            | SqlType::Time(_)
            | SqlType::DateTime
            | SqlType::SmallDateTime
            | SqlType::DateTime2(_)
            | SqlType::DateTimeOffset(_)
            | SqlType::VarBinary(_)
            | SqlType::Binary(_)
    )
}
