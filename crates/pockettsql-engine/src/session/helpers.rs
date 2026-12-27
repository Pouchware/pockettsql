use pockettsql_parser::{CreateFunctionStmt, OutputClause, StmtList};
use pockettsql_types::collation::Name;
use super::*;

pub(super) fn fn_dml_target_is_table_var(target: &ObjectName, from: &[TableRef]) -> bool {
    if target.parts.len() == 1 && target.table_name().starts_with('@') {
        return true;
    }
    if target.parts.len() == 1 {
        let want = target.table_name();
        for tr in from {
            for f in tr.relations() {
                if let TableFactor::Table { name, alias, .. } = f
                    && alias
                        .as_deref()
                        .is_some_and(|a| a.same_name(want))
                {
                    return name.parts.len() == 1 && name.table_name().starts_with('@');
                }
            }
        }
    }
    false
}

/// The statement of the list that has the label. GOTO can enter a block, but
/// not TRY or CATCH.
pub(super) fn label_place(stmts: &[Stmt], label: &str) -> Option<usize> {
    stmts.iter().position(|stmt| matches!(stmt, Stmt::Label(name) if name.same_name(label)))
        .or_else(|| stmts.iter().position(|stmt| match stmt {
            Stmt::BeginEnd(body) | Stmt::While { body, .. } => label_place(body, label).is_some(),
            Stmt::If { then_branch, else_branch, .. } => label_place(then_branch, label).is_some()
                || else_branch.as_ref().is_some_and(|list| label_place(list, label).is_some()),
            _ => false,
        }))
}

pub(super) fn validate_function_stmt(stmt: &Stmt) -> Result<(), SqlError> {
    let refused = |op: &str, state: u8| {
        SqlError::new(443, 16, state, format!("Invalid use of a side-effecting operator '{op}' within a function."))
    };
    let err_443 = |op: &str| refused(op, 15);
    // Rows for the client or for another table leave the function as well.
    let leaves = |output: &Option<OutputClause>| output.as_ref().is_some_and(|output| !output.client.is_empty()
        || output.into_table.as_ref().is_none_or(|(table, _)| !table.table_name().starts_with('@')));
    match stmt {
        Stmt::Insert(ins) => {
            if matches!(ins.source, pockettsql_parser::InsertSource::Exec(_)) {
                return Err(refused("INSERT EXEC", 14));
            }
            if !(ins.table.parts.len() == 1 && ins.table.table_name().starts_with('@')) || leaves(&ins.output) {
                return Err(err_443("INSERT"));
            }
        }
        Stmt::Update(upd) => {
            if !fn_dml_target_is_table_var(&upd.target, &upd.from) || leaves(&upd.output) {
                return Err(err_443("UPDATE"));
            }
        }
        Stmt::Delete(del) => {
            if !fn_dml_target_is_table_var(&del.target, &del.from) || leaves(&del.output) {
                return Err(err_443("DELETE"));
            }
        }
        Stmt::Merge(_) => return Err(err_443("MERGE")),
        Stmt::BeginTran { .. } => return Err(err_443("BEGIN TRANSACTION")),
        Stmt::CommitTran { .. } => return Err(err_443("COMMIT TRANSACTION")),
        Stmt::RollbackTran { .. } => return Err(err_443("ROLLBACK TRANSACTION")),
        Stmt::TruncateTable { .. } => return Err(err_443("TRUNCATE TABLE")),
        Stmt::CreateIndex(_) => return Err(refused("CREATE INDEX", 14)),
        Stmt::DropTable { .. } | Stmt::DropView { .. } => return Err(refused("DROP OBJECT", 14)),
        Stmt::If {
            then_branch,
            else_branch,
            ..
        } => {
            validate_function_body(then_branch)?;
            if let Some(el) = else_branch {
                validate_function_body(el)?;
            }
        }
        Stmt::While { body, .. } => validate_function_body(body)?,
        Stmt::BeginEnd(stmts) => validate_function_body(stmts)?,
        Stmt::TryCatch {
            try_body,
            catch_body,
        } => {
            validate_function_body(try_body)?;
            validate_function_body(catch_body)?;
        }
        _ => {}
    }
    Ok(())
}

