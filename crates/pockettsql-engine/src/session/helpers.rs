use super::*;

pub(super) fn fn_dml_target_is_table_var(target: &ObjectName, from: &[TableRef]) -> bool {
    if target.parts.len() == 1 && target.table_name().starts_with('@') {
        return true;
    }
    if target.parts.len() == 1 {
        let want = target.table_name();
        for tr in from {
            let factors = std::iter::once(&tr.factor).chain(tr.joins.iter().map(|j| &j.right));
            for f in factors {
                if let TableFactor::Table { name, alias, .. } = f
                    && alias
                        .as_deref()
                        .is_some_and(|a| a.eq_ignore_ascii_case(want))
                {
                    return name.parts.len() == 1 && name.table_name().starts_with('@');
                }
            }
        }
    }
    false
}

pub(super) fn validate_function_stmt(stmt: &Stmt) -> Result<(), SqlError> {
    let err_443 = |op: &str| {
        SqlError::new(
            443,
            16,
            15,
            format!("Invalid use of a side-effecting operator '{op}' within a function."),
        )
    };
    match stmt {
        Stmt::Insert(ins) => {
            if matches!(ins.source, pockettsql_parser::InsertSource::Exec(_)) {
                return Err(err_443("INSERT EXEC"));
            }
            if !(ins.table.parts.len() == 1 && ins.table.table_name().starts_with('@')) {
                return Err(err_443("INSERT"));
            }
        }
        Stmt::Update(upd) => {
            if !fn_dml_target_is_table_var(&upd.target, &upd.from) {
                return Err(err_443("UPDATE"));
            }
        }
        Stmt::Delete(del) => {
            if !fn_dml_target_is_table_var(&del.target, &del.from) {
                return Err(err_443("DELETE"));
            }
        }
        Stmt::Merge(_) => return Err(err_443("MERGE")),
        Stmt::TruncateTable { .. } => return Err(err_443("TRUNCATE TABLE")),
        Stmt::If {
            then_branch,
            else_branch,
            ..
        } => {
            validate_function_stmt(then_branch)?;
            if let Some(el) = else_branch {
                validate_function_stmt(el)?;
            }
        }
        Stmt::While { body, .. } => validate_function_stmt(body)?,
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

pub(super) fn validate_function_body(stmts: &[Stmt]) -> Result<(), SqlError> {
    for s in stmts {
        validate_function_stmt(s)?;
    }
    Ok(())
}

pub(super) fn build_columns_updated_entry(
    meta: &TableMeta,
    updated_col_names: &[String],
) -> (Vec<u8>, Vec<String>) {
    let nbytes = meta.columns.len().div_ceil(8).max(1);
    let mut mask = vec![0u8; nbytes];
    let mut names = Vec::with_capacity(updated_col_names.len());
    for uc in updated_col_names {
        let lower = uc.to_ascii_lowercase();
        if !names.contains(&lower) {
            names.push(lower);
        }
        if let Some(pos) = meta
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(uc))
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

pub(super) fn table_type_to_synth_ddl(
    conn: &Connection,
    columns: &[ColumnDef],
    constraints: &[TableConstraint],
) -> Result<String, SqlError> {
    let mut parts = Vec::with_capacity(columns.len() + constraints.len());
    for c in columns {
        let (eff_ty, alias_null) = resolve_sql_type_alias(conn, &c.sql_type)?;
        let eff_nullable = c.nullable.or(alias_null);
        let mut s = format!("[{}] {}", c.name, eff_ty.serialize_spec());
        if let Some((seed, inc)) = c.identity {
            s.push_str(&format!(" IDENTITY({seed},{inc})"));
        }
        match eff_nullable {
            Some(false) => s.push_str(" NOT NULL"),
            Some(true) => s.push_str(" NULL"),
            None => {}
        }
        if c.is_primary_key {
            s.push_str(" PRIMARY KEY");
        }
        if c.is_unique {
            s.push_str(" UNIQUE");
        }
        parts.push(s);
    }
    for con in constraints {
        match con {
            TableConstraint::PrimaryKey { name, columns } => {
                let cs: Vec<String> = columns.iter().map(|n| format!("[{n}]")).collect();
                if let Some(cname) = name {
                    parts.push(format!("CONSTRAINT [{cname}] PRIMARY KEY ({})", cs.join(", ")));
                } else {
                    parts.push(format!("PRIMARY KEY ({})", cs.join(", ")));
                }
            }
            TableConstraint::Unique { name, columns } => {
                let cs: Vec<String> = columns.iter().map(|n| format!("[{n}]")).collect();
                if let Some(cname) = name {
                    parts.push(format!("CONSTRAINT [{cname}] UNIQUE ({})", cs.join(", ")));
                } else {
                    parts.push(format!("UNIQUE ({})", cs.join(", ")));
                }
            }
            _ => {}
        }
    }
    Ok(format!("CREATE TABLE __tt ({})", parts.join(", ")))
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

pub(super) fn build_target_select(
    target: &ObjectName,
    alias: Option<&str>,
    from: &[pockettsql_parser::TableRef],
    where_clause: &Option<Expr>,
    top: Option<&pockettsql_parser::TopClause>,
    cols: &[ColumnCatalogMeta],
    assignments: Option<&[(String, Expr)]>,
) -> SelectStmt {
    let eff_from = if from.is_empty() {
        vec![pockettsql_parser::TableRef {
            factor: TableFactor::Table {
                name: target.clone(),
                system_time: None,
                tablesample: None,
                hints: Vec::new(),
                alias: alias.map(|s| s.to_string()),
            },
            joins: Vec::new(),
        }]
    } else {
        from.to_vec()
    };
    let projection: Vec<SelectItem> = cols
        .iter()
        .map(|c| {
            let expr = assignments
                .and_then(|asgs| {
                    asgs.iter()
                        .find(|(n, _)| n.eq_ignore_ascii_case(&c.name))
                        .map(|(_, e)| e.clone())
                })
                .unwrap_or_else(|| Expr::Ident(c.name.clone()));
            SelectItem::Expr {
                expr,
                alias: Some(c.name.clone()),
            }
        })
        .collect();
    SelectStmt {
        ctes: Vec::new(),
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
    }
}

pub(super) use pockettsql_types::split_top_level_csv;

pub(super) fn resolve_expr_hint(expr_sql: &str, params: &[SqlValue]) -> Option<String> {
    let bytes = expr_sql.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'?' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1
                && let Ok(idx) = expr_sql[i + 1..j].parse::<usize>()
                && idx >= 1
                && let Some(val) = params.get(idx - 1)
            {
                return Some(if val.is_null() {
                    "NULL".to_string()
                } else {
                    val.to_display_string()
                });
            }
        }
    }
    let t = expr_sql.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.trim_matches('\'').to_string())
    }
}

