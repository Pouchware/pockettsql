use std::collections::HashMap;

use pockettsql_catalog::{
    ColumnCatalogMeta, TableMeta, ensure_schema, find_active_rls_policies, find_fulltext_index,
    find_module, find_synonym, find_table, physical_table_name, resolve_system_view,
};
use pockettsql_parser::{
    DeleteStmt, Expr, FunctionArg, FunctionKind, InsertSource, InsertStmt, JoinType, ObjectName,
    OrderByExpr, OutputClause, QuerySpec, SelectItem, SelectStmt, SetExpr, SetOp, Stmt,
    TableFactor, TableRef, TopClause, UpdateStmt,
};
use crate::lower::sqlite_table_ref;
use pockettsql_types::{ColumnCryptoMeta, ColumnMeta, SqlError, SqlType, SqlValue};
use rusqlite::Connection;

use crate::expr::{BoundExpr, lower_correlated_subquery, lower_expr, normalize_literal_for_column};
use crate::lower::sqlite_ident;
use crate::subst::subst_select;

pub trait SessionVarsView {
    fn get_var(&self, name: &str) -> Option<(SqlType, SqlValue)>;
    fn get_sys_var(&self, name: &str) -> Option<(SqlType, SqlValue)>;
    fn last_identity(&self) -> i64;
    fn last_catch_error(&self) -> Option<&SqlError>;
    fn find_temp_table(&self, _name: &str) -> Option<TableMeta> {
        None
    }
    fn resolve_external_table(&self, _db: &str, _schema: &str, _table: &str) -> Option<(String, TableMeta)> {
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
    fn current_database(&self) -> String {
        "master".to_string()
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
    fn last_identity(&self) -> i64 {
        0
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

pub struct BindContext<'a> {
    pub conn: &'a Connection,
    pub vars: &'a dyn SessionVarsView,
    pub default_schema: &'a str,
    pub params: Vec<SqlValue>,
    pub ctes: HashMap<String, Vec<ScopeColumn>>,
    pub outer_scope: Vec<ScopeColumn>,
    pub table_aliases: Vec<(String, TableMeta)>,
    pub active_rls_objects: Vec<i64>,
    pub active_grouping_set: Option<Vec<Expr>>,
    pub window_defs: HashMap<String, pockettsql_parser::WindowSpec>,
    pub last_identity: i64,
    pub last_catch_error: Option<SqlError>,
}

impl<'a> BindContext<'a> {
    pub fn new(conn: &'a Connection, vars: &'a dyn SessionVarsView) -> Self {
        Self {
            conn,
            vars,
            default_schema: "dbo",
            params: Vec::new(),
            ctes: HashMap::new(),
            outer_scope: Vec::new(),
            table_aliases: Vec::new(),
            active_rls_objects: Vec::new(),
            active_grouping_set: None,
            window_defs: HashMap::new(),
            last_identity: vars.last_identity(),
            last_catch_error: vars.last_catch_error().cloned(),
        }
    }

    pub fn push_param(&mut self, val: SqlValue) -> usize {
        self.params.push(val);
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

    pub fn resolve_synonym_target(&self, obj: &ObjectName) -> Result<Option<ObjectName>, SqlError> {
        let mut cur = obj.clone();
        let mut resolved_any = false;
        for _ in 0..4 {
            let tbl = cur.table_name();
            if cur.db_name().is_some() || tbl.starts_with('#') || tbl.starts_with('@') {
                break;
            }
            let schema = cur.schema_name().unwrap_or(self.default_schema);
            let target_str = match find_synonym(self.conn, schema, tbl)? {
                Some(s) => Some(s),
                None if cur.schema_name().is_none() && !schema.eq_ignore_ascii_case("dbo") => {
                    find_synonym(self.conn, "dbo", tbl)?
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
            return Ok((sqlite_ident(view_name), cols, None));
        }

        if let Some(tm) = find_table(self.conn, schema, table)? {
            let cols = tm.columns.clone();
            let sql_ref = sqlite_table_ref(&tm.physical_name);
            return Ok((sql_ref, cols, Some(tm)));
        }

        // Fallback: if schema omitted, check dbo
        if obj.schema_name().is_none()
            && let Some(tm) = find_table(self.conn, "dbo", table)?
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
    pub columns: Vec<ColumnMeta>,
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
    Ok(bound)
}

pub fn lower_select_with_ctx(
    stmt: &SelectStmt,
    ctx: &mut BindContext<'_>,
) -> Result<BoundQuery, SqlError> {
    let mut cte_sqls = Vec::new();
    let mut any_recursive = false;
    for cte in &stmt.ctes {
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
            let (mut lsql, lcols, _, _) = lower_set_expr(left, ctx, &[])?;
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
            let max_rec_opt = stmt.max_recursion.filter(|&n| n > 0);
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
                    },
                    alias: Some("__pockettsql_depth".into()),
                });
                let (rsql, _, _, _) = lower_query_spec(&rq_mod, ctx, &[])?;
                lsql = format!("SELECT __rec_anc.*, 0 AS \"__pockettsql_depth\" FROM ({lsql}) AS __rec_anc");
                ctx.ctes.insert(cte.name.to_ascii_lowercase(), cols);
                let kw = if *all { "UNION ALL" } else { "UNION" };
                format!("{lsql} {kw} {rsql}")
            } else {
                ctx.ctes.insert(cte.name.to_ascii_lowercase(), cols);
                let (rsql, _, _, _) = lower_set_expr(right, ctx, &[])?;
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

    let (body_sql, columns, top_spec_opt, scope_for_order) =
        lower_set_expr(&stmt.body, ctx, &stmt.order_by)?;

    let mut sql = String::new();
    if !cte_sqls.is_empty() {
        sql.push_str(if any_recursive { "WITH RECURSIVE " } else { "WITH " });
        sql.push_str(&cte_sqls.join(", "));
        sql.push(' ');
    }
    sql.push_str(&body_sql);

    let mut order_clause = String::new();
    if !stmt.order_by.is_empty() {
        let mut obs = Vec::new();
        for o in &stmt.order_by {
            let be = lower_expr(&o.expr, ctx, &scope_for_order)?;
            let dir = if o.asc { "ASC" } else { "DESC" };
            let coll = if matches!(be.sql_type, SqlType::DateTimeOffset(_)) {
                " COLLATE DateTimeOffset_UTC"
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
        let filter_sql = if percent {
            format!("((__top.\"__pockettsql_top_rn\" - 1) * 100) < (__top.\"__pockettsql_top_tot\" * ({top_sql})) ORDER BY __top.\"__pockettsql_top_rn\" ASC")
        } else {
            format!("__top.\"__pockettsql_top_rnk\" <= ({top_sql}) ORDER BY __top.\"__pockettsql_top_rnk\" ASC")
        };
        let wrapped = format!(
            "SELECT {} FROM ({sql}) AS __top WHERE {filter_sql}",
            out_select_cols.join(", ")
        );
        return Ok(BoundQuery {
            sql: wrapped,
            params: Vec::new(),
            columns,
        });
    }

    sql.push_str(&order_clause);

    if let Some(off) = &stmt.offset {
        let bo = lower_expr(off, ctx, &scope_for_order)?;
        if let Some(fet) = &stmt.fetch {
            let bf = lower_expr(fet, ctx, &scope_for_order)?;
            sql.push_str(&format!(" LIMIT {} OFFSET {}", bf.sql, bo.sql));
        } else {
            sql.push_str(&format!(" LIMIT -1 OFFSET {}", bo.sql));
        }
    } else if let Some((top_sql, _, _)) = top_spec_opt {
        sql.push_str(&format!(" LIMIT {top_sql}"));
    }

    Ok(BoundQuery {
        sql,
        params: Vec::new(),
        columns,
    })
}

type TopSpec = (String, bool, bool);
type LowerSetResult = (String, Vec<ColumnMeta>, Option<TopSpec>, Vec<ScopeColumn>);

fn lower_set_expr(
    set_expr: &SetExpr,
    ctx: &mut BindContext<'_>,
    outer_order_by: &[OrderByExpr],
) -> Result<LowerSetResult, SqlError> {
    match set_expr {
        SetExpr::Query(q) => lower_query_spec(q, ctx, outer_order_by),
        SetExpr::Parenthesized(inner) => {
            let sub = lower_select_with_ctx(inner, ctx)?;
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
            Ok((format!("SELECT * FROM ({})", sub.sql), sub.columns, None, scope))
        }
        SetExpr::SetOp {
            op,
            all,
            left,
            right,
        } => {
            let (lsql, lcols, _, lscope) = lower_set_expr(left, ctx, &[])?;
            let (rsql, _, _, _) = lower_set_expr(right, ctx, &[])?;
            let kw = match (op, *all) {
                (SetOp::Union, true) => "UNION ALL",
                (SetOp::Union, false) => "UNION",
                (SetOp::Intersect, _) => "INTERSECT",
                (SetOp::Except, _) => "EXCEPT",
            };
            Ok((format!("{lsql} {kw} {rsql}"), lcols, None, lscope))
        }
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
        let mut union_sqls = Vec::with_capacity(sets.len());
        let mut first_cols = Vec::new();
        let mut first_scope = Vec::new();
        for (idx, active_set) in sets.iter().enumerate() {
            let prev_gs = ctx.active_grouping_set.replace(active_set.clone());
            let mut sub_q = q.clone();
            sub_q.group_by = active_set.clone();
            sub_q.group_by_sets = None;
            for item in &mut sub_q.projection {
                if let SelectItem::Expr { expr, alias } = item
                    && q.group_by.iter().any(|g| exprs_match_group(g, expr))
                    && !active_set.iter().any(|a| exprs_match_group(a, expr))
                {
                    if alias.is_none() {
                        *alias = match expr {
                            Expr::Ident(id) => Some(id.clone()),
                            Expr::CompoundIdent(p) => p.last().cloned(),
                            _ => None,
                        };
                    }
                    *expr = Expr::Null;
                }
            }
            let (s_sql, s_cols, _, s_scope) = lower_single_query_spec(&sub_q, ctx, &[])?;
            ctx.active_grouping_set = prev_gs;
            if idx == 0 {
                first_cols = s_cols;
                first_scope = s_scope
                    .into_iter()
                    .map(|mut sc| {
                        sc.qualifier = None;
                        sc.physical_name = sc.display_name.clone();
                        sc.computed_sql = None;
                        sc
                    })
                    .collect();
            } else {
                for (fc, sc) in first_cols.iter_mut().zip(s_cols.iter()) {
                    if matches!(fc.sql_type, SqlType::Null) && !matches!(sc.sql_type, SqlType::Null) {
                        fc.sql_type = sc.sql_type.clone();
                    }
                }
                for (fs, ss) in first_scope.iter_mut().zip(s_scope.iter()) {
                    if matches!(fs.sql_type, SqlType::Null) && !matches!(ss.sql_type, SqlType::Null) {
                        fs.sql_type = ss.sql_type.clone();
                    }
                }
            }
            union_sqls.push(s_sql);
        }
        return Ok((
            format!("SELECT * FROM ({})", union_sqls.join(" UNION ALL ")),
            first_cols,
            None,
            first_scope,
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
        let policies = find_active_rls_policies(ctx.conn, meta.object_id)?;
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
            if let Some(m) = find_module(ctx.conn, f_schema, f_name, Some("IF"))?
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
                    subst.insert(first_param.name.to_ascii_lowercase(), arg_expr);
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

    for tref in &q.from {
        let (part_sql, part_scope) = lower_table_ref(tref, ctx, &[])?;
        from_parts.push(part_sql);
        scope.extend(part_scope);
    }
    let local_aliases: Vec<(String, TableMeta)> = ctx.table_aliases[aliases_start..].to_vec();
    let db_id = pockettsql_catalog::tde::lookup_database_id(ctx.conn, &ctx.vars.current_database());
    let mut alias_crypto: HashMap<String, HashMap<String, ColumnCryptoMeta>> = HashMap::new();
    for (alias_name, tmeta) in &local_aliases {
        if let Ok(cmap) =
            pockettsql_catalog::tde::load_table_column_crypto_map(ctx.conn, db_id, tmeta.object_id)
            && !cmap.is_empty()
        {
            alias_crypto.insert(alias_name.to_ascii_lowercase(), cmap);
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
                let mut be = lower_expr(expr, ctx, &expr_scope)?;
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
                            if anon_counter == 1 {
                                String::new()
                            } else {
                                format!("column_{anon_counter}")
                            }
                        }
                    }
                };
                if col_name.is_empty() {
                    proj_sqls.push(be.sql.clone());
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
        let limit_sql = lower_expr(&top.expr, ctx, &expr_scope)?.sql;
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

    ctx.window_defs = saved_windows;
    ctx.table_aliases.truncate(aliases_start);
    Ok((sql, out_cols, top_spec, order_scope))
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
        if matches!(j.join_type, JoinType::CrossApply | JoinType::OuterApply)
            && let TableFactor::Derived { query, alias } = &j.right
        {
            let (rsql, rscope) = lower_apply_derived(query, alias, ctx, &scope)?;
            let join_kw = if matches!(j.join_type, JoinType::OuterApply) {
                "LEFT JOIN"
            } else {
                "JOIN"
            };
            scope.extend(rscope);
            sql.push_str(&format!(" {join_kw} {rsql} ON 1=1"));
            continue;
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

fn lower_apply_derived(
    query: &SelectStmt,
    alias: &str,
    ctx: &mut BindContext<'_>,
    outer_scope: &[ScopeColumn],
) -> Result<(String, Vec<ScopeColumn>), SqlError> {
    let sub = lower_correlated_subquery(query, ctx, outer_scope)?;
    let q_ident = sqlite_ident(alias);
    let mut pairs = Vec::with_capacity(sub.columns.len());
    let mut scope = Vec::with_capacity(sub.columns.len());
    for (i, c) in sub.columns.iter().enumerate() {
        let key = format!("c{i}");
        let src_col = if c.name.is_empty() {
            format!("column_{}", i + 1)
        } else {
            c.name.clone()
        };
        pairs.push(format!("'{key}', __ap_row.{}", sqlite_ident(&src_col)));
        let path_idx = ctx.push_param(SqlValue::String(format!("$.{key}")));
        let spec_idx = ctx.push_param(SqlValue::String(c.sql_type.serialize_spec()));
        scope.push(ScopeColumn {
            qualifier: Some(alias.to_string()),
            display_name: c.name.clone(),
            physical_name: c.name.clone(),
            sql_type: c.sql_type.clone(),
            nullable: true,
            is_identity: false,
            computed_sql: Some(format!(
                "tsql_convert(?{spec_idx}, json_extract({q_ident}.\"value\", ?{path_idx}), 0, 0)"
            )),
        });
    }
    let sql = format!(
        "json_each((SELECT COALESCE(json_group_array(json_object({})), '[]') FROM ({}) AS __ap_row)) AS {q_ident}",
        pairs.join(", "),
        sub.sql
    );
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
            alias,
            ..
        } => {
            if name.parts.len() == 1 {
                let key = name.table_name().to_ascii_lowercase();
                if let Some(cte_cols) = ctx.ctes.get(&key) {
                    let qual = alias
                        .clone()
                        .unwrap_or_else(|| name.table_name().to_string());
                    let scope = cte_cols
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
                        pockettsql_catalog::find_temporal_meta(ctx.conn, meta.object_id)?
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
                    let mod_opt = find_module(ctx.conn, schema, tbl, Some("V"))?.or_else(|| {
                        if view_obj.schema_name().is_none() {
                            find_module(ctx.conn, "dbo", tbl, Some("V"))
                                .ok()
                                .flatten()
                        } else {
                            None
                        }
                    });
                    let Some(m) = mod_opt else {
                        return Err(orig_err);
                    };
                    let batch = pockettsql_parser::parse_batch(&m.definition)?;
                    let Some(pockettsql_parser::Stmt::CreateView(cv)) = batch.statements.first() else {
                        return Err(orig_err);
                    };
                    let sub = lower_select_with_ctx(&cv.query, ctx)?;
                    let qual = alias.clone().unwrap_or_else(|| tbl.to_string());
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
        TableFactor::Derived { query, alias } => {
            let sub = lower_select_with_ctx(query, ctx)?;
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
        TableFactor::Values {
            rows,
            alias,
            columns,
        } => {
            if rows.is_empty() {
                return Err(SqlError::syntax("VALUES clause cannot be empty.", 1));
            }
            let mut row_selects = Vec::with_capacity(rows.len());
            let mut col_types = Vec::new();
            for (r_idx, row) in rows.iter().enumerate() {
                let mut proj = Vec::with_capacity(row.len());
                for (c_idx, expr) in row.iter().enumerate() {
                    let be = lower_expr(expr, ctx, outer_scope)?;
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
                                computed_sql: Some(format!("CAST({q_ident}.\"value\" AS TEXT)")),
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
                            let jpath = col
                                .path
                                .clone()
                                .unwrap_or_else(|| format!("$.{}", col.name));
                            let path_idx = ctx.push_param(SqlValue::String(jpath));
                            let computed_sql = if col.as_json {
                                format!("tsql_json_query({q_ident}.\"value\", ?{path_idx})")
                            } else {
                                let spec_idx =
                                    ctx.push_param(SqlValue::String(col.sql_type.serialize_spec()));
                                format!(
                                    "tsql_convert(?{spec_idx}, json_extract({q_ident}.\"value\", ?{path_idx}), 0, 0)"
                                )
                            };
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
                    let meta = find_table(ctx.conn, sch, tbl_name)?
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
                    let ct_meta = find_table(ctx.conn, "cdc", &format!("{ci}_CT"))?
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
                _ => {
                    let schema = name.schema_name().unwrap_or(ctx.default_schema);
                    let tbl = name.table_name();
                    let tvf_opt = find_module(ctx.conn, schema, tbl, Some("IF"))?.or_else(|| {
                        if name.schema_name().is_none() {
                            find_module(ctx.conn, "dbo", tbl, Some("IF")).ok().flatten()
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
                            subst.insert(p.name.to_ascii_lowercase(), arg_e);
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

pub fn bind_insert(
    stmt: &InsertStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<BoundWrite, SqlError> {
    let mut ctx = BindContext::new(conn, vars);
    let (phys, cols, meta_opt) = ctx.resolve_table_or_view(&stmt.table)?;
    let meta = meta_opt
        .as_ref()
        .ok_or_else(|| SqlError::invalid_object(&stmt.table.display()))?;
    let temporal_opt = pockettsql_catalog::find_temporal_meta(conn, meta.object_id)?;
    let enc_cols = pockettsql_catalog::tde::load_table_column_crypto_map(conn, 0, meta.object_id)
        .unwrap_or_default();

    let mut seq_defaults: Vec<(String, String, String)> = Vec::new();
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
                && let Some(seq_ref) = def.strip_prefix("NEXT VALUE FOR ")
            {
                let mut parts = seq_ref.splitn(2, '.');
                let s = parts.next().unwrap_or("dbo").to_string();
                let n = parts.next().unwrap_or(seq_ref).to_string();
                seq_defaults.push((c.name.clone(), s, n));
                resolved.push(c.clone());
            }
        }
        resolved
    };

    let explicit_col_count = target_cols.len() - seq_defaults.len();
    let col_names: Vec<String> = target_cols.iter().map(|c| sqlite_ident(&c.name)).collect();

    let mut sql = format!("INSERT INTO {phys}");
    match &stmt.source {
        InsertSource::DefaultValues => {
            sql.push_str(" DEFAULT VALUES");
        }
        InsertSource::Values(rows) => {
            sql.push_str(&format!(" ({})", col_names.join(", ")));
            sql.push_str(" VALUES ");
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
                        if let Some(def) = &col.default_expr
                            && let Some(seq_ref) = def.strip_prefix("NEXT VALUE FOR ")
                        {
                            let mut parts = seq_ref.splitn(2, '.');
                            let s = parts.next().unwrap_or("dbo").to_string();
                            let n = parts.next().unwrap_or(seq_ref).to_string();
                            let si = ctx.push_param(SqlValue::String(s));
                            let ni = ctx.push_param(SqlValue::String(n));
                            vals.push(format!("tsql_next_seq(?{si}, ?{ni})"));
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
                for (_, s, n) in &seq_defaults {
                    let si = ctx.push_param(SqlValue::String(s.clone()));
                    let ni = ctx.push_param(SqlValue::String(n.clone()));
                    vals.push(format!("tsql_next_seq(?{si}, ?{ni})"));
                }
                row_sqls.push(format!("({})", vals.join(", ")));
            }
            sql.push_str(&row_sqls.join(", "));
        }
        InsertSource::Select(sel) => {
            sql.push_str(&format!(" ({}) ", col_names.join(", ")));
            let sub = lower_select_with_ctx(sel, &mut ctx)?;
            if seq_defaults.is_empty() {
                sql.push_str(&sub.sql);
            } else {
                let mut seq_exprs = Vec::new();
                for (_, s, n) in &seq_defaults {
                    let si = ctx.push_param(SqlValue::String(s.clone()));
                    let ni = ctx.push_param(SqlValue::String(n.clone()));
                    seq_exprs.push(format!("tsql_next_seq(?{si}, ?{ni})"));
                }
                sql.push_str(&format!(
                    "SELECT __ins_sub.*, {} FROM ({}) AS __ins_sub",
                    seq_exprs.join(", "),
                    sub.sql
                ));
            }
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
        let (ret_sql, ret_cols) = lower_output_clause(out, &cols, &mut ctx)?;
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

pub fn bind_update(
    stmt: &UpdateStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<BoundWrite, SqlError> {
    let mut ctx = BindContext::new(conn, vars);

    if stmt.from.is_empty() {
        let (phys, cols, meta_opt) = ctx.resolve_table_or_view(&stmt.target)?;
        let target_meta = meta_opt.ok_or_else(|| SqlError::invalid_object(&stmt.target.display()))?;
        let enc_cols =
            pockettsql_catalog::tde::load_table_column_crypto_map(conn, 0, target_meta.object_id)
                .unwrap_or_default();

        let scope: Vec<ScopeColumn> = cols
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

        let rls_conds = collect_rls_predicates(&[(None, target_meta)], &scope, &mut ctx)?;

        let mut sql = format!("UPDATE {phys} SET {}", sets.join(", "));
        if let Some(top) = &stmt.top {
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
            let top_limit = lower_dml_top_limit(top, &phys, None, stmt.where_clause.as_ref(), &mut ctx, &scope)?;
            sub.push_str(&format!(" LIMIT {top_limit}"));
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
            let (ret_sql, ret_cols) = lower_output_clause(out, &cols, &mut ctx)?;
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
        "UPDATE {target_phys} AS {} SET {}",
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
    if let Some(top) = &stmt.top {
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
        let top_limit = lower_dml_top_limit(top, &target_phys, Some(&sub_from), stmt.where_clause.as_ref(), &mut ctx, &scope)?;
        let sub = format!(
            "SELECT {}.rowid FROM {sub_from}{sub_where} LIMIT {top_limit}",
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
        let (ret_sql, ret_cols) = lower_output_clause(out, &target_cols, &mut ctx)?;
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

    if stmt.from.is_empty() {
        let (phys, cols, meta_opt) = ctx.resolve_table_or_view(&stmt.target)?;
        let target_meta = meta_opt.ok_or_else(|| SqlError::invalid_object(&stmt.target.display()))?;

        let scope: Vec<ScopeColumn> = cols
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

        let rls_conds = collect_rls_predicates(&[(None, target_meta)], &scope, &mut ctx)?;
        let mut sql = format!("DELETE FROM {phys}");
        if let Some(top) = &stmt.top {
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
            let top_limit = lower_dml_top_limit(top, &phys, None, stmt.where_clause.as_ref(), &mut ctx, &scope)?;
            sub.push_str(&format!(" LIMIT {top_limit}"));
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
            let (ret_sql, ret_cols) = lower_output_clause(out, &cols, &mut ctx)?;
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
    let aliases_start = ctx.table_aliases.len();
    let mut from_sqls = Vec::new();
    let mut scope = Vec::new();
    for tref in &stmt.from {
        let (fs, sc) = lower_table_ref(tref, &mut ctx, &[])?;
        from_sqls.push(fs);
        scope.extend(sc);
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
    if let Some(top) = &stmt.top {
        let sub_from = from_sqls.join(", ");
        let top_limit = lower_dml_top_limit(top, &target_phys, Some(&sub_from), stmt.where_clause.as_ref(), &mut ctx, &scope)?;
        sub.push_str(&format!(" LIMIT {top_limit}"));
    }

    let mut sql = format!("DELETE FROM {target_phys} WHERE rowid IN ({sub})");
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
        let (ret_sql, ret_cols) = lower_output_clause(out, &target_cols, &mut ctx)?;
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
            let (rs, rsc) = lower_table_factor(&j.right, ctx, &scope)?;
            scope.extend(rsc);
            other_froms.push(rs);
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

fn lower_output_clause(
    out: &OutputClause,
    table_cols: &[ColumnCatalogMeta],
    ctx: &mut BindContext<'_>,
) -> Result<(String, Vec<ColumnMeta>), SqlError> {
    let mut ret_parts = Vec::new();
    let mut out_cols = Vec::new();
    let scope: Vec<ScopeColumn> = table_cols
        .iter()
        .flat_map(|c| {
            vec![
                ScopeColumn {
                    qualifier: Some("INSERTED".into()),
                    display_name: c.name.clone(),
                    physical_name: c.name.clone(),
                    sql_type: c.sql_type.clone(),
                    nullable: c.nullable,
                    is_identity: c.is_identity,
                    computed_sql: None,
                },
                ScopeColumn {
                    qualifier: Some("DELETED".into()),
                    display_name: c.name.clone(),
                    physical_name: c.name.clone(),
                    sql_type: c.sql_type.clone(),
                    nullable: c.nullable,
                    is_identity: c.is_identity,
                    computed_sql: None,
                },
            ]
        })
        .collect();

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
                // Strip INSERTED./DELETED. for SQLite RETURNING
                let mut col_scope = Vec::new();
                for sc in &scope {
                    col_scope.push(ScopeColumn {
                        qualifier: sc.qualifier.clone(),
                        display_name: sc.display_name.clone(),
                        physical_name: sc.physical_name.clone(),
                        sql_type: sc.sql_type.clone(),
                        nullable: sc.nullable,
                        is_identity: sc.is_identity,
                        computed_sql: None,
                    });
                }
                // Lower without qualifier prefix for SQLite RETURNING
                let no_qual_scope: Vec<ScopeColumn> = table_cols
                    .iter()
                    .flat_map(|c| {
                        vec![
                            ScopeColumn {
                                qualifier: Some("INSERTED".into()),
                                display_name: c.name.clone(),
                                physical_name: c.name.clone(),
                                sql_type: c.sql_type.clone(),
                                nullable: c.nullable,
                                is_identity: c.is_identity,
                                computed_sql: None,
                            },
                            ScopeColumn {
                                qualifier: Some("DELETED".into()),
                                display_name: c.name.clone(),
                                physical_name: c.name.clone(),
                                sql_type: c.sql_type.clone(),
                                nullable: c.nullable,
                                is_identity: c.is_identity,
                                computed_sql: None,
                            },
                        ]
                    })
                    .collect();

                let be = match expr {
                    Expr::CompoundIdent(parts) if parts.len() == 2 => {
                        let cname = &parts[1];
                        let found = table_cols
                            .iter()
                            .find(|c| c.name.eq_ignore_ascii_case(cname))
                            .ok_or_else(|| SqlError::invalid_column(cname))?;
                        BoundExpr {
                            sql: sqlite_ident(&found.name),
                            sql_type: found.sql_type.clone(),
                            nullable: found.nullable,
                        }
                    }
                    _ => lower_expr(expr, ctx, &no_qual_scope)?,
                };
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
    let batch = pockettsql_parser::parse_batch(sql_text)?;
    let mut found: Vec<(String, SqlType)> = Vec::new();
    let mut declared: Vec<String> = Vec::new();

    for stmt in &batch.statements {
        if let pockettsql_parser::Stmt::Declare(decls) = stmt {
            for d in decls {
                declared.push(d.name.to_ascii_lowercase());
            }
        }
        collect_vars_in_stmt(stmt, &declared, &mut found);
    }
    Ok(found)
}

pub fn infer_param_type_from_expr(_name: &str) -> SqlType {
    SqlType::NVarChar(Some(4000))
}

fn collect_vars_in_stmt(
    stmt: &pockettsql_parser::Stmt,
    declared: &[String],
    out: &mut Vec<(String, SqlType)>,
) {
    use pockettsql_parser::Stmt;
    match stmt {
        Stmt::Select(s) => collect_vars_in_select(s, declared, out),
        Stmt::Insert(i) => match &i.source {
            InsertSource::Values(rows) => {
                for r in rows {
                    for e in r {
                        collect_vars_in_expr(e, declared, out);
                    }
                }
            }
            InsertSource::Select(s) => collect_vars_in_select(s, declared, out),
            InsertSource::Exec(ex) => {
                for a in &ex.args {
                    collect_vars_in_expr(&a.value, declared, out);
                }
            }
            InsertSource::DefaultValues => {}
        },
        Stmt::Update(u) => {
            for (_, e) in &u.assignments {
                collect_vars_in_expr(e, declared, out);
            }
            if let Some(w) = &u.where_clause {
                collect_vars_in_expr(w, declared, out);
            }
        }
        Stmt::Delete(d) => {
            if let Some(w) = &d.where_clause {
                collect_vars_in_expr(w, declared, out);
            }
        }
        Stmt::If {
            condition,
            then_branch,
            else_branch,
        } => {
            collect_vars_in_expr(condition, declared, out);
            collect_vars_in_stmt(then_branch, declared, out);
            if let Some(el) = else_branch {
                collect_vars_in_stmt(el, declared, out);
            }
        }
        Stmt::BeginEnd(stmts) => {
            for s in stmts {
                collect_vars_in_stmt(s, declared, out);
            }
        }
        _ => {}
    }
}

fn collect_vars_in_select(
    sel: &SelectStmt,
    declared: &[String],
    out: &mut Vec<(String, SqlType)>,
) {
    if let SetExpr::Query(q) = &sel.body {
        for item in &q.projection {
            if let SelectItem::Expr { expr, .. } = item {
                collect_vars_in_expr(expr, declared, out);
            }
        }
        if let Some(w) = &q.where_clause {
            collect_vars_in_expr(w, declared, out);
        }
    }
}

fn collect_vars_in_expr(expr: &Expr, declared: &[String], out: &mut Vec<(String, SqlType)>) {
    match expr {
        Expr::Var(v) => {
            let lower = v.to_ascii_lowercase();
            if !declared.contains(&lower)
                && !out.iter().any(|(n, _)| n.eq_ignore_ascii_case(v))
            {
                out.push((format!("@{v}"), SqlType::NVarChar(Some(4000))));
            }
        }
        Expr::Unary { expr, .. } => collect_vars_in_expr(expr, declared, out),
        Expr::BinaryOp { left, right, .. } => {
            collect_vars_in_expr(left, declared, out);
            collect_vars_in_expr(right, declared, out);
        }
        Expr::IsNull { expr, .. } => collect_vars_in_expr(expr, declared, out),
        Expr::IsDistinctFrom { left, right, .. } => {
            collect_vars_in_expr(left, declared, out);
            collect_vars_in_expr(right, declared, out);
        }
        Expr::JsonObject { pairs, .. } => {
            for (k, v) in pairs {
                collect_vars_in_expr(k, declared, out);
                collect_vars_in_expr(v, declared, out);
            }
        }
        Expr::JsonArray { items, .. } => {
            for i in items {
                collect_vars_in_expr(i, declared, out);
            }
        }
        Expr::JsonObjectAgg { key, value, .. } => {
            collect_vars_in_expr(key, declared, out);
            collect_vars_in_expr(value, declared, out);
        }
        Expr::JsonArrayAgg {
            value, order_by, ..
        } => {
            collect_vars_in_expr(value, declared, out);
            for o in order_by {
                collect_vars_in_expr(&o.expr, declared, out);
            }
        }
        Expr::InList { expr, list, .. } => {
            collect_vars_in_expr(expr, declared, out);
            for item in list {
                collect_vars_in_expr(item, declared, out);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_vars_in_expr(expr, declared, out);
            collect_vars_in_expr(low, declared, out);
            collect_vars_in_expr(high, declared, out);
        }
        Expr::Like { expr, pattern, .. } => {
            collect_vars_in_expr(expr, declared, out);
            collect_vars_in_expr(pattern, declared, out);
        }
        Expr::FunctionCall { args, .. } => {
            for a in args {
                if let FunctionArg::Expr(e) = a {
                    collect_vars_in_expr(e, declared, out);
                }
            }
        }
        Expr::Cast { expr, .. } | Expr::Convert { expr, .. } => {
            collect_vars_in_expr(expr, declared, out);
        }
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
    let max_len = match col_type {
        SqlType::Char(n) | SqlType::NChar(n) => Some(*n as i64),
        SqlType::VarChar(Some(n)) | SqlType::NVarChar(Some(n)) => Some(*n as i64),
        _ => None,
    };
    let Some(limit) = max_len else {
        return expr_sql;
    };
    let stbl_idx = ctx.push_param(SqlValue::String(format!("{schema_name}.{table_name}")));
    let col_idx = ctx.push_param(SqlValue::String(col_name.to_string()));
    let compat = ctx.vars.compat_level();
    format!("tsql_check_str_len({expr_sql}, {limit}, tsql_db_name(), ?{stbl_idx}, ?{col_idx}, {compat})")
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
