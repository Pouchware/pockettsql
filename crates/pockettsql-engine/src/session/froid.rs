//! SQL Server 2019+ Froid scalar UDF inlining pre-pass.
//!
//! When a query (`SELECT`, `INSERT`, `UPDATE`, `DELETE`, `MERGE`) invokes an
//! inlineable scalar UDF whose body references a missing object, dropped column,
//! broken view, or missing function, SQL Server emits the compile-time binding
//! error (`208`/`207`/`4121`/`4413`) during the inlining pre-pass before `COLS`
//! (uncatchable by a `TRY` in the same batch), then falls back to normal scalar
//! UDF execution.
use std::collections::HashSet;
use std::sync::Arc;

use pockettsql_binder::SessionVarsView;
use pockettsql_parser::{
    CreateFunctionStmt, Expr, FunctionArg, FunctionKind, InsertSource, InsertStmt, ObjectName,
    QuerySpec, SelectItem, SelectStmt, SetExpr, Stmt, StmtList, TableFactor, TableRef,
};
use pockettsql_types::collation::Name;
use pockettsql_types::{ExecOutput, SqlError, SqlType};

use super::compile_check::assigned_select;
use super::object_names::Kind;
use super::udf_vm::load_parsed_udf;
use super::{Session, hash_str_fnv64};

/// Data types that disqualify a scalar UDF from Froid inlining in SQL Server 2019+.
fn is_disallowed_type(ty: &SqlType) -> bool {
    matches!(
        ty,
        SqlType::SqlVariant
            | SqlType::Xml
            | SqlType::Text
            | SqlType::NText
            | SqlType::Image
            | SqlType::Geometry
            | SqlType::Geography
            | SqlType::HierarchyId
            | SqlType::UserDefined(_)
    )
}

/// Intrinsic non-deterministic/time/session functions that prevent Froid inlining.
const NON_INLINEABLE_INTRINSICS: &[&str] = &[
    "GETDATE",
    "GETUTCDATE",
    "SYSDATETIME",
    "SYSUTCDATETIME",
    "SYSDATETIMEOFFSET",
    "CURRENT_TIMESTAMP",
    "NEWID",
    "NEWSEQUENTIALID",
    "RAND",
    "CRYPT_GEN_RANDOM",
    "TEXTPTR",
];

const NON_INLINEABLE_SYSVARS: &[&str] = &["@@ERROR", "@@ROWCOUNT", "@@IDENTITY", "@@TRANCOUNT"];

/// Check whether a scalar UDF meets SQL Server 2019+/2022 Froid inlineability rules.
pub(super) fn is_scalar_udf_inlineable(cf: &CreateFunctionStmt) -> bool {
    if cf.execute_as.is_some() {
        return false;
    }
    let FunctionKind::Scalar { return_type, body } = &cf.kind else {
        return false;
    };
    if is_disallowed_type(return_type) {
        return false;
    }
    if cf
        .params
        .iter()
        .any(|p| p.table_type.is_some() || p.is_cursor || is_disallowed_type(&p.sql_type))
    {
        return false;
    }
    // Froid requires exactly one RETURN statement in the entire function body,
    // positioned as the final top-level statement (not inside IF/ELSE).
    if count_returns(body) != 1 || !ends_with_top_level_return(body) {
        return false;
    }
    stmt_list_inlineable(body)
}

fn count_returns(stmts: &StmtList) -> usize {
    let mut count = 0;
    for stmt in stmts.iter() {
        match stmt {
            Stmt::Return(_) => count += 1,
            Stmt::BeginEnd(inner) | Stmt::While { body: inner, .. } => {
                count += count_returns(inner);
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                count += count_returns(then_branch);
                if let Some(el) = else_branch {
                    count += count_returns(el);
                }
            }
            Stmt::TryCatch {
                try_body,
                catch_body,
            } => {
                count += count_returns(try_body) + count_returns(catch_body);
            }
            _ => {}
        }
    }
    count
}

fn ends_with_top_level_return(stmts: &StmtList) -> bool {
    match stmts.iter().rev().find(|s| !matches!(s, Stmt::NoOp)) {
        Some(Stmt::Return(_)) => true,
        Some(Stmt::BeginEnd(inner)) => ends_with_top_level_return(inner),
        _ => false,
    }
}