/// The rules for the end and the result of a function.
pub(super) fn validate_function_result(function: &CreateFunctionStmt) -> Result<(), SqlError> {
    fn returns(body: &StmtList) -> bool {
        match body.last() {
            Some(Stmt::Return(_)) => true,
            Some(Stmt::BeginEnd(body)) => returns(body),
            _ => false,
        }
    }
    let body = match &function.kind {
        FunctionKind::Scalar { return_type, .. } if matches!(return_type, SqlType::Text | SqlType::NText | SqlType::Image) => {
            return Err(SqlError::new(2733, 16, 1, format!(
                "The {} data type is invalid for return values.", return_type.to_string().to_lowercase())));
        }
        FunctionKind::Scalar { body, .. } | FunctionKind::MultiStatementTable { body, .. } => body,
        FunctionKind::InlineTable { .. } => return Ok(()),
    };
    if returns(body) {
        return Ok(());
    }
    Err(SqlError::new(455, 16, 2, "The last statement included within a function must be a return statement."))
}

pub(super) fn validate_function_body(stmts: &[Stmt]) -> Result<(), SqlError> {
    let mut errors = stmts.iter().filter_map(|s| validate_function_stmt(s).err());
    match errors.next() {
        Some(first) => Err(errors.fold(first, SqlError::followed_by)),
        None => Ok(()),
    }
}

pub(super) fn build_columns_updated_entry(
    meta: &TableMeta,
    updated_col_names: &[String],
) -> (Vec<u8>, Vec<String>) {
    let nbytes = meta.columns.len().div_ceil(8).max(1);
    let mut mask = vec![0u8; nbytes];
    let mut names = Vec::with_capacity(updated_col_names.len());
    for uc in updated_col_names {
        let lower = uc.name_key();
        if !names.contains(&lower) {
            names.push(lower);
        }
        if let Some(pos) = meta
            .columns
            .iter()
            .position(|c| c.name.same_name(uc))
        {
            mask[pos / 8] |= 1u8 << (pos % 8);
        }
    }
    (mask, names)
}

pub(super) fn resolve_alias_obj_on_conn(
    conn: &Connection,
    obj: &ObjectName,
) -> Result<Option<SqlType>, SqlError> {
    let schema = obj.schema_name().unwrap_or("dbo");
    let tname = obj.table_name();
    if let Some(meta) = find_alias_type(conn, schema, tname)? {
        return Ok(Some(meta.base_type));
    }
    if obj.schema_name().is_none()
        && !schema.eq_ignore_ascii_case("dbo")
        && let Some(meta) = find_alias_type(conn, "dbo", tname)?
    {
        return Ok(Some(meta.base_type));
    }
    Ok(None)
}

/// The number of an alias type or a table type of a parameter.
fn parameter_type(conn: &Connection, name: &ObjectName) -> Option<i32> {
    let schema = name.schema_name().unwrap_or("dbo");
    let alias = pockettsql_catalog::schema::find_alias_type(conn, schema, name.table_name()).ok()?.map(|ty| ty.user_type_id);
    let id = match alias {
        Some(id) => id,
        None => pockettsql_catalog::schema::find_table_type(conn, schema, name.table_name()).ok()??.0,
    };
    i32::try_from(id).ok()
}

pub(super) fn params_to_catalog_meta(
    conn: &Connection,
    params: &[ProcParam],
    scalar_return_type: Option<&SqlType>,
) -> Vec<ParamCatalogMeta> {
    let mut out = Vec::with_capacity(params.len() + usize::from(scalar_return_type.is_some()));
    if let Some(ret_ty) = scalar_return_type {
        let eff_ty = resolve_sql_type_alias(conn, ret_ty)
            .map(|(t, _)| t)
            .unwrap_or_else(|_| ret_ty.clone());
        let (prec, scale) = eff_ty.catalog_precision_scale();
        out.push(ParamCatalogMeta {
            parameter_id: 0,
            name: String::new(),
            system_type_id: eff_ty.system_type_id() as i32,
            user_type: pockettsql_catalog::schema::user_type(conn, ret_ty).ok().flatten(),
            max_length: eff_ty.max_length_bytes(),
            precision: prec,
            scale,
            is_output: true,
            is_readonly: false,
            has_default_value: false,
        });
    }
    for (idx, p) in params.iter().enumerate() {
        let (sys_id, max_len, prec, scale) = if let Some(tt_obj) = &p.table_type {
            if let Ok(Some(alias_ty)) = resolve_alias_obj_on_conn(conn, tt_obj) {
                let (pr, sc) = alias_ty.catalog_precision_scale();
                (
                    alias_ty.system_type_id() as i32,
                    alias_ty.max_length_bytes(),
                    pr,
                    sc,
                )
            } else {
                (243, -1, 0, 0)
            }
        } else {
            let eff_ty = resolve_sql_type_alias(conn, &p.sql_type)
                .map(|(t, _)| t)
                .unwrap_or_else(|_| p.sql_type.clone());
            let (pr, sc) = eff_ty.catalog_precision_scale();
            (
                eff_ty.system_type_id() as i32,
                eff_ty.max_length_bytes(),
                pr,
                sc,
            )
        };
        out.push(ParamCatalogMeta {
            parameter_id: (idx + 1) as i32,
            name: format!("@{}", p.name.trim_start_matches('@')),
            system_type_id: sys_id,
            user_type: match &p.table_type {
                Some(name) => parameter_type(conn, name),
                None => pockettsql_catalog::schema::user_type(conn, &p.sql_type).ok().flatten(),
            },
            max_length: max_len,
            precision: prec,
            scale,
            is_output: p.is_output,
            is_readonly: p.is_readonly,
            has_default_value: p.default.is_some(),
        });
    }
    out
}

