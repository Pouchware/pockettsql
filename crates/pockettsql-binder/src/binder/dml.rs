use super::from::{lower_table_factor, lower_table_ref, select_body_has_into};
use super::select::{collect_rls_predicates, lower_ctes_into_prefix};
use super::*;

/// Only these operands can be projected for diagnostics without re-running
/// user expressions. Schema-specific restrictions are checked during binding.
pub fn simple_insert_operands(stmt: &InsertStmt) -> bool {
    let InsertSource::Values(rows) = &stmt.source else { return false };
    let [row] = rows.as_slice() else { return false };
    stmt.top.is_none() && stmt.output.is_none()
        && row.iter().all(|e| matches!(e, Expr::Null | Expr::Int(_) | Expr::Bool(_)
            | Expr::Float(_) | Expr::Money(_) | Expr::String { .. } | Expr::Binary(_) | Expr::Var(_)))
}

/// SQLite silently chooses between duplicate targets. Reject them at
/// binding even when a predicate, TOP or MERGE branch selects no rows.
pub fn validate_write_columns<'a>(names: impl ExactSizeIterator<Item = &'a String> + Clone) -> Result<(), SqlError> {
    let duplicate = |name: &str| SqlError::new(264, 16, 1,
        format!("The column name '{name}' is specified more than once in the SET clause or column list of an INSERT. A column cannot be assigned more than one value in the same clause. Modify the clause to make sure that a column is updated only once. If this statement updates or inserts columns into a view, column aliasing can conceal the duplication in your code."));
    if names.len() <= 8 {
        for (i, name) in names.clone().enumerate().skip(1) {
            if names.clone().take(i).any(|prior| prior.eq_ignore_ascii_case(name)) {
                return Err(duplicate(name));
            }
        }
    } else {
        let mut seen = std::collections::HashSet::with_capacity(names.len());
        for name in names {
            if !seen.insert(name.to_ascii_lowercase()) {
                return Err(duplicate(name));
            }
        }
    }
    Ok(())
}

fn fits_literal(expr: &Expr, column: &ColumnCatalogMeta) -> bool {
    !column.is_identity && !column.is_primary_key && !column.is_computed
        && matches!(expr, Expr::Int(s) if s.parse::<i64>().is_ok_and(|v| column.sql_type.accepts_integer_storage(v)))
}

// Allocate from the final source relation, after TOP and before RETURNING.
// Generating in the AST would also consume values for discarded source rows.
fn project_identity(
    source: String,
    columns: &mut Vec<String>,
    identity: Option<(&str, &pockettsql_types::IdentityRange)>,
) -> String {
    let Some((name, range)) = identity else { return source; };
    let fields = if columns.is_empty() { "" } else { "__id_sub.*, " };
    columns.push(sqlite_ident(name));
    format!(
        "SELECT {fields}tsql_identity_at('{}', {}, {}, {}, ROW_NUMBER() OVER () - 1) FROM ({source}) AS __id_sub",
        range.ty.serialize_spec().replace(char::from(39), "''"), range.base, range.increment, i32::from(range.started)
    )
}

enum InsertCardinality<'a> {
    Known(usize),
    Relation(&'a str),
}

fn insert_limit(
    stmt: &InsertStmt,
    ctx: &mut BindContext<'_>,
    source_rows: InsertCardinality<'_>,
) -> Result<Option<String>, SqlError> {
    let rc = ctx.vars.rowcount_limit();
    let Some(top) = &stmt.top else { return Ok((rc > 0).then(|| rc.to_string())); };
    let raw = lower_expr(&top.expr, ctx, &[])?.sql;
    let count = if top.percent {
        match source_rows {
            InsertCardinality::Known(n) => format!("tsql_top_limit({raw}, {n})"),
            InsertCardinality::Relation(name) => format!("(SELECT tsql_top_limit({raw}, COUNT(*)) FROM {name})"),
        }
    } else {
        format!("tsql_top_limit({raw})")
    };
    // Explicit INSERT TOP supersedes SET ROWCOUNT, including PERCENT.
    Ok(Some(count))
}

pub fn validate_insert_output(stmt: &InsertStmt) -> Result<(), SqlError> {
    if stmt.output.is_some() && matches!(stmt.source, InsertSource::Exec(_)) {
        return Err(SqlError::new(483, 16, 2, "The OUTPUT clause cannot be used in an INSERT...EXEC statement."));
    }
    Ok(())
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
    explicit_ident: Option<(&str, &pockettsql_types::IdentityRange)>,
) -> Result<BoundWrite, SqlError> {
    validate_insert_output(stmt)?;
    validate_write_columns(stmt.columns.iter())?;
    let mut ctx = BindContext::new(conn, vars);
    ctx.mark_storage_statement();
    let (phys, cols, meta_opt) = ctx.resolve_table_or_view(&stmt.table)?;
    let meta = meta_opt
        .as_ref()
        .ok_or_else(|| SqlError::invalid_object(&stmt.table.display()))?;
    let temporal_opt = ctx.find_temporal_meta_cached(meta.object_id)?;
    let enc_cols = ctx.table_crypto_map_cached(0, meta.object_id)?;

    let (source, target_cols) = lower_insert_source(stmt, &cols, meta, temporal_opt.as_ref(), &enc_cols,
        explicit_ident.is_some(), &mut ctx)?;
    // Only primitive operands are safe to project again on a failed write.
    // Assignment casts belong to this projection, not to the error formatter.
    let single_input = if let InsertSource::Values(rows) = &stmt.source
        && let [row] = rows.as_slice()
        && simple_insert_operands(stmt)
        && enc_cols.is_empty() && !ctx.reads_relation
        && target_cols.iter().all(|c| c.masking_function.is_none())
    {
        // The defaults follow the written values. Evaluating one again can
        // give another value or advance a sequence.
        source.as_ref().filter(|sql| !sql.contains("tsql_next_seq")).map(|sql| std::sync::Arc::new(SingleInsertInput {
            object_id: meta.object_id,
            columns: target_cols.iter().take(row.len()).map(|c| (c.name.clone(),c.sql_type.clone())).collect(),
            sql: sql.clone(),
        }))
    } else { None };
    let mut sql = format!("INSERT INTO {phys}");
    let reads_relation = ctx.reads_relation;
    let mut output_into = None;
    let mut returning = String::new();
    let output_columns = if let Some(out) = &stmt.output {
        let (ret_sql, ret_cols) = lower_output_clause(out, meta.object_id, &cols, DmlOutputKind::Insert, Some(stmt.table.table_name()), &mut ctx)?;
        if let Some((obj, names)) = &out.into_table {
            output_into = Some(bind_output_into(obj, names, &ret_cols, conn, vars)?);
        }
        returning = format!(" RETURNING {ret_sql}");
        ret_cols
    } else {
        Vec::new()
    };
    if let Some(source) = source {
        let mut names: Vec<_> = target_cols.iter().map(|c| sqlite_ident(&c.name)).collect();
        let shared_identity = explicit_ident.is_some() && stmt.table.db_name().is_none()
            && output_into.as_ref().and_then(|d| d.generated_identity.as_deref())
                .is_some_and(|(oid,_)| *oid == meta.object_id);
        // The ordinary INSERT projects identity in SQL. The ordered path
        // allocates lazily at each write, after any input snapshot.
        let raw = (output_into.is_some() && explicit_ident.is_some()).then(|| source.clone());
        let projected = project_identity(source, &mut names, explicit_ident);
        let fields = names.join(", ");
        sql.push_str(&format!(" ({fields}) {projected}"));
        if let Some(dest) = &mut output_into {
            // SELECT sources and subqueries within VALUES can read either
            // destination. Freeze the relation before the first mutation.
            let projected = raw.unwrap_or(projected);
            let input = if reads_relation {
                let name = private_cte_name("__pql_input", &projected);
                format!("WITH {name} AS MATERIALIZED ({projected}) SELECT * FROM {name}")
            } else {
                projected
            };
            // Preserve parameter ordinals in OUTPUT. Row values occupy new
            // slots after all constants in the original bound statement.
            let slots = (1..=names.len()).map(|i| format!("?{}",ctx.params.len()+i))
                .collect::<Vec<_>>().join(", ");
            dest.insert_flow = Some(Box::new(InsertFlow {
                input, width: target_cols.len(), shared_identity,
                identity: explicit_ident.map(|(_,range)| range.clone()),
                write: format!("INSERT INTO {phys} ({fields}) VALUES ({slots}){returning}"),
            }));
        }
    } else if stmt.top.is_some() {
        let alias = meta.storage_rowid()?;
        if let Some(limit) = insert_limit(stmt, &mut ctx, InsertCardinality::Known(1))? {
            sql.push_str(&format!(" ({alias}) SELECT NULL LIMIT {limit}"));
        }
    } else {
        sql.push_str(" DEFAULT VALUES");
    }
    sql.push_str(&returning);

    let track_identity = cols.iter().any(|c| c.is_identity);

    Ok(BoundWrite {
        single_input,
        sql,
        params: ctx.params,
        param_origins: ctx.param_origins,
        has_volatile_sysvar: ctx.has_volatile_sysvar,
        output_columns,
        output_into: output_into.map(Box::new),
        assignments_fit: enc_cols.is_empty() && temporal_opt.is_none() && stmt.columns.is_empty()
            && target_cols.len() == cols.len()
            && matches!(&stmt.source, InsertSource::Values(rows) if rows.iter().all(|r|
                r.iter().zip(&target_cols).all(|(e,c)| fits_literal(e,c)))),
        track_identity,
    })
}