fn stmt_list_inlineable(stmts: &StmtList) -> bool {
    stmts.iter().all(stmt_inlineable)
}

fn stmt_inlineable(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::NoOp => true,
        Stmt::Declare(vars) => vars.iter().all(|v| {
            v.table_type.is_none()
                && !is_disallowed_type(&v.sql_type)
                && v.init.as_ref().is_none_or(expr_inlineable)
        }),
        Stmt::SetVar { value, .. } => expr_inlineable(value),
        Stmt::SelectAssign(sa) => {
            if !sa.ctes.is_empty() {
                return false;
            }
            if !sa.order_by.is_empty() && sa.top.is_none() && sa.offset.is_none() {
                return false;
            }
            sa.assignments.iter().all(|(_, e)| expr_inlineable(e))
                && sa.from.iter().all(table_ref_inlineable)
                && sa.where_clause.as_ref().is_none_or(expr_inlineable)
                && sa.group_by.iter().all(expr_inlineable)
                && sa.having.as_ref().is_none_or(expr_inlineable)
                && sa.order_by.iter().all(|o| expr_inlineable(&o.expr))
        }
        Stmt::If {
            condition,
            then_branch,
            else_branch,
        } => {
            expr_inlineable(condition)
                && stmt_list_inlineable(then_branch)
                && else_branch.as_ref().is_none_or(stmt_list_inlineable)
        }
        Stmt::BeginEnd(inner) => stmt_list_inlineable(inner),
        Stmt::Return(expr) => expr.as_ref().is_none_or(expr_inlineable),
        // WHILE, table variables, cursors, EXEC, TRY/CATCH, THROW, RAISERROR,
        // GOTO, DML, DDL, etc. disqualify scalar UDF inlining.
        _ => false,
    }
}

fn table_ref_inlineable(tr: &TableRef) -> bool {
    table_factor_inlineable(&tr.factor)
        && tr.joins.iter().all(|j| {
            table_factor_inlineable(&j.right) && j.on.as_ref().is_none_or(expr_inlineable)
        })
}

fn table_factor_inlineable(factor: &TableFactor) -> bool {
    match factor {
        TableFactor::Table { name, .. } => !name.table_name().starts_with(['#', '@']),
        TableFactor::Derived { query, .. } => select_inlineable(query),
        TableFactor::Nested(inner) => table_ref_inlineable(inner),
        TableFactor::TableFunction { args, .. } => args.iter().all(expr_inlineable),
        TableFactor::Values { rows, .. } => rows.iter().all(|r| r.iter().all(expr_inlineable)),
        _ => false,
    }
}

fn select_inlineable(sel: &SelectStmt) -> bool {
    if !sel.ctes.is_empty() {
        return false;
    }
    set_expr_inlineable(&sel.body) && sel.order_by.iter().all(|o| expr_inlineable(&o.expr))
}

fn set_expr_inlineable(body: &SetExpr) -> bool {
    match body {
        SetExpr::Query(q) => query_spec_inlineable(q),
        SetExpr::SetOp { left, right, .. } => {
            set_expr_inlineable(left) && set_expr_inlineable(right)
        }
        SetExpr::Parenthesized(inner) => select_inlineable(inner),
    }
}

fn query_spec_inlineable(q: &QuerySpec) -> bool {
    q.projection.iter().all(|item| match item {
        SelectItem::Expr { expr, .. } => expr_inlineable(expr),
        SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => true,
    }) && q.from.iter().all(table_ref_inlineable)
        && q.where_clause.as_ref().is_none_or(expr_inlineable)
        && q.group_by.iter().all(expr_inlineable)
        && q.having.as_ref().is_none_or(expr_inlineable)
}

