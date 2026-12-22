use super::*;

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
            for s in then_branch {
                collect_vars_in_stmt(s, conn, declared, out);
            }
            if let Some(el) = else_branch {
                for s in el {
                    collect_vars_in_stmt(s, conn, declared, out);
                }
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