// Explicit DEFAULT, missing columns and bulk NULL substitution must
// resolve the same expression. Older catalogs stored Debug text, which is
// never executable. Recover the physical default or fail explicitly.
pub fn column_default(col: &ColumnCatalogMeta, meta: &TableMeta, ctx: &mut BindContext<'_>) -> Result<Option<String>, SqlError> {
    let Some(def) = &col.default_expr else { return Ok(None) };
    bind_default_assignment(def, &col.name, &col.sql_type, meta, ctx).map(Some)
}

pub(crate) fn bind_default_assignment(
    def: &str, name: &str, ty: &SqlType, meta: &TableMeta, ctx: &mut BindContext<'_>,
) -> Result<String, SqlError> {
    let (sql_type, sql) = if let Some(seq) = def.strip_prefix("NEXT VALUE FOR ") {
        let (schema, name) = seq.split_once('.').unwrap_or(("dbo", seq));
        let si = ctx.push_param(SqlValue::String(schema.to_owned()));
        let ni = ctx.push_param(SqlValue::String(name.to_owned()));
        (SqlType::BigInt, format!("tsql_next_seq(?{si}, ?{ni})"))
    } else if let Some(bound) = def.strip_prefix("__BOUND__:") {
        let (spec, sql) = bound.split_once(':').ok_or_else(|| SqlError::internal("Malformed column default."))?;
        let ty = SqlType::deserialize_spec(spec).ok_or_else(|| SqlError::internal("Invalid column default type."))?;
        (ty, sql.to_owned())
    } else if let Some(sql) = def.strip_prefix("__SQL__:") {
        (SqlType::Null, sql.to_owned())
    } else {
        let sql: Option<String> = ctx.conn.query_row(
            "SELECT dflt_value FROM pragma_table_xinfo(?1) WHERE name=?2 COLLATE NOCASE",
            [meta.physical_name.as_str(), name], |row| row.get(0),
        ).map_err(|e| SqlError::internal(e.to_string()))?;
        (SqlType::Null, sql.ok_or_else(|| SqlError::internal("Cannot recover legacy column default."))?)
    };
    let input = crate::expr::BoundExpr { sql, sql_type, nullable: true };
    checked_assignment(input, ty, &meta.schema_name, &meta.table_name, name, ctx)
}

