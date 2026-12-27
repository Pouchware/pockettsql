use pockettsql_types::type_pair;
use crate::expr::conversion_source;
use pockettsql_types::collation::Name;
use super::from::select_body_has_into;
use super::select::{collect_rls_predicates, lower_ctes_into_prefix};
use super::*;
use super::startup::{takes_no_row, takes_one_row};
use pockettsql_catalog::schema::HistoryWrite;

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
            if names.clone().take(i).any(|prior| prior.same_name(name)) {
                return Err(duplicate(name));
            }
        }
    } else {
        let mut seen = std::collections::HashSet::with_capacity(names.len());
        for name in names {
            if !seen.insert(name.name_key()) {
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
    let raw = RowLimit::from(top).check(&top.expr, lower_expr(&top.expr, ctx, &[])?)?;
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
    meta.accepts(HistoryWrite::Insert, || vars.current_database())?;
    let enc_cols = ctx.table_crypto_map_cached(0, meta.object_id)?;

    ctx.store_rows();
    ctx.startup.returns = stmt.output.is_some();
    let (source, target_cols) = lower_insert_source(stmt, &cols, meta, &enc_cols,
        explicit_ident.is_some(), &mut ctx)?;
    let source = source.map(|sql| super::unread::leave_out_of_write(sql, &mut ctx));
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
        if matches!(stmt.source, InsertSource::Select(_)) { ctx.startup.add_returned(&ret_sql) }
        returning = format!(" RETURNING {ret_sql}");
        ret_cols
    } else {
        Vec::new()
    };
    let mut insert_spool = None;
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
        let header = format!("{sql} ({fields})");
        if reads_relation {
            insert_spool = Some(Box::new(InsertSpool {
                header: header.clone(),
                source: projected.clone(),
                width: names.len().max(1),
                returning: returning.clone(),
            }));
        }
        sql = format!("{header} {projected}");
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

    let startup = if takes_no_row(stmt.top.as_ref()) || takes_one_row(stmt.top.as_ref()) { None } else { ctx.startup.finish(&ctx.params) };
    Ok(BoundWrite {
        startup,
        single_input,
        sql,
        params: ctx.params,
        param_origins: ctx.param_origins,
        has_volatile_sysvar: ctx.has_volatile_sysvar,
        output_columns,
        output_into: output_into.map(Box::new),
        assignments_fit: enc_cols.is_empty() && meta.period().is_none() && stmt.columns.is_empty()
            && target_cols.len() == cols.len()
            && matches!(&stmt.source, InsertSource::Values(rows) if rows.iter().all(|r|
                r.iter().zip(&target_cols).all(|(e,c)| fits_literal(e,c)))),
        track_identity,
        insert_spool,
    })
}

// Explicit DEFAULT, missing columns and bulk NULL substitution must
// resolve the same expression. Older catalogs stored Debug text, which is
// never executable. Recover the physical default or fail explicitly.
pub fn column_default(col: &ColumnCatalogMeta, meta: &TableMeta, ctx: &mut BindContext<'_>) -> Result<Option<String>, SqlError> {
    if let Some(end) = col.period {
        return Ok(Some(crate::ddl::period_default(end, &col.sql_type)));
    }
    let Some(def) = &col.default_expr else { return Ok(None) };
    bind_default_assignment(def, &col.name, &col.sql_type, col.code_page(), meta, ctx).map(Some)
}

pub(crate) fn bind_default_assignment(
    def: &str, name: &str, ty: &SqlType, page: u16, meta: &TableMeta, ctx: &mut BindContext<'_>,
) -> Result<String, SqlError> {
    let (sql_type, sql) = if let Some(seq) = def.strip_prefix("NEXT VALUE FOR ") {
        let (schema, name) = seq.split_once('.').unwrap_or(("dbo", seq));
        let name = ObjectName::from(vec![schema.to_owned(), name.to_owned()]);
        let value = crate::expr::next_value(&name, None, ctx, &[])?;
        (value.sql_type, value.sql)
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
    checked_assignment(input, ty, page, &meta.schema_name, &meta.table_name, name, ctx)
}

// Build the relation before choosing physical storage or INSTEAD OF
// transition rows. Both paths share inference, defaults and checked casts.
fn lower_insert_source(
    stmt: &InsertStmt,
    cols: &[ColumnCatalogMeta],
    meta: &TableMeta,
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
                !c.is_identity && !c.is_computed && !c.hidden
            })
            .cloned()
            .collect()
    } else {
        let mut resolved = Vec::with_capacity(stmt.columns.len());
        for cname in &stmt.columns {
            let found = cols
                .iter()
                .find(|c| c.name.same_name(cname))
                .ok_or_else(|| SqlError::invalid_column(cname))?;
            resolved.push(found.clone());
        }
        for c in cols {
            if !c.is_identity
                && !c.is_computed
                && !resolved.iter().any(|r| r.name.same_name(&c.name))
                && let Some(sql) = column_default(c, meta, ctx)?
            {
                omitted_defaults.push(sql);
                resolved.push(c.clone());
            }
        }
        resolved
    };

    let explicit_col_count = target_cols.len() - omitted_defaults.len();
    let default_sequences = ctx.sequences.len();
    if default_sequences > 0 && stmt.top.is_some() {
        return Err(SqlError::new(11740, 15, 1, "NEXT VALUE FOR function cannot be used in a default constraint if ROWCOUNT option has been set, or the query contains TOP or OFFSET."));
    }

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
            // The rows of a column share one type before the server converts them
            // for the table. This matters if different kinds of values stand there.
            let mixed: Vec<bool> = (0..explicit_col_count).map(|i| {
                let mut kinds = rows.iter().filter_map(|row| row.get(i))
                    .filter(|e| !matches!(e, Expr::Null | Expr::Default)).map(std::mem::discriminant);
                kinds.next().is_some_and(|first| kinds.any(|kind| kind != first))
            }).collect();
            // Single-row VALUES can use simple parameterization. Integer
            // operands then contribute INT precision even inside arithmetic.
            let previous = ctx.parameterized_integers;
            ctx.parameterized_integers = rows.len() == 1;
            let mut fields = Vec::with_capacity(rows.len());
            for (index, row) in rows.iter().enumerate() {
                ctx.value_row = if rows.len() > 1 { index as i64 + 1 } else { 0 };
                if row.len() != explicit_col_count {
                    return Err(wrong_value_count(stmt, meta, row.len()));
                }
                let mut vals = Vec::with_capacity(target_cols.len());
                for (i, (expr, col)) in row.iter().zip(&target_cols).enumerate() {
                    col.validate_insert_value(matches!(expr, Expr::Default), || meta.full_name(&ctx.vars.current_database()))?;
                    if col.sql_type == SqlType::RowVersion {
                        vals.push(Field::Ready("zeroblob(8)".into()));
                    } else if matches!(expr, Expr::Default) {
                        let sql = column_default(col, meta, ctx)?.unwrap_or_else(|| "NULL".into());
                        vals.push(Field::Ready(sql));
                    } else {
                        let is_enc = enc_cols.contains_key(&col.name.name_key());
                        if is_enc {
                            let be = lower_expr(expr, ctx, &[])?;
                            vals.push(Field::Ready(be.sql));
                        } else {
                            ctx.clause = Clause::Values;
                            let be = if mixed[i] {
                                lower_expr(expr, ctx, &[])
                            } else {
                                normalize_literal_for_column(expr, &col.sql_type, ctx, &[])
                            };
                            ctx.clause = Clause::Select;
                            let be = be?;
                            if common[i] != be.sql_type {
                                type_pair::check(type_pair::Operation::Branch, &common[i], &be.sql_type)?;
                            }
                            common[i] = crate::expr::widen_branch_type(common[i].clone(), &be.sql_type);
                            vals.push(Field::Typed(be));
                        }
                    }
                }
                fields.push(vals);
            }
            ctx.value_row = 0;
            let (defaults, written) = ctx.sequences.split_at(default_sequences);
            if rows.len() > 1 && written.iter().any(|(key, _)| defaults.iter().any(|(other, _)| other == key)) {
                return Err(SqlError::new(11731, 16, 1, "A column that uses a sequence object in the default constraint must be present in the target columns list, if the same sequence object appears in a row constructor."));
            }
            let mut row_sqls = Vec::with_capacity(rows.len());
            for row in fields {
                let mut vals = Vec::with_capacity(target_cols.len());
                for ((field, col), ty) in row.into_iter().zip(&target_cols).zip(&common) {
                    match field {
                        Field::Ready(raw) => vals.push(raw),
                        Field::Typed(mut be) => {
                            be.sql = if be.sql_type.is_string() && (ty.is_numeric() || ty.is_datetime()) {
                                format!("tsql_convert('{}', {}, 0, 0{})", ty.serialize_spec(), be.sql, conversion_source(&be.sql_type, ty))
                            } else {
                                crate::expr::branch_sql(be.sql, &be.sql_type, ty)
                            };
                            be.sql_type = ty.clone();
                            let nullable = be.nullable;
                            let value = checked_assignment(
                                be, &col.sql_type, col.code_page(),
                                stmt.table.schema_name().unwrap_or("dbo"),
                                stmt.table.table_name(), &col.name, ctx,
                            )?;
                            vals.push(required_value(value, nullable, col, meta, ctx));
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
            // SQLite evaluates one row of VALUES in the order of the table.
            let sorted = target_cols.is_sorted_by_key(|c| c.column_id);
            let values = match row_sqls.as_slice() {
                [row] if !sorted && row.contains("tsql_missing(") => format!("SELECT {}", &row[1..row.len() - 1]),
                _ => format!("VALUES {}", row_sqls.join(", ")),
            };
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
                tgt.validate_insert_value(false, || meta.full_name(&ctx.vars.current_database()))?;
                if enc_cols.contains_key(&tgt.name.name_key()) {
                    proj.push(name.clone());
                    continue;
                }
                let value = crate::expr::BoundExpr {
                    sql: name.clone(),
                    sql_type: src.sql_type.clone(),
                    nullable: src.nullable,
                };
                let value = checked_assignment(
                    value, &tgt.sql_type, tgt.code_page(), stmt.table.schema_name().unwrap_or("dbo"),
                    stmt.table.table_name(), &tgt.name, ctx,
                )?;
                proj.push(required_value(value, src.nullable, tgt, meta, ctx));
            }

            if matches!(sel.body, SetExpr::Query(_)) {
                ctx.startup.add_converted(&aliases, &proj);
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
    let encrypted = ctx.table_crypto_map_cached(0, meta.object_id)?;
    let (source, targets) = lower_insert_source(stmt, &meta.columns, meta, &encrypted, true, &mut ctx)?;
    let source = source.ok_or_else(|| SqlError::internal("Missing INSERT transition source."))?;
    let names = (0..targets.len().max(1)).map(|i| format!("c{i}")).collect::<Vec<_>>();
    let mut projection = Vec::new();
    let mut columns = Vec::new();
    for c in &meta.columns {
        let value = targets.iter().position(|t| t.name.same_name(&c.name))
            .map_or("NULL", |i| names[i].as_str());
        projection.push(value);
        columns.push(ColumnMeta::new(c.name.clone(), c.sql_type.clone(), true, false));
    }
    let name = private_cte_name("__transition", &source);
    let sql = super::unread::leave_out_of_write(
        format!("WITH {name}({}) AS ({source}) SELECT {} FROM {name}", names.join(", "), projection.join(", ")),
        &mut ctx,
    );
    Ok(BoundQuery {
        sql,
        params: ctx.params, param_origins: ctx.param_origins,
        has_volatile_sysvar: ctx.has_volatile_sysvar, projection_semantics: vec![ProjectionSemantics::default(); columns.len()], columns, startup: None,
    })
}

pub(super) fn find_view_def(
    ctx: &BindContext<'_>,
    obj: &ObjectName,
) -> Result<Option<CreateViewStmt>, SqlError> {
    Ok(ctx.load_module(obj, "V")?.and_then(|module| match module.definition {
        Stmt::CreateView(view) => Some(view),
        _ => None,
    }))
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

pub(super) struct SetTarget<'a> {
    pub meta: &'a TableMeta,
    /// The names in a truncation error.
    pub schema: &'a str,
    pub name: &'a str,
    pub encrypted: std::collections::HashSet<String>,
}

/// The rows that an UPDATE reads.
pub(super) struct UpdateRows<'a> {
    pub prefix: &'a str,
    /// The key of the target in a row.
    pub key: &'a str,
    /// The target and every other relation.
    pub from: &'a str,
    /// Empty, or starts with WHERE.
    pub filter: &'a str,
    /// The columns that OUTPUT reads.
    pub source: &'a [ScopeColumn],
}

/// The new values of an UPDATE, in SET-list order.
pub(super) struct SetList {
    columns: Vec<String>,
    values: Vec<String>,
    nullable: Vec<bool>,
    steps: Vec<String>,
    variables: Vec<(String, SqlType)>,
    /// The slot that holds the value of a column shared with a variable.
    shared: HashMap<String, usize>,
}

impl SetList {
    pub(super) fn bind(
        stmt: &UpdateStmt, running: bool, into: &SetTarget<'_>, scope: &[ScopeColumn], ctx: &mut BindContext<'_>,
        column: impl Fn(&str) -> Option<ColumnCatalogMeta>,
    ) -> Result<Self, SqlError> {
        ctx.clause = Clause::Set;
        let mut list = Self {
            columns: Vec::new(), values: Vec::new(), nullable: Vec::new(), steps: Vec::new(), variables: Vec::new(), shared: HashMap::new(),
        };
        let database = ctx.vars.current_database();
        let resolve = |name: &str| {
            let meta = column(name).ok_or_else(|| SqlError::invalid_column(name))?;
            meta.validate_update(|| into.meta.full_name(&database))?;
            Ok::<_, SqlError>(meta)
        };
        let nullable = std::cell::Cell::new(false);
        let assign = |expr: &Expr, meta: &ColumnCatalogMeta, ctx: &mut BindContext<'_>| {
            if matches!(expr, Expr::Default) {
                return Ok(column_default(meta, into.meta, ctx)?.unwrap_or_else(|| "NULL".to_owned()));
            }
            if into.encrypted.contains(&meta.name.name_key()) {
                return Ok(lower_expr(expr, ctx, scope)?.sql);
            }
            let value = normalize_literal_for_column(expr, &meta.sql_type, ctx, scope)?;
            nullable.set(value.nullable);
            let value = checked_assignment(value, &meta.sql_type, meta.code_page(), into.schema, into.name, &meta.name, ctx)?;
            Ok(required_value(value, nullable.get(), meta, into.meta, ctx))
        };
        if running {
            let mut slots = HashMap::new();
            for v in &stmt.var_assignments {
                let (ty, _) = ctx.resolve_var(&v.name)?;
                let key = v.name.name_key();
                if !slots.contains_key(&key) {
                    slots.insert(key.clone(), list.variables.len());
                    list.variables.push((key, ty));
                }
            }
            ctx.running = Some(slots.clone());
            for v in &stmt.var_assignments {
                let slot = slots[&v.name.name_key()];
                let ty = list.variables[slot].1.clone();
                let value = if let Some(name) = &v.column {
                    if let Some(prefix) = &v.prefix {
                        return Err(SqlError::unknown_prefix(prefix));
                    }
                    let meta = resolve(name)?;
                    check_shared_type(&ty, &meta)?;
                    let shared = list.variables.len() + list.shared.len();
                    list.shared.insert(meta.name.name_key(), shared);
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
            check_changed_property(expr, column(name).as_ref())?;
            let meta = resolve(name)?;
            nullable.set(false);
            let value = match list.shared.get(&meta.name.name_key()) {
                Some(slot) => format!("tsql_running({slot}, NULL)"),
                None => assign(expr, &meta, ctx)?,
            };
            list.columns.push(sqlite_ident(&meta.name));
            list.values.push(value);
            list.nullable.push(nullable.get());
        }
        ctx.running = None;
        ctx.clause = Clause::Select;
        Ok(list)
    }

    /// The server converts the constants of an UPDATE first, except for one row
    /// that a key finds. SQLite evaluates the values in the order of the table.
    fn sql(&self, table: &TableMeta, filter: Option<&Expr>, ctx: &BindContext<'_>) -> Result<String, SqlError> {
        let place = |column: &String| table.columns.iter().position(|c| sqlite_ident(&c.name) == *column);
        let places: Vec<_> = self.columns.iter().map(place).collect();
        let mut one_row = None;
        let mut sets = Vec::with_capacity(self.columns.len());
        for (i, (column, value)) in self.columns.iter().zip(&self.values).enumerate() {
            let guarded = self.nullable[i] && places[i].is_some_and(|at| !table.columns[at].nullable)
                && places[..i].iter().all(|before| *before < places[i])
                && match one_row {
                    Some(one) => one,
                    None => *one_row.insert(finds_one_row(table, filter, ctx)?),
                };
            sets.push(match places[i].filter(|_| guarded) {
                Some(at) => format!("{column} = {}", guard_null(value, &table.columns[at], table)),
                None => format!("{column} = {value}"),
            });
        }
        Ok(sets.join(", "))
    }

    pub(super) fn plan(
        self, rows: &UpdateRows<'_>, target_sql: String, target: TableMeta, mut ctx: BindContext<'_>, stmt: &UpdateStmt,
    ) -> Result<RowPlan, SqlError> {
        let one = takes_one_row(stmt.top.as_ref());
        if !one { ctx.startup.add_order(&self.steps.iter().chain(&self.values).map(String::as_str).collect::<Vec<_>>().join(", ")) }
        let UpdateRows { prefix, key, from, filter, source } = rows;
        // SQLite evaluates result columns from left to right.
        let list = std::iter::once((*key).to_owned()).chain(self.steps.iter().cloned()).chain(self.values.iter().cloned())
            .chain(source.iter().map(ScopeColumn::sql_ref)).collect::<Vec<_>>().join(", ");
        let sql = super::unread::leave_out_of_write(format!("{prefix}SELECT {list} FROM {from}{filter}"), &mut ctx);
        Ok(RowPlan {
            evaluates_output: false,
            order: String::new(),
            startup: ctx.finish_write(&target, Some(stmt))?,
            sql,
            params: ctx.params,
            key: target.storage_rowid()?,
            target,
            target_sql,
            slots: self.variables.len() + self.shared.len(),
            columns: self.columns,
            steps: self.steps.len(),
            variables: self.variables,
            source: source.to_vec(),
            visible: None,
        })
    }
}

/// `SET a.b = 1` changes a property of a column with a CLR type. Any other
/// name before the column names nothing.
fn check_changed_property(value: &Expr, column: Option<&ColumnCatalogMeta>) -> Result<(), SqlError> {
    let Expr::FunctionCall { name, args, .. } = value else { return Ok(()) };
    match args.as_slice() {
        [FunctionArg::Expr(Expr::Ident(target)), FunctionArg::Expr(Expr::String { value: property, .. }), ..]
            if name.table_name() == ".SET" && !column.is_some_and(|c| c.sql_type.is_clr()) =>
        {
            Err(SqlError::new(4104, 16, 1, format!("The multi-part identifier \"{target}.{property}\" could not be bound.")))
        }
        _ => Ok(()),
    }
}

/// A variable in an UPDATE rejects a value that is too long. SET truncates it.
fn variable_value(value: crate::expr::BoundExpr, ty: &SqlType, ctx: &mut BindContext<'_>) -> Result<String, SqlError> {
    let state = if matches!(ty, SqlType::Binary(_) | SqlType::VarBinary(_)) { 11 } else { 14 };
    assignment_sql(value, ty, 1252, "", "", -state, ctx)
}

/// Bind an UPDATE of one table without a FROM clause. Every other UPDATE
/// needs a row plan.
pub fn bind_update(stmt: &UpdateStmt, conn: &Connection, vars: &dyn SessionVarsView) -> Result<BoundWrite, SqlError> {
    validate_write_columns(stmt.assignments.iter().map(|(name, _)| name))?;
    if !stmt.from.is_empty() || !stmt.var_assignments.is_empty() {
        return Err(SqlError::internal("The UPDATE needs a row plan."));
    }
    let mut ctx = BindContext::new(conn, vars);
    ctx.mark_storage_statement();
    ctx.limit_recursion(stmt.max_recursion);
    let (cte_prefix, _) = lower_ctes_into_prefix(&stmt.ctes, None, &mut ctx)?;

    let (phys, cols, meta_opt) = ctx.resolve_table_or_view(&stmt.target)?;
    let target_meta = meta_opt.ok_or_else(|| SqlError::invalid_object(&stmt.target.display()))?;
    super::row_writes::check_set_qualifier(stmt)?;
    target_meta.accepts(HistoryWrite::Update, || vars.current_database())?;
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
    if stmt.hints.iter().any(|h| h == "READPAST") {
        ctx.skip_locked.push((target_qual.clone(), format!("{phys}.{}", target_meta.storage_rowid()?)));
    }
    let scope: Vec<ScopeColumn> = cols
        .iter()
        .map(|c| ScopeColumn {
            qualifier: Some(target_qual.clone()),
            display_name: c.name.clone(),
            physical_name: c.name.clone(),
            sql_type: c.sql_type.clone(),
            nullable: c.nullable,
            is_identity: c.is_identity,
            hidden: c.hidden,
            rowguid: c.rowguid,
            computed_sql: Some(format!("{phys}.{}", sqlite_ident(&c.name))),
        })
        .collect();

    let find = |name: &str| cols.iter().find(|c| c.name.same_name(name)).cloned();
    let set_target = SetTarget {
        meta: &target_meta,
        schema: stmt.target.schema_name().unwrap_or("dbo"),
        name: stmt.target.table_name(),
        encrypted: enc_cols.keys().cloned().collect(),
    };
    let sets = SetList::bind(stmt, false, &set_target, &scope, &mut ctx, find)?;
    let mut set_subqueries = ctx.startup.split(0);
    let mut set_values = sets.values.join(", ");
    if takes_one_row(stmt.top.as_ref()) {
        set_subqueries.clear();
        set_values.clear();
    }
    let mut filter = String::new();

    let target_oid = target_meta.object_id;
    let rls_conds = collect_rls_predicates(&[(Some(target_qual.clone()), target_meta.clone())], &scope, &mut ctx)?;

    let mut sql = format!("{cte_prefix}UPDATE {phys} SET {}", sets.sql(&target_meta, stmt.where_clause.as_ref(), &ctx)?);
    let rc = ctx.vars.rowcount_limit();
    if stmt.top.is_some() || rc > 0 {
        let key = pockettsql_catalog::schema::storage_rowid(cols.iter().map(|c| c.name.as_str()))?;
        let mut sub = format!("SELECT {key} FROM {phys}");
        let mut sub_where = Vec::new();
        if let Some(w) = &stmt.where_clause {
            let bw = lower_in(Clause::Where, w, &mut ctx, &scope)?;
            filter.clone_from(&bw.sql);
            sub_where.push(bw.sql);
        }
        sub_where.extend(rls_conds);
        if !sub_where.is_empty() {
            sub.push_str(&format!(" WHERE {}", sub_where.join(" AND ")));
        }
        let target = super::natural_order::Target { name: &stmt.target, table: &target_meta, filter: stmt.where_clause.as_ref(), sets: &stmt.assignments, top: stmt.top.as_ref() };
        sub.push_str(&super::natural_order::target_order(&target, &scope, &mut ctx)?.0);
        let sub = limit_targets(sub, stmt.top.as_ref(), &mut ctx)?;
        sql.push_str(&format!(" WHERE {key} IN ({sub})"));
    } else {
        let mut w_parts = Vec::new();
        if let Some(w) = &stmt.where_clause {
            let bw = lower_in(Clause::Where, w, &mut ctx, &scope)?;
            filter.clone_from(&bw.sql);
            w_parts.push(bw.sql);
        }
        w_parts.extend(rls_conds);
        if !w_parts.is_empty() {
            sql.push_str(&format!(" WHERE {}", w_parts.join(" AND ")));
        }
    }

    let mut returned = String::new();
    let mut output_into = None;
    let output_columns = if let Some(out) = &stmt.output {
        let (ret_sql, ret_cols) = lower_output_clause(out, target_oid, &cols, DmlOutputKind::Update, Some(&target_qual), &mut ctx)?;
        returned.clone_from(&ret_sql);
        if let Some((obj, names)) = &out.into_table {
            output_into = Some(bind_output_into(obj, names, &ret_cols, conn, vars)?);
        }
        sql.push_str(&format!(" RETURNING {ret_sql}"));
        ret_cols
    } else {
        Vec::new()
    };
    // The server computes the list of TOP (1) when it has the row.
    if takes_one_row(stmt.top.as_ref()) { returned.clear() }
    ctx.end_write(&target_meta, &target_qual, &scope, stmt.where_clause.as_ref(), &[&filter, &set_values, &returned], set_subqueries)?;
    let startup = if takes_no_row(stmt.top.as_ref()) { None } else { ctx.finish_write(&target_meta, Some(stmt))? };

    Ok(BoundWrite {
        startup,
        single_input: None,
        sql,
        params: ctx.params,
    param_origins: ctx.param_origins,
    has_volatile_sysvar: ctx.has_volatile_sysvar,
        output_columns,
        output_into: output_into.map(Box::new),
        assignments_fit: enc_cols.is_empty() && stmt.assignments.iter().all(|(name,e)|
            cols.iter().any(|c| c.name.same_name(name) && fits_literal(e,c))),
        track_identity: false,
        insert_spool: None,
    })
}

/// Bind a DELETE from one table without a FROM clause. Every other DELETE
/// needs a row plan.
pub fn bind_delete(
    stmt: &DeleteStmt,
    conn: &Connection,
    vars: &dyn SessionVarsView,
) -> Result<BoundWrite, SqlError> {
    if !stmt.from.is_empty() {
        return Err(SqlError::internal("The DELETE needs a row plan."));
    }
    let mut ctx = BindContext::new(conn, vars);
    ctx.mark_storage_statement();

    ctx.limit_recursion(stmt.max_recursion);
    let (cte_prefix, _) = lower_ctes_into_prefix(&stmt.ctes, None, &mut ctx)?;

    let (phys, cols, meta_opt) = ctx.resolve_table_or_view(&stmt.target)?;
    let target_meta = meta_opt.ok_or_else(|| SqlError::invalid_object(&stmt.target.display()))?;
    target_meta.accepts(HistoryWrite::Delete, || vars.current_database())?;

    let target_qual = stmt
        .alias
        .clone()
        .unwrap_or_else(|| stmt.target.table_name().to_string());
    // UPDATE and DELETE predicates need the target's declared comparison
    // domain just like SELECT, including when TOP introduces a subquery.
    ctx.table_aliases.push((target_qual.clone(), target_meta.clone()));
    if stmt.hints.iter().any(|h| h == "READPAST") {
        ctx.skip_locked.push((target_qual.clone(), format!("{phys}.{}", target_meta.storage_rowid()?)));
    }
    let scope: Vec<ScopeColumn> = cols
        .iter()
        .map(|c| ScopeColumn {
            qualifier: Some(target_qual.clone()),
            display_name: c.name.clone(),
            physical_name: c.name.clone(),
            sql_type: c.sql_type.clone(),
            nullable: c.nullable,
            is_identity: c.is_identity,
            hidden: c.hidden,
            rowguid: c.rowguid,
            computed_sql: Some(format!("{phys}.{}", sqlite_ident(&c.name))),
        })
        .collect();

    let target_oid = target_meta.object_id;
    let rls_conds = collect_rls_predicates(&[(Some(target_qual.clone()), target_meta.clone())], &scope, &mut ctx)?;
    let mut sql = format!("{cte_prefix}DELETE FROM {phys}");
    let mut filter = String::new();
    let rc = ctx.vars.rowcount_limit();
    if stmt.top.is_some() || rc > 0 {
        let key = pockettsql_catalog::schema::storage_rowid(cols.iter().map(|c| c.name.as_str()))?;
        let mut sub = format!("SELECT {key} FROM {phys}");
        let mut sub_where = Vec::new();
        if let Some(w) = &stmt.where_clause {
            let bw = lower_in(Clause::Where, w, &mut ctx, &scope)?;
            filter.clone_from(&bw.sql);
            sub_where.push(bw.sql);
        }
        sub_where.extend(rls_conds);
        if !sub_where.is_empty() {
            sub.push_str(&format!(" WHERE {}", sub_where.join(" AND ")));
        }
        let target = super::natural_order::Target { name: &stmt.target, table: &target_meta, filter: stmt.where_clause.as_ref(), sets: &[], top: stmt.top.as_ref() };
        sub.push_str(&super::natural_order::target_order(&target, &scope, &mut ctx)?.0);
        let sub = limit_targets(sub, stmt.top.as_ref(), &mut ctx)?;
        sql.push_str(&format!(" WHERE {key} IN ({sub})"));
    } else {
        let mut w_parts = Vec::new();
        if let Some(w) = &stmt.where_clause {
            let bw = lower_in(Clause::Where, w, &mut ctx, &scope)?;
            filter.clone_from(&bw.sql);
            w_parts.push(bw.sql);
        }
        w_parts.extend(rls_conds);
        if !w_parts.is_empty() {
            sql.push_str(&format!(" WHERE {}", w_parts.join(" AND ")));
        }
    }

    let mut returned = String::new();
    let mut output_into = None;
    let output_columns = if let Some(out) = &stmt.output {
        let (ret_sql, ret_cols) = lower_output_clause(out, target_oid, &cols, DmlOutputKind::Delete, Some(&target_qual), &mut ctx)?;
        returned.clone_from(&ret_sql);
        if let Some((obj, names)) = &out.into_table {
            output_into = Some(bind_output_into(obj, names, &ret_cols, conn, vars)?);
        }
        sql.push_str(&format!(" RETURNING {ret_sql}"));
        ret_cols
    } else {
        Vec::new()
    };
    // The server computes the list of TOP (1) when it has the row.
    if takes_one_row(stmt.top.as_ref()) { returned.clear() }
    ctx.end_write(&target_meta, &target_qual, &scope, stmt.where_clause.as_ref(), &[&filter, &returned], Vec::new())?;
    let startup = if takes_no_row(stmt.top.as_ref()) { None } else { ctx.finish_write(&target_meta, None)? };

    Ok(BoundWrite {
        startup,
        single_input: None,
        sql,
        params: ctx.params,
    param_origins: ctx.param_origins,
    has_volatile_sysvar: ctx.has_volatile_sysvar,
        output_columns,
        output_into: output_into.map(Box::new),
        assignments_fit: false,
        track_identity: false,
        insert_spool: None,
    })
}

// Count and limit the same eligible target keys, after joins, security
// predicates and deduplication. Never rebind a predicate just to count it.
pub(super) fn limit_targets(source: String, top: Option<&TopClause>, ctx: &mut BindContext<'_>) -> Result<String, SqlError> {
    let rc = ctx.vars.rowcount_limit();
    let Some(top) = top else {
        return Ok(if rc > 0 { format!("{source} LIMIT {rc}") } else { source });
    };
    let raw = RowLimit::from(top).check(&top.expr, lower_in(Clause::Top, &top.expr, ctx, &[])?)?;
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
                hidden: c.hidden,
                rowguid: c.rowguid,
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
                hidden: c.hidden,
                rowguid: c.rowguid,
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
                hidden: c.hidden,
                rowguid: c.rowguid,
                computed_sql: Some(sqlite_ident(&c.name)),
            });
        }
    }

    for qualifier in ["inserted", "deleted"] {
        ctx.record_columns(qualifier, table_cols);
    }

    for item in &out.items {
        match item {
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                if let SelectItem::QualifiedWildcard(q) = item
                    && (target_qual.is_some_and(|target| target.same_name(q.table_name()) && !["inserted", "deleted"].iter().any(|row| target.same_name(row)))
                        || !scope.iter().any(|c| c.qualifier.as_deref().is_some_and(|name| name.same_name(q.table_name()))))
                {
                    return Err(SqlError::unknown_prefix(&q.display()));
                }
                ctx.vars.check_output_read(target_oid)?;
                for c in table_cols.iter().filter(|c| !c.hidden) {
                    ret_parts.push(sqlite_ident(&c.name));
                    out_cols.push(ColumnMeta::new(
                        c.name.clone(),
                        c.sql_type.clone(),
                        c.nullable,
                        c.is_identity,
                    ).with_collation(ctx.column_semantics(None, &c.name).collation));
                }
            }
            SelectItem::Expr { expr, alias } => {
                let previous = ctx.output_object.replace(target_oid);
                let result = lower_expr(expr, ctx, &scope);
                ctx.output_object = previous;
                let be = result?;
                let cname = alias.clone().unwrap_or_else(|| match expr {
                    Expr::CompoundIdent(p) if !crate::expr::is_property(&be.sql) => p.last().cloned().unwrap_or_default(),
                    Expr::Ident(s) => s.clone(),
                    _ => String::new(),
                });
                if cname.is_empty() {
                    ret_parts.push(be.sql);
                } else {
                    ret_parts.push(format!("{} AS {}", be.sql, sqlite_ident(&cname)));
                }
                let collation = crate::expr::text_semantics(expr, ctx).collation;
                out_cols.push(ColumnMeta::new(cname, be.sql_type, be.nullable, names_identity(expr, &scope)).with_collation(collation));
            }
        }
    }

    let _ = physical_table_name;
    let _ = ensure_schema;
    Ok((ret_parts.join(", "), out_cols))
}