pub(super) fn parse_waitfor_delay_ms(s: &str) -> u64 {
    let t = s.trim();
    let parts: Vec<&str> = t.split(':').collect();
    if parts.len() == 3 {
        let h: f64 = parts[0].parse().unwrap_or(0.0);
        let m: f64 = parts[1].parse().unwrap_or(0.0);
        let sec: f64 = parts[2].parse().unwrap_or(0.0);
        return ((h * 3600.0 + m * 60.0 + sec) * 1000.0).max(0.0) as u64;
    }
    t.parse::<u64>().unwrap_or(0)
}

pub(super) fn compute_waitfor_time_ms(s: &str) -> Result<u64, SqlError> {
    let trimmed = s.trim();
    let time_part = trimmed.split_whitespace().last().unwrap_or(trimmed);
    let parts: Vec<&str> = time_part.split(':').collect();
    let (h, m, sec, ms) = match parts.len() {
        2 => (
            parts[0].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
            parts[1].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
            0u32,
            0u32,
        ),
        3 => {
            let sec_ms = parts[2]
                .parse::<f64>()
                .map_err(|_| SqlError::conversion_failed(s, "time"))?;
            (
                parts[0].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
                parts[1].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
                sec_ms.trunc() as u32,
                ((sec_ms - sec_ms.trunc()) * 1000.0).round() as u32,
            )
        }
        4 => (
            parts[0].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
            parts[1].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
            parts[2].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
            parts[3].parse::<u32>().map_err(|_| SqlError::conversion_failed(s, "time"))?,
        ),
        _ => return Err(SqlError::conversion_failed(s, "time")),
    };
    let target = chrono::NaiveTime::from_hms_milli_opt(h, m, sec.min(59), ms.min(999))
        .ok_or_else(|| SqlError::conversion_failed(s, "time"))?;
    let now = chrono::Utc::now().time();
    let delta = target.signed_duration_since(now).num_milliseconds();
    if delta >= 0 {
        Ok(delta as u64)
    } else if delta >= -1000 {
        Ok(0)
    } else {
        Ok((86_400_000 + delta) as u64)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_target_select(
    target: &ObjectName,
    alias: Option<&str>,
    from: &[pockettsql_parser::TableRef],
    ctes: &[pockettsql_parser::Cte],
    where_clause: &Option<Expr>,
    top: Option<&pockettsql_parser::TopClause>,
    cols: &[ColumnCatalogMeta],
    assignments: Option<&[(String, Expr)]>,
) -> Result<SelectStmt, SqlError> {
    let (eff_from, name) = pockettsql_binder::binder::from_with_target(target, alias, from)?;
    let projection: Vec<SelectItem> = cols
        .iter()
        .map(|c| {
            let expr = assignments
                .and_then(|asgs| {
                    asgs.iter()
                        .find(|(n, _)| n.same_name(&c.name))
                        .map(|(_, e)| e.clone())
                })
                .unwrap_or_else(|| Expr::CompoundIdent(vec![name.clone(), c.name.clone()]));
            SelectItem::Expr {
                expr,
                alias: Some(c.name.clone()),
            }
        })
        .collect();
    Ok(SelectStmt {
        ctes: ctes.to_vec(),
        xml_namespaces: Vec::new(),
        body: SetExpr::Query(QuerySpec {
            distinct: false,
            top: top.cloned(),
            projection,
            into: None,
            from: eff_from,
            where_clause: where_clause.clone(),
            group_by: Vec::new(),
            group_by_sets: None,
            group_all: false,
            having: None,
            window_defs: Vec::new(),
        }),
        order_by: Vec::new(),
        offset: None,
        fetch: None,
        for_json: None,
        for_xml: None,
        max_recursion: None,
        query_hints: Default::default(),
    })
}

pub(crate) fn render_tsql_literal(val: &SqlValue) -> String {
    match val {
        SqlValue::Null => "NULL".into(),
        SqlValue::Bit(b) => if *b { "1" } else { "0" }.into(),
        SqlValue::TinyInt(v) => v.to_string(),
        SqlValue::SmallInt(v) => v.to_string(),
        SqlValue::Int(v) => v.to_string(),
        SqlValue::BigInt(v) => v.to_string(),
        SqlValue::Real(f) => {
            if f.is_finite() {
                // Every f32 is exact as f64, so parsing cannot round twice.
                format!("{:e}", f64::from(*f))
            } else {
                "NULL".into()
            }
        }
        // Positional notation turns 1e300 into an invalid exact numeric.
        SqlValue::Float(f) => {
            if f.is_finite() {
                format!("{f:e}")
            } else {
                "NULL".into()
            }
        }
        SqlValue::Decimal(d) => d.to_string(),
        SqlValue::String(s) => format!("N'{}'", s.replace('\'', "''")),
        SqlValue::Binary(b) => {
            if b.is_empty() {
                "0x".into()
            } else {
                let mut out = String::with_capacity(2 + b.len() * 2);
                out.push_str("0x");
                for byte in b {
                    use std::fmt::Write;
                    let _ = write!(&mut out, "{byte:02X}");
                }
                out
            }
        }
        SqlValue::Guid(g) => format!("'{}'", pockettsql_types::format_guid_upper(g)),
        SqlValue::Date(d) => format!("'{}'", d.format("%Y-%m-%d")),
        SqlValue::DateTime2(dt) => format!("'{}'", pockettsql_types::temporal::format_timestamp(*dt)),
        SqlValue::DateTimeOffset { dt, offset_minutes } => {
            let sign = if *offset_minutes < 0 { '-' } else { '+' };
            let abs = offset_minutes.abs();
            format!(
                "'{} {}{:02}:{:02}'",
                pockettsql_types::temporal::format_timestamp(*dt),
                sign,
                abs / 60,
                abs % 60
            )
        }
        SqlValue::Variant { value, .. } => render_tsql_literal(value),
    }
}

pub(super) fn split_top_level_param_decls(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_sq = false;
    let mut start = 0usize;
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => in_sq = !in_sq,
            b'(' if !in_sq => depth += 1,
            b')' if !in_sq => depth = (depth - 1).max(0),
            b',' if !in_sq && depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < s.len() {
        out.push(s[start..].trim());
    }
    out
}

pub(super) fn collect_crypto_tables_from_factor(
    sess: &Session,
    factor: &TableFactor,
    db_id: u32,
    out: &mut Vec<(Option<String>, TableMeta, HashMap<String, ColumnCryptoMeta>)>,
) {
    if let TableFactor::Table { name, alias, .. } = factor {
        let schema = name.schema_name().unwrap_or("dbo");
        let tname = name.table_name();
        if let Ok(Some(tm)) = find_table(&sess.conn, schema, tname)
            && let Ok(cmap) = pockettsql_catalog::tde::load_table_column_crypto_map(
                &sess.conn,
                db_id,
                tm.object_id,
            )
            && !cmap.is_empty()
        {
            let qual = alias.as_deref().unwrap_or(tname).name_key();
            out.push((Some(qual), tm, cmap));
        }
    }
}

pub(super) fn collect_crypto_tables_from_tref(
    sess: &Session,
    tr: &pockettsql_parser::TableRef,
    db_id: u32,
    out: &mut Vec<(Option<String>, TableMeta, HashMap<String, ColumnCryptoMeta>)>,
) {
    for relation in tr.relations() {
        collect_crypto_tables_from_factor(sess, relation, db_id, out);
    }
}

pub(super) fn find_crypto_in_maps(
    maps: &[(Option<String>, TableMeta, HashMap<String, ColumnCryptoMeta>)],
    qual: Option<&str>,
    col_name: &str,
) -> Option<ColumnCryptoMeta> {
    let key = col_name.name_key();
    for (qopt, tm, cmap) in maps {
        let qmatch = match qual {
            Some(q) => {
                qopt.as_deref().is_some_and(|x| x.same_name(q))
                    || tm.table_name.same_name(q)
            }
            None => true,
        };
        if qmatch && let Some(cm) = cmap.get(&key) {
            return Some(cm.clone());
        }
    }
    None
}

pub(super) fn extract_col_ref(expr: &Expr) -> Option<(Option<&str>, &str)> {
    match expr {
        Expr::Ident(id) => Some((None, id.as_str())),
        Expr::CompoundIdent(parts) if parts.len() >= 2 => {
            Some((Some(parts[parts.len() - 2].as_str()), parts[parts.len() - 1].as_str()))
        }
        _ => None,
    }
}

pub(super) fn collect_param_crypto_from_expr(
    expr: &Expr,
    maps: &[(Option<String>, TableMeta, HashMap<String, ColumnCryptoMeta>)],
    out: &mut HashMap<String, ColumnCryptoMeta>,
) {
    match expr {
        Expr::BinaryOp { left, right, .. } => {
            if let (Some((q, cname)), Expr::Var(vname)) =
                (extract_col_ref(left), right.as_ref())
            {
                if let Some(cm) = find_crypto_in_maps(maps, q, cname) {
                    out.insert(vname.name_key(), cm);
                }
            } else if let (Expr::Var(vname), Some((q, cname))) =
                (left.as_ref(), extract_col_ref(right))
                && let Some(cm) = find_crypto_in_maps(maps, q, cname)
            {
                out.insert(vname.name_key(), cm);
            }
            collect_param_crypto_from_expr(left, maps, out);
            collect_param_crypto_from_expr(right, maps, out);
        }
        Expr::Unary { expr: inner, .. } => {
            collect_param_crypto_from_expr(inner, maps, out);
        }
        Expr::InList {
            expr: target, list, ..
        } => {
            if let Some((q, cname)) = extract_col_ref(target)
                && let Some(cm) = find_crypto_in_maps(maps, q, cname)
            {
                for item in list {
                    if let Expr::Var(vname) = item {
                        out.insert(vname.name_key(), cm.clone());
                    }
                }
            }
        }
        _ => {}
    }
}

pub(super) fn render_positional_placeholders(template: &str, args: &[SqlValue]) -> String {
    if args.is_empty() {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len() + 32);
    let mut chars = template.chars().peekable();
    let mut in_sq = false;
    let mut arg_idx = 0usize;
    while let Some(ch) = chars.next() {
        if ch == '\'' {
            out.push(ch);
            if in_sq && chars.peek() == Some(&'\'') {
                out.push('\'');
                chars.next();
            } else {
                in_sq = !in_sq;
            }
        } else if ch == '?' && !in_sq && arg_idx < args.len() {
            let lit = match &args[arg_idx] {
                SqlValue::Null => "NULL".to_string(),
                SqlValue::Bit(b) => if *b { "1" } else { "0" }.to_string(),
                SqlValue::TinyInt(n) => n.to_string(),
                SqlValue::SmallInt(n) => n.to_string(),
                SqlValue::Int(n) => n.to_string(),
                SqlValue::BigInt(n) => n.to_string(),
                SqlValue::Real(f) => f.to_string(),
                SqlValue::Float(f) => f.to_string(),
                SqlValue::Decimal(d) => d.to_string(),
                other => format!("N'{}'", other.to_display_string().replace('\'', "''")),
            };
            out.push_str(&lit);
            arg_idx += 1;
        } else {
            out.push(ch);
        }
    }
    out
}

pub(super) fn decode_nclob_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        let u16s: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        String::from_utf16_lossy(&u16s)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

pub(super) fn expr_references_any_var(expr: &Expr, names: &[String]) -> bool {
    match expr {
        Expr::Var(v) => names.iter().any(|n| n.same_name(v)),
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => expr_references_any_var(expr, names),
        Expr::Convert { expr, style, .. } => {
            expr_references_any_var(expr, names)
                || style.as_deref().is_some_and(|s| expr_references_any_var(s, names))
        }
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom { left, right, .. }
        | Expr::AtTimeZone { expr: left, tz: right } => {
            expr_references_any_var(left, names) || expr_references_any_var(right, names)
        }
        Expr::InList { expr, list, .. } => {
            expr_references_any_var(expr, names)
                || list.iter().any(|x| expr_references_any_var(x, names))
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_references_any_var(expr, names)
                || expr_references_any_var(low, names)
                || expr_references_any_var(high, names)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_references_any_var(expr, names)
                || expr_references_any_var(pattern, names)
                || escape.as_deref().is_some_and(|e| expr_references_any_var(e, names))
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand.as_deref().is_some_and(|o| expr_references_any_var(o, names))
                || when_clauses.iter().any(|(w, t)| {
                    expr_references_any_var(w, names) || expr_references_any_var(t, names)
                })
                || else_clause
                    .as_deref()
                    .is_some_and(|e| expr_references_any_var(e, names))
        }
        Expr::FunctionCall { args, .. } => args.iter().any(|a| match a {
            pockettsql_parser::FunctionArg::Expr(e) => expr_references_any_var(e, names),
            pockettsql_parser::FunctionArg::Star => false,
        }),
        Expr::MethodCall { target, args, .. } => {
            expr_references_any_var(target, names)
                || args.iter().any(|a| expr_references_any_var(a, names))
        }
        Expr::StaticMethodCall { args, .. } => {
            args.iter().any(|a| expr_references_any_var(a, names))
        }
        Expr::JsonObject { pairs, .. } => pairs
            .iter()
            .any(|(k, v)| expr_references_any_var(k, names) || expr_references_any_var(v, names)),
        Expr::JsonArray { items, .. } => items.iter().any(|x| expr_references_any_var(x, names)),
        _ => false,
    }
}

pub(super) fn expr_needs_from_scope(expr: &Expr) -> bool {
    match expr {
        Expr::Ident(_)
        | Expr::CompoundIdent(_)
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. }
        | Expr::QuantifiedCompare { .. }
        | Expr::FunctionCall { .. }
        | Expr::MethodCall { .. } => true,
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => expr_needs_from_scope(expr),
        Expr::Convert { expr, style, .. } => {
            expr_needs_from_scope(expr) || style.as_deref().is_some_and(expr_needs_from_scope)
        }
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom { left, right, .. }
        | Expr::AtTimeZone { expr: left, tz: right } => {
            expr_needs_from_scope(left) || expr_needs_from_scope(right)
        }
        Expr::InList { expr, list, .. } => {
            expr_needs_from_scope(expr) || list.iter().any(expr_needs_from_scope)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_needs_from_scope(expr)
                || expr_needs_from_scope(low)
                || expr_needs_from_scope(high)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_needs_from_scope(expr)
                || expr_needs_from_scope(pattern)
                || escape.as_deref().is_some_and(expr_needs_from_scope)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand.as_deref().is_some_and(expr_needs_from_scope)
                || when_clauses
                    .iter()
                    .any(|(w, t)| expr_needs_from_scope(w) || expr_needs_from_scope(t))
                || else_clause.as_deref().is_some_and(expr_needs_from_scope)
        }
        _ => false,
    }
}

/// A value of a query that a variable of type `target` takes. A variant keeps
/// the type of the column.
pub(super) fn assigned_value(value: SqlValue, source: &SqlType, target: &SqlType) -> Result<SqlValue, SqlError> {
    if *target == SqlType::SqlVariant && !value.is_null() && !matches!(source, SqlType::SqlVariant | SqlType::Null) {
        pockettsql_types::variant::validate_source(source, false)?;
        return Ok(SqlValue::Variant { base_type: Box::new(source.clone()), value: Box::new(value) });
    }
    coerce_value(value, target)
}

/// Whether a value needs a conversion before a variable can hold it.
pub(super) fn takes_type(source: &SqlType, target: &SqlType) -> bool {
    source != target
        && !matches!(source, SqlType::Null | SqlType::SqlVariant)
        && *target != SqlType::SqlVariant
        && !source.widens_integer_to(target)
}

/// Bind a scalar whose value goes into a variable or a parameter. The value
/// takes the declared type by the same rules as CAST.
pub(super) fn bind_with_target(
    expr: &Expr,
    target: Option<&SqlType>,
    bind: impl Fn(&Expr) -> Result<pockettsql_binder::BoundQuery, SqlError>,
) -> Result<pockettsql_binder::BoundQuery, SqlError> {
    let bound = bind(expr)?;
    let Some(target) = target else { return Ok(bound) };
    let source = &bound.columns[0].sql_type;
    if !takes_type(source, target) {
        return Ok(bound);
    }
    source.validate_assignment_pair(target)?;
    bind(&Expr::Cast { expr: Box::new(expr.clone()), sql_type: target.clone(), is_try: false })
}

/// Error 137 has state 1 when the variable is the target of an assignment.
pub(super) fn undeclared_target(name: &str) -> SqlError {
    SqlError::new(137, 15, 1, format!("Must declare the scalar variable \"@{name}\"."))
}

pub(super) fn extract_col_exprs_for_select_assign(
    expr: &Expr,
    assigned: &[String],
    col_proj: &mut Vec<Expr>,
) -> Expr {
    if !expr_references_any_var(expr, assigned) {
        if expr_needs_from_scope(expr) {
            let idx = col_proj.len();
            col_proj.push(expr.clone());
            return Expr::Var(format!("__sa_{idx}"));
        }
        return expr.clone();
    }
    match expr {
        Expr::Unary { op, expr: inner } => Expr::Unary {
            op: *op,
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
        },
        Expr::BinaryOp { op, left, right } => Expr::BinaryOp {
            op: *op,
            left: Box::new(extract_col_exprs_for_select_assign(left, assigned, col_proj)),
            right: Box::new(extract_col_exprs_for_select_assign(right, assigned, col_proj)),
        },
        Expr::IsNull { expr: inner, negated } => Expr::IsNull {
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
            negated: *negated,
        },
        Expr::IsDistinctFrom {
            left,
            right,
            negated,
        } => Expr::IsDistinctFrom {
            left: Box::new(extract_col_exprs_for_select_assign(left, assigned, col_proj)),
            right: Box::new(extract_col_exprs_for_select_assign(right, assigned, col_proj)),
            negated: *negated,
        },
        Expr::InList {
            expr: inner,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
            list: list
                .iter()
                .map(|x| extract_col_exprs_for_select_assign(x, assigned, col_proj))
                .collect(),
            negated: *negated,
        },
        Expr::Between {
            expr: inner,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
            low: Box::new(extract_col_exprs_for_select_assign(low, assigned, col_proj)),
            high: Box::new(extract_col_exprs_for_select_assign(high, assigned, col_proj)),
            negated: *negated,
        },
        Expr::Like {
            expr: inner,
            pattern,
            escape,
            negated,
        } => Expr::Like {
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
            pattern: Box::new(extract_col_exprs_for_select_assign(pattern, assigned, col_proj)),
            escape: escape
                .as_ref()
                .map(|e| Box::new(extract_col_exprs_for_select_assign(e, assigned, col_proj))),
            negated: *negated,
        },
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(extract_col_exprs_for_select_assign(o, assigned, col_proj))),
            when_clauses: when_clauses
                .iter()
                .map(|(w, t)| {
                    (
                        extract_col_exprs_for_select_assign(w, assigned, col_proj),
                        extract_col_exprs_for_select_assign(t, assigned, col_proj),
                    )
                })
                .collect(),
            else_clause: else_clause
                .as_ref()
                .map(|e| Box::new(extract_col_exprs_for_select_assign(e, assigned, col_proj))),
        },
        Expr::Cast {
            expr: inner,
            sql_type,
            is_try,
        } => Expr::Cast {
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
            sql_type: sql_type.clone(),
            is_try: *is_try,
        },
        Expr::Convert {
            sql_type,
            expr: inner,
            style,
            is_try,
        } => Expr::Convert {
            sql_type: sql_type.clone(),
            expr: Box::new(extract_col_exprs_for_select_assign(inner, assigned, col_proj)),
            style: style
                .as_ref()
                .map(|s| Box::new(extract_col_exprs_for_select_assign(s, assigned, col_proj))),
            is_try: *is_try,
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
                    pockettsql_parser::FunctionArg::Star => pockettsql_parser::FunctionArg::Star,
                    pockettsql_parser::FunctionArg::Expr(e) => pockettsql_parser::FunctionArg::Expr(
                        extract_col_exprs_for_select_assign(e, assigned, col_proj),
                    ),
                })
                .collect(),
            within_group: within_group.clone(),
            over: over.clone(),
            ignore_nulls: *ignore_nulls,
        },
        Expr::MethodCall {
            target,
            method,
            args,
            call,
        } => Expr::MethodCall {
            call: *call,
            target: Box::new(extract_col_exprs_for_select_assign(target, assigned, col_proj)),
            method: method.clone(),
            args: args
                .iter()
                .map(|a| extract_col_exprs_for_select_assign(a, assigned, col_proj))
                .collect(),
        },
        Expr::StaticMethodCall {
            type_name,
            method,
            args,
        } => Expr::StaticMethodCall {
            type_name: type_name.clone(),
            method: method.clone(),
            args: args
                .iter()
                .map(|a| extract_col_exprs_for_select_assign(a, assigned, col_proj))
                .collect(),
        },
        Expr::Collate { expr, collation } => Expr::Collate {
            expr: Box::new(extract_col_exprs_for_select_assign(expr, assigned, col_proj)),
            collation: collation.clone(),
        },
        Expr::AtTimeZone { expr, tz } => Expr::AtTimeZone {
            expr: Box::new(extract_col_exprs_for_select_assign(expr, assigned, col_proj)),
            tz: Box::new(extract_col_exprs_for_select_assign(tz, assigned, col_proj)),
        },
        other => other.clone(),
    }
}