// Build the relation before choosing physical storage or INSTEAD OF
// transition rows. Both paths share inference, defaults and checked casts.
fn lower_insert_source(
    stmt: &InsertStmt,
    cols: &[ColumnCatalogMeta],
    meta: &TableMeta,
    temporal_opt: Option<&TemporalMeta>,
    enc_cols: &HashMap<String, ColumnCryptoMeta>,
    project_defaults: bool,
    ctx: &mut BindContext<'_>,
) -> Result<(Option<String>, Vec<ColumnCatalogMeta>), SqlError> {
    let mut omitted_defaults = Vec::new();
    let generated_default = matches!(stmt.source, InsertSource::DefaultValues)
        && (project_defaults || cols.iter().any(|c| c.default_expr.is_some() && !c.is_identity && !c.is_computed));
    let target_cols: Vec<ColumnCatalogMeta> = if stmt.columns.is_empty() && !generated_default {
        cols.iter()
            .filter(|c| {
                !c.is_identity
                    && c.sql_type != SqlType::RowVersion
                    && !c.is_computed
                    && temporal_opt.is_none_or(|tm| {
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
        for c in cols {
            if !c.is_identity
                && !c.is_computed
                && !resolved.iter().any(|r| r.name.eq_ignore_ascii_case(&c.name))
                && let Some(sql) = column_default(c, meta, ctx)?
            {
                omitted_defaults.push(sql);
                resolved.push(c.clone());
            }
        }
        resolved
    };

    let explicit_col_count = target_cols.len() - omitted_defaults.len();

    let empty_row = generated_default.then(|| InsertSource::Values(vec![Vec::new()]));
    let source = empty_row.as_ref().unwrap_or(&stmt.source);
    let sql = match source {
        InsertSource::DefaultValues => None,
        InsertSource::Values(rows) => {
            // Infer the VALUES relation before converting to the destination.
            // DEFAULT and encrypted fields already belong to the target domain.
            enum Field {
                Ready(String),
                Typed(crate::expr::BoundExpr),
            }
            let mut common = vec![SqlType::Null; explicit_col_count];
            // Single-row VALUES can use simple parameterization. Integer
            // operands then contribute INT precision even inside arithmetic.
            let previous = ctx.parameterized_integers;
            ctx.parameterized_integers = rows.len() == 1;
            let mut fields = Vec::with_capacity(rows.len());
            for row in rows {
                if row.len() != explicit_col_count {
                    return Err(wrong_value_count(stmt, meta, row.len()));
                }
                let mut vals = Vec::with_capacity(target_cols.len());
                for (i, (expr, col)) in row.iter().zip(&target_cols).enumerate() {
                    col.validate_insert_value(matches!(expr, Expr::Default))?;
                    if col.sql_type == SqlType::RowVersion {
                        vals.push(Field::Ready("zeroblob(8)".into()));
                    } else if matches!(expr, Expr::Default) {
                        let sql = column_default(col, meta, ctx)?.unwrap_or_else(|| "NULL".into());
                        vals.push(Field::Ready(sql));
                    } else {
                        let is_enc = enc_cols.contains_key(&col.name.to_ascii_lowercase());
                        if is_enc {
                            let be = lower_expr(expr, ctx, &[])?;
                            vals.push(Field::Ready(be.sql));
                        } else {
                            ctx.clause = Clause::Values;
                            let be = normalize_literal_for_column(expr, &col.sql_type, ctx, &[]);
                            ctx.clause = Clause::Select;
                            let be = be?;
                            common[i] = crate::expr::widen_branch_type(common[i].clone(), &be.sql_type);
                            vals.push(Field::Typed(be));
                        }
                    }
                }
                fields.push(vals);
            }
            let mut row_sqls = Vec::with_capacity(rows.len());
            for row in fields {
                let mut vals = Vec::with_capacity(target_cols.len());
                for ((field, col), ty) in row.into_iter().zip(&target_cols).zip(&common) {
                    match field {
                        Field::Ready(raw) => vals.push(raw),
                        Field::Typed(mut be) => {
                            be.sql = crate::expr::branch_sql(be.sql, &be.sql_type, ty);
                            be.sql_type = ty.clone();
                            vals.push(checked_assignment(
                                be, &col.sql_type,
                                stmt.table.schema_name().unwrap_or("dbo"),
                                stmt.table.table_name(), &col.name, ctx,
                            )?);
                        }
                    }
                }
                vals.extend(omitted_defaults.iter().cloned());
                if generated_default && vals.is_empty() {
                    // One row with no user-supplied fields. The projection drops this sentinel.
                    vals.push("NULL".into());
                }
                row_sqls.push(format!("({})", vals.join(", ")));
            }
            ctx.parameterized_integers = previous;
            let values = format!("VALUES {}", row_sqls.join(", "));
            Some(if let Some(limit) = insert_limit(stmt, ctx, InsertCardinality::Known(row_sqls.len()))? {
                format!("SELECT * FROM ({values}) LIMIT {limit}")
            } else {
                values
            })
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
            let sub_res = lower_select_with_ctx(sel, ctx);
            ctx.force_column_aliases = prev_force;
            let sub = sub_res?;

            if sub.columns.len() != explicit_col_count {
                return Err(wrong_value_count(stmt, meta, sub.columns.len()));
            }
            // Positional aliases handle duplicate and unnamed source columns.
            let aliases = (0..explicit_col_count).map(|i| format!("__src{i}")).collect::<Vec<_>>();
            let mut proj = Vec::with_capacity(target_cols.len());
            for ((src, tgt), name) in sub.columns.iter().zip(&target_cols).zip(&aliases) {
                tgt.validate_insert_value(false)?;
                if enc_cols.contains_key(&tgt.name.to_ascii_lowercase()) {
                    proj.push(name.clone());
                    continue;
                }
                let value = crate::expr::BoundExpr {
                    sql: name.clone(),
                    sql_type: src.sql_type.clone(),
                    nullable: src.nullable,
                };
                proj.push(checked_assignment(
                    value, &tgt.sql_type, stmt.table.schema_name().unwrap_or("dbo"),
                    stmt.table.table_name(), &tgt.name, ctx,
                )?);
            }

            proj.extend(omitted_defaults);
            let name = private_cte_name("__pql_insert", &sub.sql);
            let limit = insert_limit(stmt, ctx, InsertCardinality::Relation(&name))?;
            // Count the same source rows we insert. Evaluate defaults and
            // target conversions only for rows selected by the limit.
            let materialize = if stmt.top.as_ref().is_some_and(|top| top.percent) {
                "MATERIALIZED "
            } else {
                ""
            };
            let mut inner_sel = format!(
                "WITH {name}({}) AS {materialize}({}) SELECT {} FROM {name}",
                aliases.join(", "), sub.sql, proj.join(", ")
            );
            if let Some(limit) = limit {
                inner_sel.push_str(&format!(" LIMIT {limit}"));
            }
            Some(inner_sel)
        }
        InsertSource::Exec(_) => {
            return Err(SqlError::invalid_syntax("INSERT EXEC must be executed via session."));
        }
    };

    Ok((sql, target_cols))
}

pub fn bind_insert_transition(
    stmt: &InsertStmt, meta: &TableMeta, conn: &Connection, vars: &dyn SessionVarsView,
) -> Result<BoundQuery, SqlError> {
    validate_write_columns(stmt.columns.iter())?;
    let mut ctx = BindContext::new(conn, vars);
    ctx.mark_storage_statement();
    let temporal = ctx.find_temporal_meta_cached(meta.object_id)?;
    let encrypted = ctx.table_crypto_map_cached(0, meta.object_id)?;
    let (source, targets) = lower_insert_source(stmt, &meta.columns, meta, temporal.as_ref(), &encrypted, true, &mut ctx)?;
    let source = source.ok_or_else(|| SqlError::internal("Missing INSERT transition source."))?;
    let names = (0..targets.len().max(1)).map(|i| format!("c{i}")).collect::<Vec<_>>();
    let mut projection = Vec::new();
    let mut columns = Vec::new();
    for c in &meta.columns {
        let value = targets.iter().position(|t| t.name.eq_ignore_ascii_case(&c.name))
            .map_or("NULL", |i| names[i].as_str());
        projection.push(value);
        columns.push(ColumnMeta::new(c.name.clone(), c.sql_type.clone(), true, false));
    }
    let name = private_cte_name("__transition", &source);
    Ok(BoundQuery {
        sql: format!("WITH {name}({}) AS ({source}) SELECT {} FROM {name}",
            names.join(", "), projection.join(", ")),
        params: ctx.params, param_origins: ctx.param_origins,
        has_volatile_sysvar: ctx.has_volatile_sysvar, projection_semantics: vec![ProjectionSemantics::default(); columns.len()], columns,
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
        _ => Err(SqlError::invalid_syntax("Target CTE or view is not updatable because its query expression is not a simple SELECT.")),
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

fn derived_update_filter(
    stmt: &UpdateStmt,
    base: &TableMeta,
    alias: &str,
    from: &str,
    scope: &[ScopeColumn],
    ctx: &mut BindContext<'_>,
) -> Result<String, SqlError> {
    let key = base.storage_rowid()?;
    let source_key = format!("{}.__tgt_rowid", sqlite_ident(alias));
    let predicate = stmt.where_clause.as_ref().map(|w| lower_in(Clause::Where, w, ctx, scope)).transpose()?;
    let mut filter = format!("__tgt.{key} = {source_key}");
    if stmt.top.is_some() || ctx.vars.rowcount_limit() > 0 {
        let mut source = format!("SELECT DISTINCT {source_key} FROM {from}");
        if let Some(p) = &predicate {
            source.push_str(&format!(" WHERE {}", p.sql));
        }
        let targets = limit_targets(source, stmt.top.as_ref(), ctx)?;
        filter.push_str(&format!(" AND {source_key} IN ({targets})"));
    }
    if let Some(p) = predicate {
        filter.push_str(&format!(" AND ({})", p.sql));
    }
    Ok(filter)
}

pub fn bind_update(
    stmt: &UpdateStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<BoundWrite, SqlError> {
    bind_update_rows(stmt, conn, vars, None)
}

/// An UPDATE that assigns variables. SQL Server evaluates each row in turn:
/// first the variables in the order of the SET list, then the columns.
pub struct RunningUpdate {
    /// Reads the row key and the new column values. `/*order*/` marks the
    /// place of an index hint when only the target is read.
    pub sql: String,
    pub params: Vec<SqlValue>,
    pub target: TableMeta,
    pub key: &'static str,
    target_sql: String,
    columns: Vec<String>,
    steps: usize,
    pub variables: Vec<(String, SqlType)>,
    /// Variables, followed by the columns that share a value with one.
    pub slots: usize,
}

impl RunningUpdate {
    /// The position of the first column value in a row.
    pub fn sql_values_start(&self) -> usize {
        1 + self.steps
    }

    pub fn column_count(&self) -> usize {
        self.columns.len()
    }

    /// Write the values that were collected in `temp.<capture>(rid, c0, ...)`.
    pub fn write(&self, capture: &str) -> BoundWrite {
        let Self { target_sql, key, .. } = self;
        // The lock probe takes the text after the first " WHERE ".
        let mut sets = self.columns.iter().enumerate().map(|(i, column)| {
            format!("{column} = (SELECT c{i} FROM temp.{capture}\nWHERE rid = {target_sql}.{key})")
        }).collect::<Vec<_>>().join(", ");
        if sets.is_empty() {
            // The server updates each row, although no column changes.
            sets = format!("{key} = {key}");
        }
        BoundWrite {
            single_input: None,
            sql: format!("UPDATE {target_sql} SET {sets} WHERE {key} IN (SELECT rid FROM temp.{capture})"),
            params: Vec::new(),
            param_origins: Vec::new(),
            has_volatile_sysvar: false,
            output_columns: Vec::new(),
            output_into: None,
            assignments_fit: false,
            track_identity: false,
        }
    }
}

pub fn bind_running_update(
    stmt: &UpdateStmt, conn: &Connection, vars: &dyn SessionVarsView,
) -> Result<RunningUpdate, SqlError> {
    let mut plan = None;
    bind_update_rows(stmt, conn, vars, Some(&mut plan))?;
    plan.ok_or_else(|| SqlError::internal("Missing UPDATE row plan."))
}

/// The variable must have the type of the column in `@name = column = value`.
fn check_shared_type(variable: &SqlType, column: &ColumnCatalogMeta) -> Result<(), SqlError> {
    let (from, to, name) = (&column.sql_type, variable, &column.name);
    if from.sql_server_name() != to.sql_server_name() {
        return Err(SqlError::new(425, 16, 1, format!(
            "Data type {} of receiving variable is not equal to the data type {} of column '{name}'.",
            to.sql_server_name(), from.sql_server_name())));
    }
    let length = |ty: &SqlType| match ty {
        SqlType::Char(n) | SqlType::NChar(n) | SqlType::Binary(n)
        | SqlType::VarChar(Some(n)) | SqlType::NVarChar(Some(n)) | SqlType::VarBinary(Some(n)) => Some(i32::from(*n)),
        // The server reports this number for a MAX column.
        SqlType::VarChar(None) | SqlType::NVarChar(None) | SqlType::VarBinary(None) => Some(8100),
        _ => None,
    };
    if let (Some(variable), Some(column)) = (length(to), length(from)) && variable < column {
        return Err(SqlError::new(426, 16, 1, format!(
            "The length {variable} of the receiving variable is less than the length {column} of the column '{name}'.")));
    }
    let loses = match (from, to) {
        (SqlType::Decimal { precision: p, scale: s }, SqlType::Decimal { precision: vp, scale: vs })
        | (SqlType::Numeric { precision: p, scale: s }, SqlType::Numeric { precision: vp, scale: vs }) =>
            vs < s || vp - vs < p - s,
        (SqlType::DateTime2(s), SqlType::DateTime2(vs)) | (SqlType::Time(s), SqlType::Time(vs))
        | (SqlType::DateTimeOffset(s), SqlType::DateTimeOffset(vs)) => vs < s,
        _ => false,
    };
    if loses {
        return Err(SqlError::new(4187, 16, 1, format!(
            "Data type {} of receiving variable cannot store all values of the data type {} of column '{name}' without data loss.",
            to.sql_server_name(), from.sql_server_name())));
    }
    Ok(())
}

struct SetTarget<'a> {
    meta: &'a TableMeta,
    /// The names in a truncation error.
    schema: &'a str,
    name: &'a str,
    encrypted: std::collections::HashSet<String>,
}

/// The rows that an UPDATE reads.
struct UpdateRows<'a> {
    prefix: &'a str,
    /// Qualifies the key of the target.
    row: &'a str,
    /// The target and every other relation.
    from: &'a str,
    /// Empty, or starts with WHERE.
    filter: &'a str,
}

/// The new values of an UPDATE, in SET-list order.
struct SetList<'a> {
    stmt: &'a UpdateStmt,
    columns: Vec<String>,
    values: Vec<String>,
    steps: Vec<String>,
    variables: Vec<(String, SqlType)>,
    /// The slot that holds the value of a column shared with a variable.
    shared: HashMap<String, usize>,
}

impl<'a> SetList<'a> {
    fn bind(
        stmt: &'a UpdateStmt, running: bool, into: &SetTarget<'_>, scope: &[ScopeColumn], ctx: &mut BindContext<'_>,
        column: impl Fn(&str) -> Option<ColumnCatalogMeta>,
    ) -> Result<Self, SqlError> {
        ctx.clause = Clause::Set;
        let mut list = Self {
            stmt, columns: Vec::new(), values: Vec::new(), steps: Vec::new(), variables: Vec::new(), shared: HashMap::new(),
        };
        let resolve = |name: &str| {
            let meta = column(name).ok_or_else(|| SqlError::invalid_column(name))?;
            meta.validate_update()?;
            Ok::<_, SqlError>(meta)
        };
        let assign = |expr: &Expr, meta: &ColumnCatalogMeta, ctx: &mut BindContext<'_>| {
            if matches!(expr, Expr::Default) {
                return Ok(column_default(meta, into.meta, ctx)?.unwrap_or_else(|| "NULL".to_owned()));
            }
            if into.encrypted.contains(&meta.name.to_ascii_lowercase()) {
                return Ok(lower_expr(expr, ctx, scope)?.sql);
            }
            let value = normalize_literal_for_column(expr, &meta.sql_type, ctx, scope)?;
            checked_assignment(value, &meta.sql_type, into.schema, into.name, &meta.name, ctx)
        };
        if running {
            let mut slots = HashMap::new();
            for v in &stmt.var_assignments {
                let (ty, _) = ctx.resolve_var(&v.name)?;
                let key = v.name.to_ascii_lowercase();
                if !slots.contains_key(&key) {
                    slots.insert(key.clone(), list.variables.len());
                    list.variables.push((key, ty));
                }
            }
            ctx.running = Some(slots.clone());
            for v in &stmt.var_assignments {
                let slot = slots[&v.name.to_ascii_lowercase()];
                let ty = list.variables[slot].1.clone();
                let value = if let Some(name) = &v.column {
                    if let Some(prefix) = &v.prefix {
                        return Err(SqlError::new(107, 15, 1, format!(
                            "The column prefix '{prefix}' does not match with a table name or alias name used in the query.")));
                    }
                    let meta = resolve(name)?;
                    check_shared_type(&ty, &meta)?;
                    let shared = list.variables.len() + list.shared.len();
                    list.shared.insert(meta.name.to_ascii_lowercase(), shared);
                    let value = assign(&v.value, &meta, ctx)?;
                    let stored = crate::expr::BoundExpr { sql: value, sql_type: meta.sql_type.clone(), nullable: true };
                    format!("tsql_running_set({shared}, {})", variable_value(stored, &ty, ctx)?)
                } else {
                    let value = normalize_literal_for_column(&v.value, &ty, ctx, scope)?;
                    variable_value(value, &ty, ctx)?
                };
                list.steps.push(format!("tsql_running_set({slot}, {value})"));
            }
        }
        for (name, expr) in &stmt.assignments {
            let meta = resolve(name)?;
            let value = match list.shared.get(&meta.name.to_ascii_lowercase()) {
                Some(slot) => format!("tsql_running({slot}, NULL)"),
                None => assign(expr, &meta, ctx)?,
            };
            list.columns.push(sqlite_ident(&meta.name));
            list.values.push(value);
        }
        ctx.running = None;
        ctx.clause = Clause::Select;
        Ok(list)
    }

    fn sql(&self) -> String {
        self.columns.iter().zip(&self.values).map(|(c, v)| format!("{c} = {v}")).collect::<Vec<_>>().join(", ")
    }

    fn plan(
        self, rows: &UpdateRows<'_>, target_sql: String, target: TableMeta, ctx: BindContext<'_>,
    ) -> Result<RunningUpdate, SqlError> {
        let UpdateRows { prefix, row, from, filter } = rows;
        debug_assert!(!self.stmt.var_assignments.is_empty());
        let key = target.storage_rowid()?;
        // SQLite evaluates result columns from left to right.
        let list = std::iter::once(format!("{row}.{key}")).chain(self.steps.iter().cloned()).chain(self.values.iter().cloned())
            .collect::<Vec<_>>().join(", ");
        Ok(RunningUpdate {
            sql: format!("{prefix}SELECT {list} FROM {from}{filter}"),
            params: ctx.params,
            target,
            key,
            target_sql,
            slots: self.variables.len() + self.shared.len(),
            columns: self.columns,
            steps: self.steps.len(),
            variables: self.variables,
        })
    }
}

/// A variable in an UPDATE rejects a value that is too long. SET truncates it.
fn variable_value(value: crate::expr::BoundExpr, ty: &SqlType, ctx: &mut BindContext<'_>) -> Result<String, SqlError> {
    let state = if matches!(ty, SqlType::Binary(_) | SqlType::VarBinary(_)) { 11 } else { 14 };
    assignment_sql(value, ty, "", "", -state, ctx)
}

fn bind_update_rows(
    stmt: &UpdateStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
    running: Option<&mut Option<RunningUpdate>>,
) -> Result<BoundWrite, SqlError> {
    validate_write_columns(stmt.assignments.iter().map(|(name, _)| name))?;
    let mut ctx = BindContext::new(conn, vars);
    ctx.mark_storage_statement();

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
            return Err(SqlError::invalid_syntax("CTE target is not updatable."));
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
        let set_target = SetTarget {
            meta: &base_meta, schema: "dbo", name: &base_meta.table_name, encrypted: Default::default(),
        };
        let sets = SetList::bind(stmt, running.is_some(), &set_target, &scope, &mut ctx,
            |name| resolve_base_col_for_alias(cte_q, name, &base_meta, &target_cte.columns).cloned())?;
        let from = from_list.join(", ");
        let filter = derived_update_filter(stmt, &base_meta, &cte_qual, &from, &scope, &mut ctx)?;
        if let Some(plan) = running {
            let source = format!("{from}, {base_phys} AS \"__tgt\"");
            *plan = Some(sets.plan(&UpdateRows {
                prefix: &cte_prefix, row: "\"__tgt\"", from: &source, filter: &format!(" WHERE {filter}"),
            }, base_phys, base_meta, ctx)?);
            return Ok(BoundWrite::default());
        }
        let mut sql = format!(
            "{cte_prefix}UPDATE {base_phys} AS \"__tgt\" SET {} FROM {from} WHERE {filter}",
            sets.sql()
        );
        let mut output_into = None;
        let output_columns = if let Some(out) = &stmt.output {
            let (ret_sql, ret_cols) = lower_output_clause(out, base_meta.object_id, &base_meta.columns, DmlOutputKind::Update, Some(&cte_qual), &mut ctx)?;
            if let Some((obj, names)) = &out.into_table {
                output_into = Some(bind_output_into(obj, names, &ret_cols, conn, vars)?);
            }
            sql.push_str(&format!(" RETURNING {ret_sql}"));
            ret_cols
        } else {
            Vec::new()
        };
        return Ok(BoundWrite {
            single_input: None,
            sql,
            params: ctx.params,
        param_origins: ctx.param_origins,
        has_volatile_sysvar: ctx.has_volatile_sysvar,
            output_columns,
            output_into: output_into.map(Box::new),
            assignments_fit: false,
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
            let set_target = SetTarget {
                meta: &base_meta, schema: "dbo", name: &base_meta.table_name, encrypted: Default::default(),
            };
            let sets = SetList::bind(stmt, running.is_some(), &set_target, &scope, &mut ctx,
                |name| resolve_base_col_for_alias(vq, name, &base_meta, &cv.columns).cloned())?;
            let from = from_list.join(", ");
            let filter = derived_update_filter(stmt, &base_meta, &view_qual, &from, &scope, &mut ctx)?;
            if let Some(plan) = running {
                let source = format!("{from}, {base_phys} AS \"__tgt\"");
                *plan = Some(sets.plan(&UpdateRows {
                prefix: &cte_prefix, row: "\"__tgt\"", from: &source, filter: &format!(" WHERE {filter}"),
            }, base_phys, base_meta, ctx)?);
                return Ok(BoundWrite::default());
            }
            let sql = format!(
                "{cte_prefix}UPDATE {base_phys} AS \"__tgt\" SET {} FROM {from} WHERE {filter}",
                sets.sql()
            );
            return Ok(BoundWrite {
                single_input: None,
                sql,
                params: ctx.params,
        param_origins: ctx.param_origins,
        has_volatile_sysvar: ctx.has_volatile_sysvar,
                output_columns: Vec::new(),
                output_into: None,
                assignments_fit: false,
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
        // UPDATE and DELETE predicates need the target's declared comparison
        // domain just like SELECT, including when TOP introduces a subquery.
        ctx.table_aliases.push((target_qual.clone(), target_meta.clone()));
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

        let find = |name: &str| cols.iter().find(|c| c.name.eq_ignore_ascii_case(name)).cloned();
        let set_target = SetTarget {
            meta: &target_meta,
            schema: stmt.target.schema_name().unwrap_or("dbo"),
            name: stmt.target.table_name(),
            encrypted: enc_cols.keys().cloned().collect(),
        };
        let sets = SetList::bind(stmt, running.is_some(), &set_target, &scope, &mut ctx, find)?;

        let target_oid = target_meta.object_id;
        let rls_conds = collect_rls_predicates(&[(Some(target_qual.clone()), target_meta.clone())], &scope, &mut ctx)?;

        let mut sql = format!("{cte_prefix}UPDATE {phys} SET {}", sets.sql());
        let filter_start = sql.len();
        let rc = ctx.vars.rowcount_limit();
        if stmt.top.is_some() || rc > 0 {
            let key = pockettsql_catalog::schema::storage_rowid(cols.iter().map(|c| c.name.as_str()))?;
            let mut sub = format!("SELECT {key} FROM {phys}");
            let mut sub_where = Vec::new();
            if let Some(w) = &stmt.where_clause {
                let bw = lower_in(Clause::Where, w, &mut ctx, &scope)?;
                sub_where.push(bw.sql);
            }
            sub_where.extend(rls_conds);
            if !sub_where.is_empty() {
                sub.push_str(&format!(" WHERE {}", sub_where.join(" AND ")));
            }
            let sub = limit_targets(sub, stmt.top.as_ref(), &mut ctx)?;
            sql.push_str(&format!(" WHERE {key} IN ({sub})"));
        } else {
            let mut w_parts = Vec::new();
            if let Some(w) = &stmt.where_clause {
                let bw = lower_in(Clause::Where, w, &mut ctx, &scope)?;
                w_parts.push(bw.sql);
            }
            w_parts.extend(rls_conds);
            if !w_parts.is_empty() {
                sql.push_str(&format!(" WHERE {}", w_parts.join(" AND ")));
            }
        }

        if let Some(plan) = running {
            let source = format!("{phys} /*order*/");
            *plan = Some(sets.plan(&UpdateRows {
                prefix: &cte_prefix, row: &phys, from: &source, filter: &sql[filter_start..],
            }, phys.clone(), target_meta, ctx)?);
            return Ok(BoundWrite::default());
        }

        let mut output_into = None;
        let output_columns = if let Some(out) = &stmt.output {
            let (ret_sql, ret_cols) = lower_output_clause(out, target_oid, &cols, DmlOutputKind::Update, Some(&target_qual), &mut ctx)?;
            if let Some((obj, names)) = &out.into_table {
                output_into = Some(bind_output_into(obj, names, &ret_cols, conn, vars)?);
            }
            sql.push_str(&format!(" RETURNING {ret_sql}"));
            ret_cols
        } else {
            Vec::new()
        };

        return Ok(BoundWrite {
            single_input: None,
            sql,
            params: ctx.params,
        param_origins: ctx.param_origins,
        has_volatile_sysvar: ctx.has_volatile_sysvar,
            output_columns,
            output_into: output_into.map(Box::new),
            assignments_fit: enc_cols.is_empty() && stmt.assignments.iter().all(|(name,e)|
                cols.iter().any(|c| c.name.eq_ignore_ascii_case(name) && fits_literal(e,c))),
            track_identity: false,
        });
    }

    // Multi-table UPDATE ... FROM ... [JOIN ...]
    let aliases_start = ctx.table_aliases.len();
    let (target_phys, target_oid, target_cols, target_qual, other_from_sqls, join_conds, scope) =
        resolve_multi_table_target(&stmt.target, &stmt.from, &mut ctx)?;
    let local_rls_aliases: Vec<(Option<String>, TableMeta)> = ctx.table_aliases[aliases_start..]
        .iter()
        .map(|(q, m)| (Some(q.clone()), m.clone()))
        .collect();

    let target_meta = local_rls_aliases.iter().map(|(_, m)| m).find(|m| m.object_id == target_oid).cloned()
        .ok_or_else(|| SqlError::invalid_object(&stmt.target.display()))?;
    let find = |name: &str| target_cols.iter().find(|c| c.name.eq_ignore_ascii_case(name)).cloned();
    let set_target = SetTarget {
        meta: &target_meta,
        schema: stmt.target.schema_name().unwrap_or("dbo"),
        name: stmt.target.table_name(),
        encrypted: Default::default(),
    };
    let sets = SetList::bind(stmt, running.is_some(), &set_target, &scope, &mut ctx, find)?;

    let mut sql = format!(
        "{cte_prefix}UPDATE {target_phys} AS {} SET {}",
        sqlite_ident(&target_qual),
        sets.sql()
    );
    if !other_from_sqls.is_empty() {
        sql.push_str(&format!(" FROM {}", other_from_sqls.join(", ")));
    }
    let filter_start = sql.len();
    let mut where_parts = join_conds;
    if let Some(w) = &stmt.where_clause {
        where_parts.push(lower_in(Clause::Where, w, &mut ctx, &scope)?.sql);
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
        let key = pockettsql_catalog::schema::storage_rowid(target_cols.iter().map(|c| c.name.as_str()))?;
        let target = format!("{}.{key}", sqlite_ident(&target_qual));
        let mut sub = format!("SELECT DISTINCT {target} FROM {sub_from}");
        if !where_parts.is_empty() {
            sub.push_str(&format!(" WHERE {}", where_parts.join(" AND ")));
        }
        let sub = limit_targets(sub, stmt.top.as_ref(), &mut ctx)?;
        sql.push_str(if where_parts.is_empty() { " WHERE " } else { " AND " });
        sql.push_str(&format!("{target} IN ({sub})"));
    }

    if let Some(plan) = running {
        let row = sqlite_ident(&target_qual);
        let mut source = format!("{target_phys} AS {row}");
        if other_from_sqls.is_empty() {
            source.push_str(" /*order*/");
        } else {
            source.push_str(&format!(", {}", other_from_sqls.join(", ")));
        }
        *plan = Some(sets.plan(&UpdateRows {
            prefix: &cte_prefix, row: &row, from: &source, filter: &sql[filter_start..],
        }, target_phys, target_meta, ctx)?);
        return Ok(BoundWrite::default());
    }

    let mut output_into = None;
    let output_columns = if let Some(out) = &stmt.output {
        let (ret_sql, ret_cols) = lower_output_clause(out, target_oid, &target_cols, DmlOutputKind::Update, Some(&target_qual), &mut ctx)?;
        if let Some((obj, names)) = &out.into_table {
            output_into = Some(bind_output_into(obj, names, &ret_cols, conn, vars)?);
        }
        sql.push_str(&format!(" RETURNING {ret_sql}"));
        ret_cols
    } else {
        Vec::new()
    };

    Ok(BoundWrite {
        single_input: None,
        sql,
        params: ctx.params,
        param_origins: ctx.param_origins,
        has_volatile_sysvar: ctx.has_volatile_sysvar,
        output_columns,
        output_into: output_into.map(Box::new),
        assignments_fit: false,
        track_identity: false,
    })
}

pub fn bind_delete(
    stmt: &DeleteStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<BoundWrite, SqlError> {
    let mut ctx = BindContext::new(conn, vars);
    ctx.mark_storage_statement();

    if stmt.target.parts.len() == 1
        && let Some(cte_idx) = stmt
            .ctes
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(stmt.target.table_name()))
    {
        let _ = lower_ctes_into_prefix(&stmt.ctes[..cte_idx], None, &mut ctx)?;
        let target_cte = &stmt.ctes[cte_idx];
        let SetExpr::Query(cte_q) = &target_cte.query.body else {
            return Err(SqlError::invalid_syntax("CTE target is not updatable."));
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
        let mut sub = format!("SELECT DISTINCT {}.\"__tgt_rowid\" FROM {}", sqlite_ident(&cte_qual), sub_from.join(", "));
        if let Some(w) = &stmt.where_clause {
            sub.push_str(&format!(" WHERE {}", lower_in(Clause::Where, w, &mut ctx, &scope)?.sql));
        }
        let key = base_meta.storage_rowid()?;
        let sub = limit_targets(sub, stmt.top.as_ref(), &mut ctx)?;
        let mut sql = format!("{cte_prefix}DELETE FROM {base_phys} WHERE {key} IN ({sub})");
        let mut output_into = None;
        let output_columns = if let Some(out) = &stmt.output {
            let (ret_sql, ret_cols) = lower_output_clause(out, base_meta.object_id, &base_meta.columns, DmlOutputKind::Delete, Some(&cte_qual), &mut ctx)?;
            if let Some((obj, names)) = &out.into_table {
                output_into = Some(bind_output_into(obj, names, &ret_cols, conn, vars)?);
            }
            sql.push_str(&format!(" RETURNING {ret_sql}"));
            ret_cols
        } else {
            Vec::new()
        };
        return Ok(BoundWrite {
            single_input: None,
            sql,
            params: ctx.params,
        param_origins: ctx.param_origins,
        has_volatile_sysvar: ctx.has_volatile_sysvar,
            output_columns,
            output_into: output_into.map(Box::new),
            assignments_fit: false,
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
            let mut sub_from = vec![format!("({}) AS {}", view_bound.sql, sqlite_ident(&view_qual))];
            for tref in &stmt.from {
                let (fs, sc) = lower_table_ref(tref, &mut ctx, &[])?;
                sub_from.push(fs);
                scope.extend(sc);
            }
            let mut sub = format!("SELECT DISTINCT {}.\"__tgt_rowid\" FROM {}", sqlite_ident(&view_qual), sub_from.join(", "));
            if let Some(w) = &stmt.where_clause {
                sub.push_str(&format!(" WHERE {}", lower_in(Clause::Where, w, &mut ctx, &scope)?.sql));
            }
            let key = base_meta.storage_rowid()?;
            let sub = limit_targets(sub, stmt.top.as_ref(), &mut ctx)?;
            let sql = format!("{cte_prefix}DELETE FROM {base_phys} WHERE {key} IN ({sub})");
            return Ok(BoundWrite {
                single_input: None,
                sql,
                params: ctx.params,
        param_origins: ctx.param_origins,
        has_volatile_sysvar: ctx.has_volatile_sysvar,
                output_columns: Vec::new(),
                output_into: None,
                assignments_fit: false,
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
        // UPDATE and DELETE predicates need the target's declared comparison
        // domain just like SELECT, including when TOP introduces a subquery.
        ctx.table_aliases.push((target_qual.clone(), target_meta.clone()));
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

        let target_oid = target_meta.object_id;
        let rls_conds = collect_rls_predicates(&[(Some(target_qual.clone()), target_meta)], &scope, &mut ctx)?;
        let mut sql = format!("{cte_prefix}DELETE FROM {phys}");
        let rc = ctx.vars.rowcount_limit();
        if stmt.top.is_some() || rc > 0 {
            let key = pockettsql_catalog::schema::storage_rowid(cols.iter().map(|c| c.name.as_str()))?;
            let mut sub = format!("SELECT {key} FROM {phys}");
            let mut sub_where = Vec::new();
            if let Some(w) = &stmt.where_clause {
                let bw = lower_in(Clause::Where, w, &mut ctx, &scope)?;
                sub_where.push(bw.sql);
            }
            sub_where.extend(rls_conds);
            if !sub_where.is_empty() {
                sub.push_str(&format!(" WHERE {}", sub_where.join(" AND ")));
            }
            let sub = limit_targets(sub, stmt.top.as_ref(), &mut ctx)?;
            sql.push_str(&format!(" WHERE {key} IN ({sub})"));
        } else {
            let mut w_parts = Vec::new();
            if let Some(w) = &stmt.where_clause {
                let bw = lower_in(Clause::Where, w, &mut ctx, &scope)?;
                w_parts.push(bw.sql);
            }
            w_parts.extend(rls_conds);
            if !w_parts.is_empty() {
                sql.push_str(&format!(" WHERE {}", w_parts.join(" AND ")));
            }
        }

        let mut output_into = None;
        let output_columns = if let Some(out) = &stmt.output {
            let (ret_sql, ret_cols) = lower_output_clause(out, target_oid, &cols, DmlOutputKind::Delete, Some(&target_qual), &mut ctx)?;
            if let Some((obj, names)) = &out.into_table {
                output_into = Some(bind_output_into(obj, names, &ret_cols, conn, vars)?);
            }
            sql.push_str(&format!(" RETURNING {ret_sql}"));
            ret_cols
        } else {
            Vec::new()
        };

        return Ok(BoundWrite {
            single_input: None,
            sql,
            params: ctx.params,
        param_origins: ctx.param_origins,
        has_volatile_sysvar: ctx.has_volatile_sysvar,
            output_columns,
            output_into: output_into.map(Box::new),
            assignments_fit: false,
            track_identity: false,
        });
    }

    // Multi-table DELETE alias FROM ... [JOIN ...]
    let (target_phys, target_oid, target_cols, target_qual, _, _, _) =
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
    let key = pockettsql_catalog::schema::storage_rowid(target_cols.iter().map(|c| c.name.as_str()))?;
    let mut sub = format!(
        "SELECT DISTINCT {}.{key} FROM {}",
        sqlite_ident(&target_qual),
        from_sqls.join(", ")
    );
    let mut sub_where = Vec::new();
    if let Some(w) = &stmt.where_clause {
        let bw = lower_in(Clause::Where, w, &mut ctx, &scope)?;
        sub_where.push(bw.sql);
    }
    sub_where.extend(collect_rls_predicates(&local_rls_aliases, &scope, &mut ctx)?);
    if !sub_where.is_empty() {
        sub.push_str(&format!(" WHERE {}", sub_where.join(" AND ")));
    }
    let sub = limit_targets(sub, stmt.top.as_ref(), &mut ctx)?;
    let mut sql = format!("{cte_prefix}DELETE FROM {target_phys} WHERE {key} IN ({sub})");
    let mut output_into = None;
    let output_columns = if let Some(out) = &stmt.output {
        let (ret_sql, ret_cols) = lower_output_clause(out, target_oid, &target_cols, DmlOutputKind::Delete, Some(&target_qual), &mut ctx)?;
        if let Some((obj, names)) = &out.into_table {
            output_into = Some(bind_output_into(obj, names, &ret_cols, conn, vars)?);
        }
        sql.push_str(&format!(" RETURNING {ret_sql}"));
        ret_cols
    } else {
        Vec::new()
    };

    Ok(BoundWrite {
        single_input: None,
        sql,
        params: ctx.params,
        param_origins: ctx.param_origins,
        has_volatile_sysvar: ctx.has_volatile_sysvar,
        output_columns,
        output_into: output_into.map(Box::new),
        assignments_fit: false,
        track_identity: false,
    })
}

// Count and limit the same eligible target keys, after joins, security
// predicates and deduplication. Never rebind a predicate just to count it.
fn limit_targets(source: String, top: Option<&TopClause>, ctx: &mut BindContext<'_>) -> Result<String, SqlError> {
    let rc = ctx.vars.rowcount_limit();
    let Some(top) = top else {
        return Ok(if rc > 0 { format!("{source} LIMIT {rc}") } else { source });
    };
    let raw = lower_in(Clause::Top, &top.expr, ctx, &[])?.sql;
    let (source, limit) = if top.percent {
        let name = private_cte_name("__pql_keys", &source);
        (format!("WITH {name}(k) AS MATERIALIZED ({source}) SELECT k FROM {name}"),
         format!("(SELECT tsql_top_limit({raw}, COUNT(*)) FROM {name})"))
    } else {
        (source, format!("tsql_top_limit({raw})"))
    };
    let limit = if rc > 0 { format!("MIN({limit}, {rc})") } else { limit };
    Ok(format!("{source} LIMIT {limit}"))
}

type MultiTargetResolved = (
    String,
    i64,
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
    let mut found_target: Option<(String, i64, Vec<ColumnCatalogMeta>, String)> = None;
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
                let oid = meta.object_id;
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
                found_target = Some((phys, oid, cols, qual.to_string()));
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
                    let oid = meta.object_id;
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
                    found_target = Some((phys, oid, cols, qual.to_string()));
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

    if let Some((phys, oid, cols, qual)) = found_target {
        return Ok((phys, oid, cols, qual, other_froms, join_conds, scope));
    }

    // Fallback: target table wasn't listed inside FROM, resolve target directly
    let (phys, cols, meta_opt) = ctx.resolve_table_or_view(target)?;
    let oid = meta_opt.ok_or_else(|| SqlError::invalid_object(&target.display()))?.object_id;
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
    Ok((phys, oid, cols, qual, other_froms, join_conds, scope))
}

#[derive(Clone, Copy)]
enum DmlOutputKind {
    Insert,
    Update,
    Delete,
}

fn lower_output_clause(
    out: &OutputClause,
    target_oid: i64,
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
                if let SelectItem::QualifiedWildcard(q) = item
                    && !scope.iter().any(|c| c.qualifier.as_deref().is_some_and(|name| name.eq_ignore_ascii_case(q.table_name())))
                {
                    return Err(SqlError::new(4104, 16, 1, format!("Cannot bind '{}.*'.", q.display())));
                }
                ctx.vars.check_output_read(target_oid)?;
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
                let previous = ctx.output_object.replace(target_oid);
                let result = lower_expr(expr, ctx, &scope);
                ctx.output_object = previous;
                let be = result?;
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

pub fn checked_assignment(
    input: crate::expr::BoundExpr,
    col_type: &SqlType,
    schema_name: &str,
    table_name: &str,
    col_name: &str,
    ctx: &mut BindContext<'_>,
) -> Result<String, SqlError> {
    let level = ctx.vars.compat_level();
    assignment_sql(input, col_type, &format!("{schema_name}.{table_name}"), col_name, level, ctx)
}

fn assignment_sql(
    input: crate::expr::BoundExpr, col_type: &SqlType, table: &str, col_name: &str, compat: i32, ctx: &mut BindContext<'_>,
) -> Result<String, SqlError> {
    if *col_type == SqlType::SqlVariant {
        return crate::expr::pack_variant(ctx, &input.sql_type, &input.sql, false);
    }
    let expr_sql = input.sql;
    let source = &input.sql_type;
    if *source == SqlType::SqlVariant {
        return Err(SqlError::implicit_variant(col_type.sql_server_name()));
    }
    source.validate_assignment_pair(col_type)?;
    if col_type.is_numeric() || (col_type.is_datetime() && source != col_type)
        || (*col_type == SqlType::UniqueIdentifier && source != col_type)
        || (col_type.is_string() && source.renders_as_text())
        || (matches!(col_type, SqlType::Binary(_) | SqlType::VarBinary(_))
            && pockettsql_types::convert::applies(source, col_type))
    {
        let spec = col_type.serialize_spec();
        let hint = crate::expr::conversion_source(source, col_type);
        return Ok(format!("tsql_convert('{spec}', {expr_sql}, 0, 0{hint})"));
    }
    match col_type {
        SqlType::Binary(n) => {
            let stbl_idx = ctx.push_param(SqlValue::String(table.to_owned()));
            let col_idx = ctx.push_param(SqlValue::String(col_name.to_string()));
            return Ok(format!(
                "tsql_check_bin_len({expr_sql}, {}, 1, ?{stbl_idx}, ?{col_idx}, {compat})",
                *n
            ));
        }
        SqlType::VarBinary(Some(n)) => {
            let stbl_idx = ctx.push_param(SqlValue::String(table.to_owned()));
            let col_idx = ctx.push_param(SqlValue::String(col_name.to_string()));
            return Ok(format!(
                "tsql_check_bin_len({expr_sql}, {}, 0, ?{stbl_idx}, ?{col_idx}, {compat})",
                *n
            ));
        }
        _ => {}
    }
    let (max_len, fixed_char_len) = match col_type {
        SqlType::Char(n) | SqlType::NChar(n) => (Some(*n as i64), Some(*n as i64)),
        SqlType::VarChar(Some(n)) | SqlType::NVarChar(Some(n)) => (Some(*n as i64), None),
        _ => (None, None),
    };
    let Some(limit) = max_len else {
        return Ok(expr_sql);
    };
    let stbl_idx = ctx.push_param(SqlValue::String(table.to_owned()));
    let col_idx = ctx.push_param(SqlValue::String(col_name.to_string()));
    let unicode = i32::from(matches!(col_type, SqlType::NChar(_) | SqlType::NVarChar(_)));
    let fixed = i32::from(fixed_char_len.is_some());
    Ok(format!("tsql_check_str_len({expr_sql}, {limit}, ?{stbl_idx}, ?{col_idx}, {compat}, {unicode}, {fixed})"))
}

pub(super) fn set_expr_references_name(se: &SetExpr, target: &str) -> bool {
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

// Materialized rows from OUTPUT INTO and INSERT EXEC use a separate parameter
// namespace so diagnostics cannot shift placeholders in the source statement.
pub fn bind_output_into(
    obj: &ObjectName,
    names: &[String],
    source: &[ColumnMeta],
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<BoundOutputInto, SqlError> {
    validate_write_columns(names.iter())?;
    let ctx = BindContext::new(conn, vars);
    let synonym = ctx.resolve_synonym_target(obj)?;
    let dest = synonym.as_ref().unwrap_or(obj);
    let view_error = || SqlError::new(330, 15, 1,
        format!("OUTPUT INTO target '{}' cannot be a view or common table expression.", obj.display()));
    let (phys, _, meta) = match ctx.resolve_table_or_view(dest) {
        Ok(resolved) => resolved,
        Err(e) if e.number == 208 && ctx.find_module_cached(dest.schema_name().unwrap_or("dbo"),
            dest.table_name(), Some("V"))?.is_some() => return Err(view_error()),
        Err(e) => return Err(e),
    };
    let meta = meta.ok_or_else(view_error)?;
    vars.check_output_destination(dest, &meta, names)?;
    bind_row_assignment(obj, names, source, &meta, Some(&phys), ctx, RowSource::Output)
}

pub fn bind_row_insert(
    obj: &ObjectName,
    names: &[String],
    source: &[ColumnMeta],
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<BoundOutputInto, SqlError> {
    validate_write_columns(names.iter())?;
    let ctx = BindContext::new(conn, vars);
    let (phys, _, meta) = ctx.resolve_table_or_view(obj)?;
    let meta = meta.ok_or_else(|| SqlError::invalid_object(&obj.display()))?;
    bind_row_assignment(obj, names, source, &meta, Some(&phys), ctx, RowSource::Procedure)
}

/// Bulk column lists are already expanded. An empty list after removing
/// an ignored identity means DEFAULT VALUES, not all writable columns.
pub fn bind_bulk_rows(
    obj: &ObjectName, names: &[String], source: &[ColumnMeta], meta: &TableMeta,
    conn: &Connection, vars: &dyn SessionVarsView, keep_nulls: bool,
) -> Result<BoundOutputInto, SqlError> {
    validate_write_columns(names.iter())?;
    let physical = crate::lower::sqlite_table_ref(&meta.physical_name);
    bind_row_assignment(obj, names, source, meta, Some(&physical), BindContext::new(conn, vars), RowSource::Bulk { keep_nulls })
}

pub fn bind_row_transition(
    stmt: &InsertStmt, meta: &TableMeta, source: &[ColumnMeta], conn: &Connection, vars: &dyn SessionVarsView,
) -> Result<BoundOutputInto, SqlError> {
    validate_write_columns(stmt.columns.iter())?;
    bind_row_assignment(&stmt.table, &stmt.columns, source, meta, None, BindContext::new(conn, vars), RowSource::Procedure)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RowSource {
    Output,
    Procedure,
    Bulk { keep_nulls: bool },
}

fn wrong_value_count(stmt: &InsertStmt, meta: &TableMeta, count: usize) -> SqlError {
    let writable = meta.columns.iter().filter(|c| !c.is_computed).count();
    if stmt.columns.is_empty() && count == writable && meta.columns.iter().any(|c| c.is_identity) {
        return SqlError::new(8101, 16, 1, format!(
            "An explicit value for the identity column in table '{}' can only be specified when a column list is used and IDENTITY_INSERT is ON.",
            stmt.table.display()));
    }
    SqlError::new(213, 16, 1, "Column name or number of supplied values does not match table definition.")
}

fn bind_row_assignment(
    obj: &ObjectName, names: &[String], source: &[ColumnMeta], meta: &TableMeta,
    physical: Option<&str>, mut ctx: BindContext<'_>, origin: RowSource,
) -> Result<BoundOutputInto, SqlError> {
    let columns = &meta.columns;
    let targets: Vec<_> = if names.is_empty() && !matches!(origin, RowSource::Bulk { .. }) {
        columns.iter().filter(|c| !c.is_computed && !c.is_identity && c.sql_type != SqlType::RowVersion).collect()
    } else {
        names.iter().map(|name| columns.iter().find(|c| c.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| SqlError::invalid_column(name))).collect::<Result<_, _>>()?
    };
    if targets.len() != source.len() {
        let state = if origin == RowSource::Procedure { 7 } else { 1 };
        return Err(SqlError::new(213, 16, state, "Column name or number of supplied values does not match table definition."));
    }
    let width = source.len();
    for _ in 0..width { ctx.push_param(SqlValue::Null); }
    let mut values = Vec::with_capacity(width);
    let mut fields = Vec::with_capacity(width);
    for (i, (col, src)) in targets.iter().zip(source).enumerate() {
        col.validate_insert_value(false)?;
        fields.push(sqlite_ident(&col.name));
        let expr = crate::expr::BoundExpr {
            sql: format!("?{}", i + 1),
            sql_type: src.sql_type.clone(),
            nullable: src.nullable,
        };
        let assigned = checked_assignment(expr, &col.sql_type, obj.schema_name().unwrap_or("dbo"),
            obj.table_name(), &col.name, &mut ctx)?;
        if matches!(origin, RowSource::Bulk { keep_nulls: false })
            && let Some(default) = column_default(col, meta, &mut ctx)?
        {
            values.push(format!("CASE WHEN ?{} IS NULL THEN {default} ELSE {assigned} END", i + 1));
        } else {
            values.push(assigned);
        }
    }
    let mut projected = targets;
    for col in columns {
        if !col.is_identity && !col.is_computed && !projected.iter().any(|t| t.name == col.name)
            && let Some(default) = column_default(col, meta, &mut ctx)?
        {
            fields.push(sqlite_ident(&col.name));
            values.push(default);
            projected.push(col);
        }
    }
    let generated_identity = physical.and_then(|_| meta.custom_identity())
        .filter(|_| !projected.iter().any(|col| col.is_identity))
        .map(|id| Box::new((meta.object_id, id.clone())));
    // Generated values follow all diagnostics so source and length-check
    // parameters keep their original positions.
    if let Some((_, id)) = generated_identity.as_deref() {
        fields.push(sqlite_ident(&id.name));
        let value = crate::expr::BoundExpr {
            sql: format!("?{}", ctx.params.len() + 1), sql_type: SqlType::BigInt, nullable: false,
        };
        values.push(checked_assignment(value, &id.sql_type, &meta.schema_name, &meta.table_name, &id.name, &mut ctx)?);
    }
    let sql = if let Some(phys) = physical {
        if fields.is_empty() {
            format!("INSERT INTO {phys} DEFAULT VALUES")
        } else {
            format!("INSERT INTO {phys} ({}) VALUES ({})", fields.join(", "), values.join(", "))
        }
    } else {
        let projection = columns.iter().map(|c| {
            projected.iter().position(|t| t.name.eq_ignore_ascii_case(&c.name))
                .map_or("NULL", |i| values[i].as_str())
        }).collect::<Vec<_>>();
        format!("SELECT {}", projection.join(", "))
    };
    // Reuse the typed assignment projection only on constraint failure.
    // Values here are parameter references, never the source expressions.
    let diagnostic_input = if physical.is_some() && !values.is_empty()
        && projected.iter().all(|c| c.masking_function.is_none())
        && projected.len() == width
        && (!matches!(origin, RowSource::Bulk { keep_nulls: false })
            || projected.iter().all(|c| c.default_expr.is_none()))
        && ctx.table_crypto_map_cached(0, meta.object_id)?.is_empty()
    {
        let columns = projected.iter().copied().chain(generated_identity.as_deref().map(|(_, c)| c))
            .map(|c| (c.name.clone(), c.sql_type.clone())).collect();
        Some(Box::new(SingleInsertInput {
            object_id: meta.object_id, columns, sql: format!("SELECT {}", values.join(", ")),
        }))
    } else { None };
    Ok(BoundOutputInto {
        diagnostic_input,
        insert_flow: None,
        generates_identity: physical.is_some() && columns.iter().any(|c| c.is_identity)
            && !projected.iter().any(|c| c.is_identity),
        generated_identity,
        sql,
        width,
        diagnostics: ctx.params.split_off(width),
    })
}