/// The server looks for a NULL in a NOT NULL column before it converts the
/// next value. SQLite would look after the conversion of all values.
pub fn required_value(value: String, nullable: bool, column: &ColumnCatalogMeta, table: &TableMeta, ctx: &BindContext<'_>) -> String {
    if !ctx.stores_rows || !nullable || column.nullable {
        return value;
    }
    guard_null(&value, column, table)
}

fn finds_one_row(table: &TableMeta, filter: Option<&Expr>, ctx: &BindContext<'_>) -> Result<bool, SqlError> {
    fn equal<'a>(filter: &'a Expr, found: &mut Vec<&'a str>) {
        match filter {
            Expr::BinaryOp { op: BinaryOp::And, left, right } => {
                equal(left, found);
                equal(right, found);
            }
            Expr::BinaryOp { op: BinaryOp::Eq, left, right } => for side in [left, right] {
                match side.as_ref() {
                    Expr::Ident(name) | Expr::QuotedIdent(name) => found.push(name),
                    Expr::CompoundIdent(parts) => found.extend(parts.last().map(String::as_str)),
                    _ => {}
                }
            },
            _ => {}
        }
    }
    let mut columns = Vec::new();
    if let Some(filter) = filter {
        equal(filter, &mut columns);
    }
    Ok(!columns.is_empty() && pockettsql_catalog::load_table_indexes(ctx.conn, table.object_id)?.iter()
        .any(|index| index.is_unique && index.columns.iter().all(|key| columns.iter().any(|c| key.same_name(c)))))
}