fn expr_inlineable(expr: &Expr) -> bool {
    match expr {
        Expr::SysVar(name) => !NON_INLINEABLE_SYSVARS
            .iter()
            .any(|v| name.eq_ignore_ascii_case(v)),
        Expr::FunctionCall {
            name,
            args,
            within_group,
            over,
            ..
        } => {
            if name.parts.len() == 1
                && NON_INLINEABLE_INTRINSICS
                    .iter()
                    .any(|f| name.table_name().eq_ignore_ascii_case(f))
            {
                return false;
            }
            args.iter().all(|a| match a {
                FunctionArg::Expr(e) => expr_inlineable(e),
                FunctionArg::Star => true,
            }) && within_group
                .as_ref()
                .is_none_or(|g| g.iter().all(|o| expr_inlineable(&o.expr)))
                && over.as_ref().is_none_or(|w| {
                    w.partition_by.iter().all(expr_inlineable)
                        && w.order_by.iter().all(|o| expr_inlineable(&o.expr))
                })
        }
        Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => select_inlineable(sub),
        Expr::InSubquery { expr, subquery, .. } => {
            expr_inlineable(expr) && select_inlineable(subquery)
        }
        Expr::QuantifiedCompare { left, subquery, .. } => {
            expr_inlineable(left) && select_inlineable(subquery)
        }
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            expr_inlineable(left) && expr_inlineable(right)
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Collate { expr, .. }
        | Expr::Cast { expr, .. } => expr_inlineable(expr),
        Expr::Convert { expr, style, .. } => {
            expr_inlineable(expr) && style.as_ref().is_none_or(|s| expr_inlineable(s))
        }
        Expr::AtTimeZone { expr, tz } => expr_inlineable(expr) && expr_inlineable(tz),
        Expr::Between {
            expr, low, high, ..
        } => expr_inlineable(expr) && expr_inlineable(low) && expr_inlineable(high),
        Expr::InList { expr, list, .. } => {
            expr_inlineable(expr) && list.iter().all(expr_inlineable)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_inlineable(expr)
                && expr_inlineable(pattern)
                && escape.as_ref().is_none_or(|e| expr_inlineable(e))
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand.as_ref().is_none_or(|e| expr_inlineable(e))
                && when_clauses
                    .iter()
                    .all(|(w, t)| expr_inlineable(w) && expr_inlineable(t))
                && else_clause.as_ref().is_none_or(|e| expr_inlineable(e))
        }
        Expr::MethodCall { target, args, .. } => {
            expr_inlineable(target) && args.iter().all(expr_inlineable)
        }
        Expr::StaticMethodCall { args, .. } => args.iter().all(expr_inlineable),
        Expr::JsonObject { pairs, .. } => pairs
            .iter()
            .all(|(k, v)| expr_inlineable(k) && expr_inlineable(v)),
        Expr::JsonArray { items, .. } => items.iter().all(expr_inlineable),
        Expr::JsonObjectAgg { key, value, .. } => expr_inlineable(key) && expr_inlineable(value),
        Expr::JsonArrayAgg {
            value, order_by, ..
        } => expr_inlineable(value) && order_by.iter().all(|o| expr_inlineable(&o.expr)),
        Expr::NextValueFor { .. } => false,
        _ => true,
    }
}

/// Fast zero-allocation check: does `stmt` (or any nested control-flow block)
/// contain a query statement that might invoke a schema-qualified scalar UDF?
fn stmt_list_may_have_udf_query(stmts: &StmtList) -> bool {
    stmts.iter().any(stmt_may_have_udf_query)
}

fn stmt_may_have_udf_query(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Select(_)
        | Stmt::SelectAssign(_)
        | Stmt::Update(_)
        | Stmt::Delete(_)
        | Stmt::Merge(_) => true,
        Stmt::Insert(InsertStmt { source, .. }) => !matches!(source, InsertSource::Exec(_)),
        Stmt::BeginEnd(inner) | Stmt::While { body: inner, .. } => {
            stmt_list_may_have_udf_query(inner)
        }
        Stmt::If {
            then_branch,
            else_branch,
            ..
        } => {
            stmt_list_may_have_udf_query(then_branch)
                || else_branch
                    .as_ref()
                    .is_some_and(stmt_list_may_have_udf_query)
        }
        Stmt::TryCatch {
            try_body,
            catch_body,
        } => stmt_list_may_have_udf_query(try_body) || stmt_list_may_have_udf_query(catch_body),
        _ => false,
    }
}