pub(super) fn is_object_ddl_stmt(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::CreateSchema { .. }
            | Stmt::DropSchema { .. }
            | Stmt::CreateTable(_)
            | Stmt::AlterTable(_)
            | Stmt::DropTable { .. }
            | Stmt::DropTables { .. }
            | Stmt::CreateIndex(_)
            | Stmt::DropIndex { .. }
            | Stmt::CreateView(_)
            | Stmt::DropView { .. }
            | Stmt::CreateProcedure(_)
            | Stmt::DropProcedure { .. }
            | Stmt::CreateFunction(_)
            | Stmt::DropFunction { .. }
            | Stmt::CreateTrigger(_)
            | Stmt::DropTrigger { .. }
            | Stmt::ToggleTrigger { .. }
            | Stmt::CreateSequence { .. }
            | Stmt::AlterSequence { .. }
            | Stmt::DropSequence { .. }
            | Stmt::CreateSynonym { .. }
            | Stmt::DropSynonym { .. }
            | Stmt::CreateTypeAlias { .. }
            | Stmt::CreateTypeTable { .. }
            | Stmt::DropType { .. }
            | Stmt::CreateStatistics { .. }
            | Stmt::DropStatistics { .. }
            | Stmt::CreateDefault { .. }
            | Stmt::DropDefault { .. }
            | Stmt::CreateRule { .. }
            | Stmt::DropRule { .. }
            | Stmt::AlterSchemaTransfer { .. }
            | Stmt::AlterUser { .. }
            | Stmt::AlterIndex { .. }
            | Stmt::TruncateTable { .. }
            | Stmt::CreatePartitionFunction { .. }
            | Stmt::DropPartitionFunction { .. }
            | Stmt::AlterPartitionFunction { .. }
            | Stmt::CreatePartitionScheme { .. }
            | Stmt::DropPartitionScheme { .. }
            | Stmt::AlterPartitionScheme { .. }
            | Stmt::CreateMasterKey { .. }
            | Stmt::CreateCertificate { .. }
            | Stmt::CreateSymmetricKey { .. }
            | Stmt::DropSymmetricKey { .. }
            | Stmt::CreateAsymmetricKey { .. }
            | Stmt::DropAsymmetricKey { .. }
            | Stmt::CreateApplicationRole { .. }
            | Stmt::AlterApplicationRole { .. }
            | Stmt::DropApplicationRole { .. }
    )
}

pub(super) fn finalize_outputs_or_error(outputs: Vec<ExecOutput>) -> Result<Vec<ExecOutput>, SqlError> {
    if let Some(first_err_idx) = outputs
        .iter()
        .position(|o| matches!(o, ExecOutput::Error(_)))
    {
        let has_rs_after = outputs[first_err_idx + 1..]
            .iter()
            .any(|o| matches!(o, ExecOutput::ResultSet(_)));
        if !has_rs_after && let ExecOutput::Error(err) = &outputs[first_err_idx] {
            return Err(err.clone());
        }
    }
    Ok(outputs)
}

pub(super) fn sql_value_as_i64(v: &SqlValue) -> Option<i64> {
    match v {
        SqlValue::Bit(b) => Some(i64::from(*b)),
        SqlValue::TinyInt(u) => Some(*u as i64),
        SqlValue::SmallInt(s) => Some(*s as i64),
        SqlValue::Int(i) => Some(*i as i64),
        SqlValue::BigInt(b) => Some(*b),
        SqlValue::Real(f) => Some(*f as i64),
        SqlValue::Float(f) => Some(*f as i64),
        SqlValue::Decimal(d) => Some((d.unscaled / 10i128.pow(d.scale as u32)) as i64),
        SqlValue::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}