fn guard_null(value: &str, column: &ColumnCatalogMeta, table: &TableMeta) -> String {
    let storage = table.physical_name.rsplit_once('.').map_or(table.physical_name.as_str(), |(_, name)| name);
    format!("coalesce({value}, tsql_missing('{}'))", format!("{storage}.{}", column.name).replace('\'', "''"))
}

pub fn checked_assignment(
    input: crate::expr::BoundExpr,
    col_type: &SqlType,
    page: u16,
    schema_name: &str,
    table_name: &str,
    col_name: &str,
    ctx: &mut BindContext<'_>,
) -> Result<String, SqlError> {
    let level = ctx.vars.compat_level();
    assignment_sql(input, col_type, page, &format!("{schema_name}.{table_name}"), col_name, level, ctx)
}

pub(crate) fn assignment_sql(
    input: crate::expr::BoundExpr, col_type: &SqlType, page: u16, table: &str, col_name: &str, compat: i32, ctx: &mut BindContext<'_>,
) -> Result<String, SqlError> {
    if *col_type == SqlType::SqlVariant {
        return crate::expr::pack_variant(ctx, &input.sql_type, &input.sql, false);
    }
    let expr_sql = input.sql;
    let source = &input.sql_type;
    source.validate_assignment_pair(col_type)?;
    if *source == SqlType::SqlVariant {
        return Err(SqlError::implicit_variant(col_type.sql_server_name()));
    }
    if col_type.is_numeric() || (col_type.is_datetime() && source != col_type)
        || ((matches!(col_type, SqlType::UniqueIdentifier | SqlType::Xml) || col_type.is_clr()) && source != col_type)
        || (col_type.is_string() && source.renders_as_text())
        || (matches!(col_type, SqlType::Binary(_) | SqlType::VarBinary(_))
            && pockettsql_types::convert::applies(source, col_type))
    {
        let spec = col_type.serialize_spec();
        let hint = crate::expr::conversion_source(source, col_type);
        return Ok(format!("tsql_convert('{spec}', {expr_sql}, 0, 0{hint})"));
    }
    // The text has to exist before its length is checked.
    let expr_sql = if source.is_binary() && col_type.is_string() {
        let whole = if matches!(col_type, SqlType::NChar(_) | SqlType::NVarChar(_) | SqlType::NText) { SqlType::NVarChar(None) } else { SqlType::VarChar(None) };
        format!("tsql_convert('{}', {expr_sql}, 0, 0{})", whole.serialize_spec(), crate::expr::conversion_source(source, &whole))
    } else {
        expr_sql
    };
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
        return Ok(if col_type.is_ansi() { format!("tsql_fit({expr_sql}, {page})") } else { expr_sql });
    };
    let page = if col_type.is_ansi() { page } else { 0 };
    let stbl_idx = ctx.push_param(SqlValue::String(table.to_owned()));
    let col_idx = ctx.push_param(SqlValue::String(col_name.to_string()));
    // An error does not show the text of a binary value.
    let unicode = i32::from(matches!(col_type, SqlType::NChar(_) | SqlType::NVarChar(_))) | i32::from(source.is_binary()) << 1;
    let fixed = i32::from(fixed_char_len.is_some());
    Ok(format!("tsql_check_str_len({expr_sql}, {limit}, ?{stbl_idx}, ?{col_idx}, {compat}, {unicode}, {fixed}, {page})"))
}