/// Whether `stmt` changes database context or schema objects in ways that could
/// invalidate static pre-pass assumptions for subsequent statements in the batch.
fn stops_froid_scan(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::UseDatabase { .. }
            | Stmt::CreateTable(_)
            | Stmt::AlterTable(_)
            | Stmt::DropTable { .. }
            | Stmt::CreateView(_)
            | Stmt::DropView { .. }
            | Stmt::CreateFunction(_)
            | Stmt::DropFunction { .. }
            | Stmt::CreateSynonym { .. }
            | Stmt::DropSynonym { .. }
    )
}

impl Session {
    /// Run the SQL Server 2019+ Froid scalar UDF inlining pre-pass for a batch
    /// or procedure body. Returns `Ok(true)` if at least one pre-pass error was
    /// emitted to `outputs`, `Ok(false)` if none were emitted, or `Err(e)` when
    /// a direct base-table column error (`207`) inside an active outer `TRY`
    /// must abort nested scope compilation before `COLS`.
    pub(super) fn run_froid_prepass(
        &self,
        stmts: &StmtList,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<bool, SqlError> {
        if self.parseonly
            || self.fmtonly
            || self.noexec
            || self.cold().skips_functions
            || self.cold().function_depth > 0
            || self.cold().trigger_depth > 0
            || self.archiving_suppressed && self.replication_suppressed
        {
            return Ok(false);
        }
        if !stmt_list_may_have_udf_query(stmts) {
            return Ok(false);
        }
        if self.compat_level() < 150 {
            return Ok(false);
        }
        if self
            .instance
            .database_options
            .get(&self.current_db_cached, "scoped.TSQL_SCALAR_UDF_INLINING")
            .as_deref()
            == Some("0")
        {
            return Ok(false);
        }
        let mut emitted = false;
        let _ = self.froid_scan_stmts(stmts, outputs, &mut emitted)?;
        Ok(emitted)
    }

    fn froid_scan_stmts(
        &self,
        stmts: &StmtList,
        outputs: &mut Vec<ExecOutput>,
        emitted: &mut bool,
    ) -> Result<bool, SqlError> {
        for stmt in stmts.iter() {
            if stops_froid_scan(stmt) {
                return Ok(false);
            }
            match stmt {
                Stmt::BeginEnd(inner) | Stmt::While { body: inner, .. } => {
                    if !self.froid_scan_stmts(inner, outputs, emitted)? {
                        return Ok(false);
                    }
                }
                Stmt::If {
                    then_branch,
                    else_branch,
                    ..
                } => {
                    if !self.froid_scan_stmts(then_branch, outputs, emitted)? {
                        return Ok(false);
                    }
                    if let Some(el) = else_branch
                        && !self.froid_scan_stmts(el, outputs, emitted)?
                    {
                        return Ok(false);
                    }
                }
                Stmt::TryCatch {
                    try_body,
                    catch_body,
                } => {
                    if !self.froid_scan_stmts(try_body, outputs, emitted)? {
                        return Ok(false);
                    }
                    if !self.froid_scan_stmts(catch_body, outputs, emitted)? {
                        return Ok(false);
                    }
                }
                Stmt::Select(_)
                | Stmt::SelectAssign(_)
                | Stmt::Update(_)
                | Stmt::Delete(_)
                | Stmt::Merge(_) => {
                    self.froid_check_query_stmt(stmt, outputs, emitted)?;
                }
                Stmt::Insert(InsertStmt { source, .. })
                    if !matches!(source, InsertSource::Exec(_)) =>
                {
                    self.froid_check_query_stmt(stmt, outputs, emitted)?;
                }
                _ => {}
            }
        }
        Ok(true)
    }

    fn froid_table_exists(&self, name: &ObjectName) -> bool {
        let table = name.table_name();
        if table.starts_with('@') {
            return true;
        }
        if table.starts_with('#') {
            if table.starts_with("##")
                && self.public_global(table).is_ok_and(|found| found.is_some())
            {
                return true;
            }
            return self.find_temp_table(table).is_some();
        }
        if name
            .db_name()
            .is_some_and(|db| !db.is_empty() && !db.same_name(&self.current_db_cached))
        {
            return false;
        }
        matches!(
            self.object_kind(name),
            Ok(Some(Kind::Table | Kind::View | Kind::Synonym))
        )
    }

    fn froid_check_query_stmt(
        &self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
        emitted: &mut bool,
    ) -> Result<(), SqlError> {
        let reads = stmt.reads();
        if !reads.calls.iter().any(|(_, in_from)| !*in_from) {
            return Ok(());
        }
        // Only run Froid inlining when the outer query's own tables exist;
        // otherwise outer binding reports error 208 before UDF inlining runs.
        if !reads
            .scopes
            .iter()
            .flat_map(|s| &s.tables)
            .all(|t| self.froid_table_exists(t.name))
        {
            return Ok(());
        }
        for (call_name, in_from) in reads.calls {
            if in_from {
                continue;
            }
            if call_name
                .db_name()
                .is_some_and(|db| !db.is_empty() && !db.same_name(&self.current_db_cached))
            {
                continue;
            }
            let schema = call_name.schema_name().unwrap_or("dbo");
            let fn_name = call_name.table_name();
            let Ok((oid, mod_schema, parsed)) =
                load_parsed_udf(&self.conn, &self.shared.parse_cache, schema, fn_name, "FN")
            else {
                continue;
            };
            let Some(Stmt::CreateFunction(cf)) =
                parsed.batches.first().and_then(|b| b.statements.first())
            else {
                continue;
            };
            if !is_scalar_udf_inlineable(cf) {
                continue;
            }
            if self.is_froid_cached_non_inlineable(oid) {
                continue;
            }
            let mut visited = HashSet::new();
            visited.insert(oid);
            if let Err((err, from_nested_udf)) =
                self.froid_bind_udf_body(&mod_schema, cf, &mut visited)
            {
                if from_nested_udf {
                    self.mark_froid_non_inlineable(oid);
                }
                if err.number == 207 && err.trailing_info.is_none() {
                    if self.cold().try_depth > 0 {
                        return Err(err);
                    }
                    outputs.push(ExecOutput::Error(err.clone()));
                    outputs.push(ExecOutput::Error(err));
                    *emitted = true;
                } else if err.number == 207 {
                    // Broken view inside UDF (207 + 4413): emitted twice outside TRY,
                    // falls back to runtime when nested inside an active TRY.
                    if self.cold().try_depth == 0 {
                        outputs.push(ExecOutput::Error(err.clone()));
                        outputs.push(ExecOutput::Error(err));
                        *emitted = true;
                    }
                } else if matches!(err.number, 208 | 4121) && self.cold().try_depth == 0 {
                    outputs.push(ExecOutput::Error(err));
                    *emitted = true;
                }
            }
        }
        Ok(())
    }

    fn is_froid_cached_non_inlineable(&self, oid: i64) -> bool {
        let epoch = self.shared.parse_cache.epoch();
        let db_hash = hash_str_fnv64(&self.current_db_lower);
        let cache = self.shared.froid_non_inlineable.read();
        cache.0 == epoch && cache.1.contains(&(db_hash, oid))
    }

    fn mark_froid_non_inlineable(&self, oid: i64) {
        let epoch = self.shared.parse_cache.epoch();
        let db_hash = hash_str_fnv64(&self.current_db_lower);
        let mut cache = self.shared.froid_non_inlineable.write();
        if cache.0 != epoch || cache.1.len() >= 4096 {
            cache.0 = epoch;
            cache.1.clear();
        }
        cache.1.insert((db_hash, oid));
    }

    /// Bind all statements/expressions in an inlineable scalar UDF body to
    /// surface compile-time missing object (`208`), column (`207`), broken view
    /// (`207`+`4413`), or missing function (`4121`) errors.
    /// Returns `Err((error, from_nested_udf))`.
    fn froid_bind_udf_body(
        &self,
        mod_schema: &str,
        cf: &CreateFunctionStmt,
        visited: &mut HashSet<i64>,
    ) -> Result<(), (SqlError, bool)> {
        let FunctionKind::Scalar { body, .. } = &cf.kind else {
            return Ok(());
        };
        let proc_name: Arc<str> = cf.name.table_name().into();
        self.with_froid_scope(&cf.params, mod_schema, || {
            self.froid_bind_stmt_list(body, mod_schema, &proc_name, visited)
        })
    }

    fn froid_bind_stmt_list(
        &self,
        stmts: &StmtList,
        mod_schema: &str,
        proc_name: &Arc<str>,
        visited: &mut HashSet<i64>,
    ) -> Result<(), (SqlError, bool)> {
        for (i, stmt) in stmts.iter().enumerate() {
            let line = stmts.line(i).unwrap_or(1);
            let locate = |mut err: SqlError| {
                err.locate(line, Some(proc_name));
                err
            };
            let own = (!mod_schema.eq_ignore_ascii_case("dbo"))
                .then(|| {
                    pockettsql_binder::binder::module_statement(
                        stmt,
                        Some(mod_schema),
                        &self.conn,
                        self,
                    )
                })
                .flatten();
            let stmt = own.as_ref().unwrap_or(stmt);
            match stmt {
                Stmt::NoOp => {}
                Stmt::BeginEnd(inner) => {
                    self.froid_bind_stmt_list(inner, mod_schema, proc_name, visited)?;
                }
                Stmt::If {
                    condition,
                    then_branch,
                    else_branch,
                } => {
                    if let Err(err) = self.bind_scalar_expression(condition)
                        && is_froid_bind_error(&err)
                    {
                        return Err((locate(err), false));
                    }
                    self.froid_check_nested_calls_in_stmt(stmt, visited)?;
                    self.froid_bind_stmt_list(then_branch, mod_schema, proc_name, visited)?;
                    if let Some(el) = else_branch {
                        self.froid_bind_stmt_list(el, mod_schema, proc_name, visited)?;
                    }
                }
                Stmt::Declare(vars) => {
                    for v in vars {
                        if let Some(init) = &v.init
                            && let Err(err) = self.bind_scalar_expression(init)
                            && is_froid_bind_error(&err)
                        {
                            return Err((locate(err), false));
                        }
                        self.froid_register_var(&v.name, &v.sql_type);
                    }
                    self.froid_check_nested_calls_in_stmt(stmt, visited)?;
                }
                Stmt::SetVar { value, .. } => {
                    if let Err(err) = self.bind_scalar_expression(value)
                        && is_froid_bind_error(&err)
                    {
                        return Err((locate(err), false));
                    }
                    self.froid_check_nested_calls_in_stmt(stmt, visited)?;
                }
                Stmt::SelectAssign(sa) => {
                    let query = assigned_select(sa);
                    if let Err(err) = self.bind_query_for_froid(&query)
                        && is_froid_bind_error(&err)
                    {
                        return Err((locate(err), false));
                    }
                    self.froid_check_nested_calls_in_stmt(stmt, visited)?;
                }
                Stmt::Return(Some(expr)) => {
                    if let Err(err) = self.bind_scalar_expression(expr)
                        && is_froid_bind_error(&err)
                    {
                        return Err((locate(err), false));
                    }
                    self.froid_check_nested_calls_in_stmt(stmt, visited)?;
                }
                Stmt::Return(None) => {}
                _ => {}
            }
        }
        Ok(())
    }

    fn froid_check_nested_calls_in_stmt(
        &self,
        stmt: &Stmt,
        visited: &mut HashSet<i64>,
    ) -> Result<(), (SqlError, bool)> {
        let reads = stmt.reads();
        for (call_name, in_from) in reads.calls {
            if in_from {
                continue;
            }
            if call_name
                .db_name()
                .is_some_and(|db| !db.is_empty() && !db.same_name(&self.current_db_cached))
            {
                continue;
            }
            let schema = call_name.schema_name().unwrap_or("dbo");
            let fn_name = call_name.table_name();
            let Ok((oid, child_schema, parsed)) =
                load_parsed_udf(&self.conn, &self.shared.parse_cache, schema, fn_name, "FN")
            else {
                continue;
            };
            if !visited.insert(oid) {
                continue;
            }
            let Some(Stmt::CreateFunction(child_cf)) =
                parsed.batches.first().and_then(|b| b.statements.first())
            else {
                continue;
            };
            if !is_scalar_udf_inlineable(child_cf) {
                continue;
            }
            let res = self.froid_bind_udf_body(&child_schema, child_cf, visited);
            visited.remove(&oid);
            if let Err((err, _)) = res {
                return Err((err, true));
            }
        }
        Ok(())
    }
}

fn is_froid_bind_error(err: &SqlError) -> bool {
    matches!(err.number, 207 | 208 | 4121 | 4413)
}