pub(super) fn extract_dup_key_hint(bound: &pockettsql_binder::BoundWrite, key_cols: &[String]) -> String {
    let sql = bound.sql.as_str();
    if let Some(val_pos) = sql.find(" VALUES ")
        && let Some(c_open) = sql[..val_pos].find('(')
        && let Some(c_close) = sql[..val_pos].rfind(')')
        && let Some(v_rel_open) = sql[val_pos..].find('(')
    {
        let col_slice = &sql[c_open + 1..c_close];
        let cols: Vec<String> = split_top_level_csv(col_slice)
            .into_iter()
            .map(|c| c.trim_matches('"').to_string())
            .collect();
        let after_v_open = &sql[val_pos + v_rel_open + 1..];
        let mut depth = 1usize;
        let mut end_idx = after_v_open.len();
        let mut in_sq = false;
        for (idx, b) in after_v_open.bytes().enumerate() {
            if b == b'\'' {
                in_sq = !in_sq;
            } else if !in_sq {
                if b == b'(' {
                    depth += 1;
                } else if b == b')' {
                    depth -= 1;
                    if depth == 0 {
                        end_idx = idx;
                        break;
                    }
                }
            }
        }
        let val_parts = split_top_level_csv(&after_v_open[..end_idx]);
        let mut hints = Vec::with_capacity(key_cols.len());
        for kc in key_cols {
            if let Some(pos) = cols.iter().position(|c| c.eq_ignore_ascii_case(kc))
                && let Some(vexpr) = val_parts.get(pos)
                && let Some(h) = resolve_expr_hint(vexpr, &bound.params)
            {
                hints.push(h);
            }
        }
        if !hints.is_empty() {
            return hints.join(", ");
        }
    }
    if let Some(set_pos) = sql.find(" SET ") {
        let end_set = sql[set_pos..].find(" WHERE ").map(|w| set_pos + w).unwrap_or(sql.len());
        let set_parts = split_top_level_csv(&sql[set_pos + 5..end_set]);
        let mut hints = Vec::with_capacity(key_cols.len());
        for kc in key_cols {
            for assign in &set_parts {
                if let Some((lhs, rhs)) = assign.split_once('=')
                    && lhs.trim().trim_matches('"').eq_ignore_ascii_case(kc)
                    && let Some(h) = resolve_expr_hint(rhs, &bound.params)
                {
                    hints.push(h);
                }
            }
        }
        if !hints.is_empty() {
            return hints.join(", ");
        }
    }
    String::new()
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
                format!("{f}")
            } else {
                "NULL".into()
            }
        }
        SqlValue::Float(f) => {
            if f.is_finite() {
                format!("{f}")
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
            let qual = alias.as_deref().unwrap_or(tname).to_ascii_lowercase();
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
    collect_crypto_tables_from_factor(sess, &tr.factor, db_id, out);
    for j in &tr.joins {
        collect_crypto_tables_from_factor(sess, &j.right, db_id, out);
    }
}

pub(super) fn find_crypto_in_maps(
    maps: &[(Option<String>, TableMeta, HashMap<String, ColumnCryptoMeta>)],
    qual: Option<&str>,
    col_name: &str,
) -> Option<ColumnCryptoMeta> {
    let key = col_name.to_ascii_lowercase();
    for (qopt, tm, cmap) in maps {
        let qmatch = match qual {
            Some(q) => {
                qopt.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(q))
                    || tm.table_name.eq_ignore_ascii_case(q)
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
                    out.insert(vname.to_ascii_lowercase(), cm);
                }
            } else if let (Expr::Var(vname), Some((q, cname))) =
                (left.as_ref(), extract_col_ref(right))
                && let Some(cm) = find_crypto_in_maps(maps, q, cname)
            {
                out.insert(vname.to_ascii_lowercase(), cm);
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
                        out.insert(vname.to_ascii_lowercase(), cm.clone());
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
        Expr::Var(v) => names.iter().any(|n| n.eq_ignore_ascii_case(v)),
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
        } => Expr::MethodCall {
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

pub(super) fn select_has_table_source(sel: &SelectStmt) -> bool {
    match &sel.body {
        SetExpr::Query(q) => {
            !q.from.is_empty()
                || q.into.is_some()
                || q.projection.iter().any(|item| match item {
                    SelectItem::Expr { expr, .. } => expr_has_subquery(expr),
                    _ => false,
                })
        }
        SetExpr::SetOp { .. } | SetExpr::Parenthesized(_) => true,
    }
}

pub(super) fn expr_has_subquery(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
            expr_has_subquery(expr)
        }
        Expr::Convert { expr, style, .. } => {
            expr_has_subquery(expr) || style.as_deref().is_some_and(expr_has_subquery)
        }
        Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } => {
            expr_has_subquery(left) || expr_has_subquery(right)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_clause,
        } => {
            operand.as_deref().is_some_and(expr_has_subquery)
                || when_clauses
                    .iter()
                    .any(|(w, t)| expr_has_subquery(w) || expr_has_subquery(t))
                || else_clause.as_deref().is_some_and(expr_has_subquery)
        }
        _ => false,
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
            | Stmt::AlterSequence { .. }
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

/// Matches Babelfish `err_handler.c::is_ignorable_error` (statement-terminating errors).
/// Note: Error 547 is statement-terminating only for DML (`INSERT`/`UPDATE`/`DELETE`);
/// for DDL (e.g. `ALTER TABLE ADD CONSTRAINT`) it is transaction-aborting.
pub(super) fn is_statement_terminating_error(num: i32, is_dml: bool) -> bool {
    if num == 547 {
        return is_dml;
    }
    matches!(
        num,
        155 | 201 | 206 | 213 | 220 | 232 | 241 | 242 | 245 | 266 | 296 | 306 | 477 | 512 | 515
            | 517 | 535 | 544 | 545 | 550 | 574 | 1752 | 1801 | 2601 | 2627 | 2628 | 2732 | 2787
            | 3701 | 3902 | 3903 | 3914 | 6401 | 6615 | 8114 | 8115 | 8134 | 8143 | 8144 | 8145
            | 8146 | 8152 | 8169 | 8179 | 9809 | 9810 | 13600 | 13605 | 15003 | 16915 | 16950
    )
}

/// Matches Babelfish `err_handler.c::is_batch_txn_aborting_error`:
/// errors that abort the batch AND roll back the active transaction even when `XACT_ABORT` is OFF.
pub(super) fn is_batch_txn_aborting_error(num: i32, is_dml: bool) -> bool {
    if num == 547 {
        return !is_dml;
    }
    matches!(
        num,
        217 | 219 | 289 | 293 | 556 | 628 | 911 | 1205 | 1505 | 1715 | 1765 | 1768 | 1778 | 1946
            | 2714 | 3609 | 3616 | 3623 | 3723 | 3726 | 3728 | 3729 | 3732 | 4514 | 4708 | 4712
            | 4901 | 4920 | 8106 | 8107 | 9441 | 9451 | 10610 | 11700 | 11701 | 11702 | 11703
            | 11705 | 11706 | 11708
    )
}

/// Matches Babelfish `err_handler.c::ignore_xact_abort_error`:
/// errors that do NOT trigger transaction rollback even when `SET XACT_ABORT ON`.
pub(super) fn ignore_xact_abort_error(num: i32) -> bool {
    matches!(
        num,
        129 | 132 | 133 | 134 | 135 | 136 | 141 | 153 | 180 | 266 | 487 | 1034 | 1049 | 2787
            | 3701 | 10727 | 10733 | 11555 | 11709 | 15003
    ) || num >= 50000
}

/// Matches Babelfish `err_handler.c::is_xact_abort_txn_compilation_error`:
/// compile-time errors that roll back an open transaction when `SET XACT_ABORT ON`.
pub(super) fn is_xact_abort_txn_compilation_error(num: i32) -> bool {
    matches!(num, 2747 | 8159 | 11717 | 16948)
}

pub(super) fn stmt_starts_implicit_tx(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Insert(_)
        | Stmt::Update(_)
        | Stmt::Delete(_)
        | Stmt::Merge(_)
        | Stmt::TruncateTable { .. } => true,
        Stmt::Select(sel) => sel.body.into_target().is_some() || select_has_table_source(sel),
        _ => {
            stmt_is_ddl_like(stmt)
                && !matches!(
                    stmt,
                    Stmt::CreateDatabase { .. }
                        | Stmt::DropDatabase { .. }
                        | Stmt::AlterDatabase { .. }
                )
        }
    }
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