pub(super) fn set_expr_references_name(se: &SetExpr, target: &str) -> bool {
    match se {
        SetExpr::Query(q) => q.from.iter().flat_map(TableRef::relations).any(|relation| match relation {
            TableFactor::Table { name, .. } => name.parts.len() == 1 && name.table_name().same_name(target),
            TableFactor::Derived { query, .. } => set_expr_references_name(&query.body, target),
            _ => false,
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
    let view_error = || SqlError::new(330, 16, 1,
        format!("The target '{}' of the OUTPUT INTO clause cannot be a view or common table expression.", obj.display()));
    let (phys, _, meta) = match ctx.resolve_table_or_view(dest) {
        Ok(resolved) => resolved,
        Err(e) if e.number == 208 && ctx.find_named_module(dest, Some("V"))?.is_some() => return Err(view_error()),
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
    let writable = meta.columns.iter().filter(|c| !c.is_computed);
    let expected = writable.filter(|c| !c.is_identity && !c.hidden).count();
    if stmt.columns.is_empty() && count > expected && meta.columns.iter().any(|c| c.is_identity) {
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
    meta.accepts(HistoryWrite::Insert, || ctx.vars.current_database())?;
    let columns = &meta.columns;
    let targets: Vec<_> = if names.is_empty() && !matches!(origin, RowSource::Bulk { .. }) {
        columns.iter().filter(|c| !c.is_computed && !c.is_identity && !c.hidden).collect()
    } else {
        names.iter().map(|name| columns.iter().find(|c| c.name.same_name(name))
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
    let mut conversions = Vec::new();
    for (i, (col, src)) in targets.iter().zip(source).enumerate() {
        col.validate_insert_value(false, || meta.full_name(&ctx.vars.current_database()))?;
        fields.push(sqlite_ident(&col.name));
        let expr = crate::expr::BoundExpr {
            sql: format!("?{}", i + 1),
            sql_type: src.sql_type.clone(),
            nullable: src.nullable,
        };
        let assigned = if origin == RowSource::Procedure && physical.is_some() {
            // The rows of EXECUTE get message 8152, without the names.
            let unicode = |ty: &SqlType| matches!(ty, SqlType::NChar(_) | SqlType::NVarChar(_) | SqlType::NText);
            let state = match (src.sql_type.is_binary(), unicode(&src.sql_type), col.sql_type.is_binary(), unicode(&col.sql_type)) {
                (true, _, true, _) => 11,
                (true, _, _, true) => 5,
                (true, ..) => 8,
                (_, true, _, true) => 13,
                (_, true, ..) => 2,
                (.., true) => 4,
                _ => 14,
            };
            assignment_sql(expr, &col.sql_type, col.code_page(), "", "", -state, &mut ctx)?
        } else {
            checked_assignment(expr, &col.sql_type, col.code_page(), obj.schema_name().unwrap_or("dbo"),
                obj.table_name(), &col.name, &mut ctx)?
        };
        if origin == RowSource::Procedure && physical.is_some() {
            conversions.push((assigned.clone(), src.sql_type.clone(), col.sql_type.clone()));
        }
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
        values.push(checked_assignment(value, &id.sql_type, 0, &meta.schema_name, &meta.table_name, &id.name, &mut ctx)?);
    }
    let sql = if let Some(phys) = physical {
        if fields.is_empty() {
            format!("INSERT INTO {phys} DEFAULT VALUES")
        } else {
            format!("INSERT INTO {phys} ({}) VALUES ({})", fields.join(", "), values.join(", "))
        }
    } else {
        let projection = columns.iter().map(|c| {
            projected.iter().position(|t| t.name.same_name(&c.name))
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
        conversions,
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
