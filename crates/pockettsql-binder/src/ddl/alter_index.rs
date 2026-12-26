use pockettsql_types::collation::Name;
use super::*;

pub fn execute_alter_table(conn: &Connection, stmt: &AlterTableStmt) -> Result<(), SqlError> {
    execute_alter_table_in_database(conn, stmt, "", 160)
}

pub fn execute_alter_table_in_database(
    conn: &Connection, stmt: &AlterTableStmt, database: &str, compatibility: i32,
) -> Result<(), SqlError> {
    atomic_ddl(conn, || alter_table_inner(conn, stmt, database, compatibility, false))
}

pub(super) fn storage_error(e: rusqlite::Error) -> SqlError {
    let msg = e.to_string();
    SqlError::from_storage_function(&msg).unwrap_or_else(|| SqlError::internal(msg))
}

/// Physical DDL and catalog rows must commit as one statement, including
/// when the caller already owns a transaction or a trigger savepoint.
pub fn atomic_ddl(conn: &Connection, operation: impl FnOnce() -> Result<(), SqlError>) -> Result<(), SqlError> {
    // Shared-cache DDL on another connection prevents compiling even ROLLBACK.
    // Compile it first, or a rejected statement would leave this connection
    // inside a transaction that the session does not know about.
    let outer = conn.is_autocommit();
    let mut rollback = if outer { Some(conn.prepare("ROLLBACK").map_err(storage_error)?) } else { None };
    conn.execute_batch("SAVEPOINT __pql_schema_change").map_err(storage_error)?;
    let result = operation().and_then(|()| {
        conn.execute_batch("RELEASE __pql_schema_change").map_err(storage_error)
    });
    if result.is_err() && !conn.is_autocommit() {
        // The program can still expire and need the schema again.
        pockettsql_catalog::schema::retry_locked(|| match &mut rollback {
            Some(program) => program.execute([]).map(|_| ()),
            None => conn.execute_batch("ROLLBACK TO __pql_schema_change; RELEASE __pql_schema_change"),
        }.map_err(storage_error))?;
    }
    result
}

// SQLite requires a constant default to add a nonnullable column to a
// populated table. Replace the placeholder inside the DDL savepoint, then
// start ordinary allocation from the final range, not the physical rowid.
fn backfill_identity(conn: &Connection, table: &TableMeta) -> Result<(), SqlError> {
    let id = table.custom_identity().ok_or_else(|| SqlError::internal("Missing added identity."))?;
    let physical = sqlite_table_ref(&table.physical_name);
    let count: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {physical}"), [], |r| r.get(0))
        .map_err(storage_error)?;
    if count > 0 {
        let range = pockettsql_types::IdentityRange {
            ty: id.sql_type.clone(), base: id.identity_seed,
            increment: id.identity_increment, started: false,
        };
        range.at(0)?;
        range.at(count-1)?;
        let key = table.storage_rowid()?;
        let column = sqlite_ident(&id.name);
        let written = conn.execute(&format!(
            "WITH numbered(pk,ordinal) AS MATERIALIZED (
                SELECT {key},ROW_NUMBER() OVER (ORDER BY {key})-1 FROM {physical}
            ) UPDATE {physical} AS dst SET {column}=tsql_identity_at(?1,?2,?3,0,numbered.ordinal)
              FROM numbered WHERE dst.{key}=numbered.pk"
        ), params![id.sql_type.serialize_spec(), id.identity_seed, id.identity_increment]).map_err(storage_error)?;
        if i64::try_from(written) != Ok(count) {
            return Err(SqlError::internal("Incomplete identity backfill."));
        }
    }
    pockettsql_catalog::schema::install_identity_state(conn, table)
}

// Copy before reinstalling triggers. A schema change must not fire user
// UPDATE triggers or advance existing rowversion values.
struct DefaultBackfill<'a> {
    name: &'a str,
    table_name: &'a str,
    expression: String,
    params: Vec<SqlValue>,
}

impl DefaultBackfill<'_> {
    fn apply(&self, conn: &Connection, meta: &TableMeta, declaration: String, literal_integer: bool) -> Result<(), SqlError> {
        let table = sqlite_table_ref(&meta.physical_name);
        // Do not evaluate a default against an empty source. Constant integer
        // storage is exact and can be added without dropping a referenced table.
        let populated = conn.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {table})"), [], |r| r.get::<_, bool>(0))
            .map_err(storage_error)?;
        if !populated || literal_integer {
            let suffix = if populated {
                let value: i64 = conn.query_row(
                    &format!("SELECT {}", self.expression),
                    rusqlite::params_from_iter(self.params.iter().map(crate::lower::sql_value_to_sqlite_param)),
                    |r| r.get(0),
                ).map_err(storage_error)?;
                format!(" DEFAULT ({value})")
            } else {
                String::new()
            };
            return conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {declaration}{suffix}"))
                .map_err(storage_error);
        }
        let mut clauses = pockettsql_catalog::schema::table_clauses(conn, &meta.physical_name)?;
        let index = clauses.iter().take_while(|c| c.trim_start().starts_with('"')).count();
        clauses.insert(index, declaration);
        pockettsql_catalog::schema::rebuild_table(conn, &meta.physical_name, &clauses, Some(self))
    }
}

impl pockettsql_catalog::schema::TableCopy for DefaultBackfill<'_> {
    fn added_column(&self) -> Option<&str> {
        Some(self.name)
    }

    fn copy_rows(&self, conn: &Connection, original: &str, staging: &str, _: &[String], projection: &str) -> Result<(), SqlError> {
        let name = sqlite_ident(self.name);
        let expression = &self.expression;
        conn.execute(
            &format!("INSERT INTO {staging} ({projection}, {name}) SELECT {projection}, {expression} FROM {original}"),
            rusqlite::params_from_iter(self.params.iter().map(crate::lower::sql_value_to_sqlite_param)),
        ).map_err(|err| {
            if err.sqlite_error().is_some_and(|e| e.extended_code.get() == rusqlite::ffi::SQLITE_CONSTRAINT_NOTNULL) {
                SqlError::cannot_insert_null(self.name, self.table_name)
            } else {
                storage_error(err)
            }
        })?;
        Ok(())
    }
}

pub(super) fn alter_table_inner(
    conn: &Connection, stmt: &AlterTableStmt, database: &str, compatibility: i32, history: bool,
) -> Result<(), SqlError> {
    let schema = stmt.name.schema_name().unwrap_or("dbo");
    let table = stmt.name.table_name();
    let mut meta = find_table(conn, schema, table)?
        .ok_or_else(|| SqlError::invalid_object(&stmt.name.display()))?;
    let mut declarations = constraint_names::Declarations::default();
    for action in &stmt.actions {
        match action {
            AlterTableAction::AddColumn(col) => declarations.column(&stmt.name, col)?,
            AlterTableAction::AddConstraint(c) | AlterTableAction::AddConstraintWithCheck { constraint: c, .. } =>
                declarations.constraint(c)?,
            _ => {}
        }
    }
    declarations.check_schema(conn, meta.schema_id, table)?;
    let mut next_col_id = meta.columns.iter().map(|c| c.column_id).max().unwrap_or(0) + 1;

    system_versioning::remove_triggers(conn, &meta)?;
    pockettsql_catalog::change_capture::suspend(conn, meta.object_id)?;
    if !stmt.actions.iter().any(|a| matches!(a, AlterTableAction::AddPeriod { .. }))
        && stmt.actions.iter().any(|a| matches!(a, AlterTableAction::AddColumn(c) if system_versioning::declared_end(c).is_some()))
    {
        return Err(system_versioning::period_missing());
    }

    for action in &stmt.actions {
        if !history {
            system_versioning::check_action(conn, database, &meta, action)?;
        }
        match action {
            AlterTableAction::AddColumn(col) => {
                let mut col = col.clone();
                check_computed(conn, table, std::slice::from_ref(&col), &[])?;
                let mut generator = constraint_names::Generator::new(conn, meta.schema_id, &meta.table_name, meta.object_id);
                generator.column(&mut col)?;
                generator.record(meta.object_id)?;
                let col = &col;
                if meta.storage_rowid().is_ok_and(|alias| alias.same_name(&col.name))
                    && conn.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='trigger' AND tbl_name=?1)",
                        [&meta.physical_name], |r| r.get::<_, bool>(0)).map_err(storage_error)?
                {
                    return Err(SqlError::internal("Cannot hide a physical row identifier used by existing triggers."));
                }
                if col.identity.is_some() {
                    validate_identity_count(table, 1 + meta.columns.iter().filter(|c| c.is_identity).count())?;
                }
                if col.is_primary_key {
                    keys::require_no_primary_key(conn, &meta)?;
                }
                if col.identity.is_some()
                    && (col.default.is_some() || col.computed_expr.is_some()
                        || pockettsql_catalog::find_temporal_meta(conn, meta.object_id)?.is_some_and(|t| t.enabled))
                {
                    return Err(SqlError::internal("Cannot backfill IDENTITY with DEFAULT, computed expression or system versioning."));
                }
                // SQLite reads a physical ADD DEFAULT for every old row.
                // Keep the expression in the catalog for future writes instead.
                let mut physical = col.clone();
                physical.default = None;
                physical.default_metadata = None;
                physical.is_unique = false;
                physical.is_primary_key = false;
                // The period action adds the default of the storage.
                (physical.is_row_start, physical.is_row_end) = (false, false);
                if system_versioning::declared_end(col).is_some() {
                    physical.nullable = Some(false);
                }
                if col.is_primary_key && col.nullable.is_none() && col.computed_expr.is_none() {
                    physical.nullable = Some(false);
                }
                super::check_column_properties(table, std::slice::from_ref(col))?;
                if let Some(value) = &col.computed_expr {
                    let computed: Vec<&str> = meta.columns.iter().filter(|c| c.is_computed).map(|c| c.name.as_str()).collect();
                    super::determinism::check_nested(table, value, &computed)?;
                }
                if col.is_rowguid && meta.columns.iter().any(|c| c.rowguid) {
                    return Err(super::column_properties::repeated_rowguid(16));
                }
                let BoundColumn { sql: mut col_sql, ty: resolved_ty, nullable: resolved_nullable, collation, user_type } = build_column_sql_with_scope_named(
                    &physical,
                    col.is_primary_key && col.computed_expr.is_some(),
                    false,
                    conn,
                    &DdlScope::catalog(&meta),
                    Some(table),
                )?;
                if resolved_nullable == Some(false) && col.default.is_none() && col.identity.is_none()
                    && col.computed_expr.is_none() && resolved_ty != SqlType::RowVersion && has_rows(conn, &meta)?
                {
                    return Err(SqlError::new(4901, 16, 1, format!(
                        "ALTER TABLE only allows columns to be added that can contain nulls, or have a DEFAULT definition specified, or the column being added is an identity or timestamp column, or alternatively if none of the previous conditions are satisfied the table must be empty to allow addition of this column. Column '{}' cannot be added to non-empty table '{table}' because it does not satisfy these conditions.",
                        col.name)));
                }
                if col.identity.is_some() {
                    col_sql.push_str(" DEFAULT 0");
                }
                let (prec, scale) = &resolved_ty.precision_and_scale();
                let default_str = catalog_default(col.default.as_ref(), conn)?;
                if let Some(def) = &default_str
                    && (resolved_nullable == Some(false) || col.default_metadata.as_ref().is_some_and(|d| d.with_values))
                {
                    let page = col.collation.as_deref().and_then(pockettsql_types::CollationInfo::find)
                        .map_or(1252, |info| info.code_page);
                    let mut ctx = BindContext::new(conn, &EmptySessionVars);
                    let expression = crate::binder::bind_default_assignment(def, &col.name, &resolved_ty, page, &meta, &mut ctx)?;
                    let copy = DefaultBackfill { name: &col.name, table_name: table, expression, params: ctx.params };
                    let literal_integer = resolved_ty.is_integer() && matches!(col.default, Some(Expr::Int(_)));
                    copy.apply(conn, &meta, col_sql, literal_integer)
                        .map_err(|e| e.with_origin(pockettsql_types::error::ErrorOrigin::ColumnRewrite))?;
                } else if col.persisted {
                    // SQLite adds a stored column only with a new table.
                    let mut clauses = pockettsql_catalog::schema::table_clauses(conn, &meta.physical_name)?;
                    clauses.insert(meta.columns.len(), col_sql);
                    pockettsql_catalog::schema::rebuild_table(conn, &meta.physical_name, &clauses, None)?;
                } else {
                    conn.execute_batch(&format!(
                        "ALTER TABLE {} ADD COLUMN {col_sql}",
                        sqlite_ident(&meta.physical_name)
                    )).map_err(storage_error)?;
                }
                let (enc_type, enc_type_desc, enc_alg, enc_cek_id) = match &col.encrypted_with {
                    Some((cek, etype, alg)) => {
                        let cek_id =
                            pockettsql_catalog::tde::find_column_encryption_key_id(conn, cek)?;
                        let code = if etype.eq_ignore_ascii_case("RANDOMIZED") {
                            2i32
                        } else {
                            1i32
                        };
                        (
                            Some(code),
                            Some(etype.to_ascii_uppercase()),
                            Some(alg.clone()),
                            Some(cek_id),
                        )
                    }
                    None => (None, None, None, None),
                };
                conn.execute(
                    r#"
                    INSERT INTO __sys_columns (
                        object_id, column_id, name, type_spec, system_type_id, max_length,
                        precision, scale, is_nullable, is_identity, identity_seed, identity_increment,
                        is_primary_key, is_computed, default_expr, collation_name, masking_function,
                        encryption_type, encryption_type_desc, encryption_algorithm_name, column_encryption_key_id, computed_definition, default_definition, default_constraint_name,
                        is_hidden, is_rowguidcol, is_sparse, user_type_id
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?18, ?19, ?20, 0, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?21, ?22, ?23, ?24, ?25, ?26, ?27)
                    "#,
                    params![
                        meta.object_id,
                        next_col_id,
                        col.name,
                        resolved_ty.serialize_spec(),
                        resolved_ty.system_type_id() as i32,
                        resolved_ty.max_length_bytes() as i32,
                        prec,
                        scale,
                        if resolved_nullable.unwrap_or(true) { 1 } else { 0 },
                        if col.computed_expr.is_some() { 1 } else { 0 },
                        default_str,
                        collation,
                        col.masking_function,
                        enc_type,
                        enc_type_desc,
                        enc_alg,
                        enc_cek_id,
                        col.identity.is_some(),
                        col.identity.map_or(1, |v| v.0),
                        col.identity.map_or(1, |v| v.1),
                        col.computed_definition,
                        col.default_metadata.as_ref().map(|m| &m.definition),
                        col.default_metadata.as_ref().and_then(|m| m.name.as_ref()),
                        col.is_hidden,
                        col.is_rowguid,
                        col.is_sparse,
                        user_type,
                    ],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
                if matches!(col.sql_type, SqlType::RowVersion) {
                    let key = pockettsql_catalog::schema::storage_rowid(meta.columns.iter()
                        .map(|c| c.name.as_str()).chain(std::iter::once(col.name.as_str())))?;
                    validate_rowversion_count(&meta.table_name, meta.columns.iter().map(|c| (c.name.as_str(), &c.sql_type)).chain(std::iter::once((col.name.as_str(), &resolved_ty))))?;
                    if pockettsql_catalog::find_temporal_meta(conn, meta.object_id)?.is_some_and(|t| t.enabled) {
                        return Err(SqlError::internal("Adding ROWVERSION during system versioning is unsupported."));
                    }
                    pockettsql_catalog::schema::install_rowversion(conn, &meta.physical_name, &col.name, key, false)?;
                    // Allocate one stamp per pre-existing row inside the DDL savepoint.
                    let field = sqlite_ident(&col.name);
                    conn.execute_batch(&format!("UPDATE {} SET {field}={field}", sqlite_ident(&meta.physical_name)))
                        .map_err(storage_error)?;
                }
                // Bind against the post-ADD schema within the same savepoint.
                // Later actions can also reference columns added in this statement.
                meta = reload(conn, stmt)?;
                if col.identity.is_some() {
                    backfill_identity(conn, &meta)?;
                }
                if col.is_unique || col.is_primary_key {
                    let named = if col.is_primary_key { &col.pk_constraint_name } else { &col.uq_constraint_name };
                    let columns = std::slice::from_ref(&col.name);
                    keys::add_key(conn, &meta, &keys::NewKey {
                        name: constraint_name(named)?,
                        columns, descending: &[], primary: col.is_primary_key,
                        clustered: if col.is_primary_key { col.pk_clustered } else { Some(col.uq_clustered) },
                        ignore_dup_key: col.ignore_dup_key,
                        data_space: if col.is_primary_key { col.pk_data_space.as_ref() } else { col.uq_data_space.as_ref() },
                    })?;
                    meta = reload(conn, stmt)?;
                }
                if let Some(expr) = &col.check_expr {
                    constraint_names::check_own_column(col, table, conn, &DdlScope::catalog(&meta),
                        meta.columns.iter().map(|c| c.name.as_str()))?;
                    let check = TableConstraint::Check {
                        name: col.check_constraint_name.clone(),
                        expr: expr.clone(),
                    };
                    execute_add_constraint(conn, database, &stmt.name, &meta, &check, true, next_col_id)?;
                }
                if let Some(references) = &col.references {
                    let fk = TableConstraint::ForeignKey {
                        name: col.fk_constraint_name.clone(),
                        columns: vec![col.name.clone()],
                        references: references.clone(),
                    };
                    execute_add_constraint(conn, database, &stmt.name, &meta, &fk, true, 0)?;
                }
                next_col_id += 1;
            }
            AlterTableAction::DropColumn { name: cname, if_exists } => {
                let Some(pos) = meta.columns.iter().position(|c| c.name.same_name(cname)) else {
                    if *if_exists { continue; }
                    return Err(missing_column("DROP", cname, table));
                };
                // Never strip a constraint or index to make DROP COLUMN succeed.
                dependents::require_independent(conn, &meta, &meta.columns[pos], None)?;
                if meta.columns.iter().filter(|c| !c.is_computed).count() == 1 && !meta.columns[pos].is_computed {
                    return Err(SqlError::new(4923, 16, 1, format!(
                        "ALTER TABLE DROP COLUMN failed because '{}' is the only data column in table '{table}'. A table must have at least one data column.",
                        meta.columns[pos].name)));
                }
                if meta.columns[pos].is_identity {
                    let oid = meta.object_id;
                    conn.execute_batch(&format!("DROP TRIGGER IF EXISTS main.__pql_identity_{oid}")).map_err(storage_error)?;
                    conn.execute("DELETE FROM main.__sys_identity_state WHERE object_id=?1", [oid]).map_err(storage_error)?;
                }
                if meta.columns[pos].sql_type == SqlType::RowVersion {
                    pockettsql_catalog::schema::remove_rowversion(conn, &meta.physical_name, &meta.columns[pos].name)?;
                }
                conn.execute_batch(&format!("ALTER TABLE {} DROP COLUMN {}",
                    sqlite_table_ref(&meta.physical_name), sqlite_ident(cname)))
                    .map_err(storage_error)?;
                let column = meta.columns[pos].column_id;
                conn.execute(
                    "DELETE FROM __sys_extended_properties WHERE class = 1 AND (major_id = ?1 AND minor_id = ?2
                         OR major_id = 1000000000 + ?1 * 1000 + ?2 AND minor_id = 0)",
                    params![meta.object_id, column],
                )
                .map_err(storage_error)?;
                conn.execute(
                    "DELETE FROM __sys_columns WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![meta.object_id, cname],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
                meta = reload(conn, stmt)?;
            }
            AlterTableAction::AlterColumn(col) => {
                let Some(existing) = meta
                    .columns
                    .iter()
                    .find(|c| c.name.same_name(&col.name))
                else {
                    return Err(missing_column("ALTER", &col.name, table));
                };
                set_column_flag(conn, &meta, existing, "is_sparse", col.is_sparse)?;
                if existing.is_computed {
                    return Err(SqlError::new(4928, 16, 1, format!(
                        "Cannot alter column '{}' because it is 'COMPUTED'.", existing.name)));
                }
                if let Some(ref coll) = col.collation
                    && !coll.eq_ignore_ascii_case("DATABASE_DEFAULT")
                    && pockettsql_types::canonical_collation_name(coll).is_none()
                {
                    return Err(SqlError::new(
                        448,
                        16,
                        1,
                        format!("Invalid collation '{coll}'."),
                    ));
                }
                let (eff_ty, alias_nullable) =
                    pockettsql_catalog::resolve_sql_type_alias(conn, &col.sql_type)?;
                if col.identity.is_some() {
                    return Err(SqlError::invalid_syntax("ALTER COLUMN cannot add the IDENTITY property."));
                }
                let nullable = if existing.is_identity {
                    validate_identity_type(&eff_ty, &col.name, col.nullable, table)?;
                    false
                } else {
                    // Without NULL or NOT NULL the column accepts NULL afterwards.
                    col.nullable.or(alias_nullable).unwrap_or(true)
                };
                let conversion = ColumnConversion::bind(&existing.name, &existing.sql_type, &eff_ty);
                let target_collation = if eff_ty.is_string() {
                    let raw = col.collation.as_deref().unwrap_or("DATABASE_DEFAULT");
                    Some(canonical_collation_name(raw).ok_or_else(|| {
                        SqlError::new(448, 16, 1, format!("Invalid collation '{raw}'."))
                    })?)
                } else {
                    None
                };
                dependents::require_independent(conn, &meta, existing, Some(dependents::ColumnChange::new(
                    (&existing.sql_type, existing.nullable, existing.collation_name.as_deref()),
                    (&eff_ty, nullable, target_collation),
                )))?;
                let conversion = conversion?;
                let full_name = if database.is_empty() { format!("{schema}.{table}") }
                    else { format!("{database}.{schema}.{table}") };
                if !nullable {
                    let has_null: i64 = conn
                        .query_row(
                            &format!(
                                "SELECT EXISTS(SELECT 1 FROM {} WHERE {} IS NULL)",
                                sqlite_ident(&meta.physical_name),
                                sqlite_ident(&existing.name)
                            ),
                            [],
                            |r| r.get(0),
                        )
                        .map_err(storage_error)?;
                    if has_null != 0 {
                        let mut error = SqlError::cannot_insert_null(&existing.name, &full_name)
                            .with_origin(pockettsql_types::error::ErrorOrigin::ColumnRewrite);
                        error.message.push_str(" UPDATE fails.");
                        return Err(error);
                    }
                }
                let rewrite = ColumnRewrite::required(&existing.sql_type, &eff_ty)
                    || nullable != existing.nullable
                    || target_collation != existing.collation_name.as_deref();
                if !rewrite || matches!(eff_ty, SqlType::DateTime | SqlType::SmallDateTime) {
                    validate_alter_column_existing_rows(
                        conn, &meta.physical_name, &existing.name, &existing.sql_type, &eff_ty,
                    )?;
                }
                if rewrite {
                    let edit = ColumnRewrite {
                        compatibility,
                        table: full_name,
                        conversion,
                        name: &existing.name, source: &existing.sql_type, target: &eff_ty,
                        collation: target_collation,
                        nullable,
                    };
                    rebuild_sqlite_table(conn, &meta.physical_name, None, Some(edit), |_| true)
                        .map_err(|e| e.with_origin(pockettsql_types::error::ErrorOrigin::ColumnRewrite))?;
                }
                let (prec, scale) = &eff_ty.precision_and_scale();
                conn.execute(
                    r#"
                    UPDATE __sys_columns
                    SET type_spec = ?1, system_type_id = ?2, max_length = ?3,
                        precision = ?4, scale = ?5, is_nullable = ?6, collation_name = ?9,
                        user_type_id = ?10
                    WHERE object_id = ?7 AND column_id = ?8
                    "#,
                    params![
                        eff_ty.serialize_spec(),
                        eff_ty.system_type_id() as i32,
                        eff_ty.max_length_bytes() as i32,
                        prec,
                        scale,
                        if nullable { 1 } else { 0 },
                        meta.object_id,
                        existing.column_id,
                        target_collation,
                        pockettsql_catalog::schema::user_type(conn, &col.sql_type)?,
                    ],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
                meta = reload(conn, stmt)?;
            }
            AlterTableAction::AddConstraint(constraint)
            | AlterTableAction::AddConstraintWithCheck { constraint, .. } => {
                let check = !matches!(action, AlterTableAction::AddConstraintWithCheck { with_check: false, .. });
                execute_add_constraint(conn, database, &stmt.name, &meta, constraint, check, 0)?;
                if matches!(constraint, TableConstraint::Default { .. } | TableConstraint::PrimaryKey { .. }) {
                    meta = reload(conn, stmt)?;
                }
            }
            AlterTableAction::ToggleConstraint {
                with_check,
                enable,
                constraint,
            } => {
                if let Some(name) = constraint {
                    require_toggle_target(conn, &meta, name)?;
                }
                if *enable {
                    constraint_state::enable(conn, database, &meta, constraint.as_deref(), *with_check == Some(true))?;
                } else {
                    constraint_state::disable(conn, &meta, constraint.as_deref())?;
                }
            }
            AlterTableAction::DropConstraint { name: cname, if_exists } => {
                use rusqlite::OptionalExtension;
                let kind: Option<String> = conn.query_row(
                    "SELECT trim(type) FROM __view_sys_objects WHERE parent_object_id = ?1
                     AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS AND type IN ('PK','UQ','C','F','D')",
                    params![meta.object_id, cname], |r| r.get(0)
                ).optional().map_err(storage_error)?;
                let Some(kind) = kind else {
                    if *if_exists { continue; }
                    return Err(could_not_drop(SqlError::new(3728, 16, 1, format!("'{cname}' is not a constraint."))));
                };
                if kind == "PK" {
                    special_indexes::require_no_xml_index(conn, &meta, cname).map_err(could_not_drop)?;
                }
                if matches!(kind.as_str(), "PK" | "UQ") {
                    pockettsql_catalog::schema::require_unreferenced_key(conn, meta.object_id, cname).map_err(could_not_drop)?;
                }
                if matches!(kind.as_str(), "PK" | "UQ") {
                    capture::require_free_index(conn, &meta, cname, true)?;
                }
                if kind == "PK" && pockettsql_catalog::change_tracking::is_tracked(conn, meta.object_id)? {
                    return Err(could_not_drop(SqlError::new(3735, 16, 1, format!(concat!(
                        "The primary key constraint '{}' on table '{}' cannot be dropped because change tracking is enabled on the table. ",
                        "Change tracking requires a primary key constraint on the table. Disable change tracking before dropping the constraint."),
                        cname, meta.table_name))));
                }
                constraint_names::forget_generated_name(conn, meta.object_id, cname)?;
                if kind == "D" {
                    drop_default(conn, &meta, cname)?;
                    meta = reload(conn, stmt)?;
                    continue;
                }
                // Storage does not hold what is disabled.
                let disabled: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM __sys_indexes WHERE object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                         AND is_disabled=1 AND COALESCE(is_clustered,is_primary_key)=0)
                     OR EXISTS(SELECT 1 FROM __sys_check_constraints WHERE parent_object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS AND is_disabled=1)
                     OR EXISTS(SELECT 1 FROM __sys_fks WHERE parent_object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS AND is_disabled=1)",
                    params![meta.object_id, cname], |r| r.get(0)).map_err(storage_error)?;
                let reference: Option<i64> = conn.query_row(
                    "SELECT object_id FROM __sys_fks WHERE parent_object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![meta.object_id, cname], |r| r.get(0)).optional().map_err(storage_error)?;
                let triggered = reference.map_or(Ok(false), |key| binary_references::is_binary_reference(conn, key))?;
                let dropped_index = matches!(kind.as_str(), "PK" | "UQ") && !disabled
                    && keys::drop_key(conn, &meta, cname, kind == "PK")?;

                if !dropped_index {
                    // Column lists cannot identify a legacy FK uniquely. Never
                    // remove catalog rows without removing the exact clause.
                    let prefix = format!("CONSTRAINT {} ", sqlite_ident(cname)).to_ascii_uppercase();
                    if !rebuild_sqlite_table(conn, &meta.physical_name, None, None, |clause| {
                        !clause.trim_start().to_ascii_uppercase().starts_with(&prefix)
                    })? && !disabled && !triggered {
                        return Err(SqlError::internal("Cannot safely identify the physical constraint."));
                    }
                }
                if matches!(kind.as_str(), "PK" | "UQ") {
                    conn.execute(
                        "DELETE FROM __sys_index_columns WHERE object_id = ?1 AND index_id IN (SELECT index_id FROM __sys_indexes WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                        params![meta.object_id, cname],
                    )
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                    conn.execute(
                        "DELETE FROM __sys_indexes WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                        params![meta.object_id, cname],
                    )
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                    refresh_ignored_keys(conn, &reload(conn, stmt)?)?;
                }
                conn.execute(
                    "DELETE FROM __sys_fk_columns WHERE constraint_object_id IN (SELECT object_id FROM __sys_fks WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                    params![meta.object_id, cname],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
                conn.execute(
                    "DELETE FROM __sys_fks WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![meta.object_id, cname],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
                if triggered {
                    refresh_binary_references(conn)?;
                }
                conn.execute(
                    "DELETE FROM __sys_check_constraints WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![meta.object_id, cname],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
                if kind == "PK" {
                    meta = reload(conn, stmt)?;
                }
            }
            AlterTableAction::SetSystemVersioning { enabled, history_table, consistency_check } => {
                if *enabled {
                    system_versioning::start(conn, database, &meta, history_table.as_ref(), *consistency_check)?;
                } else {
                    system_versioning::stop(conn, database, &meta)?;
                }
                meta = reload(conn, stmt)?;
            }
            AlterTableAction::AddPeriod { start, end } => {
                system_versioning::add_period(conn, database, &meta, start, end)?;
                meta = reload(conn, stmt)?;
            }
            AlterTableAction::DropPeriod => {
                system_versioning::drop_period(conn, database, &meta)?;
                meta = reload(conn, stmt)?;
            }
            // The session moves the rows.
            AlterTableAction::Rebuild { .. } | AlterTableAction::SwitchPartition { .. } => {}
            AlterTableAction::SetColumnHidden { column, hidden } => {
                let col = meta.columns.iter().find(|c| c.name.same_name(column))
                    .ok_or_else(|| missing_column("ALTER", column, table))?;
                system_versioning::set_hidden(conn, &meta, col, *hidden)?;
            }
            AlterTableAction::SetColumnRowGuid { column, on } => {
                let col = meta.columns.iter().find(|c| c.name.same_name(column))
                    .ok_or_else(|| missing_column("ALTER", column, table))?;
                if *on && meta.columns.iter().any(|c| c.rowguid) {
                    return Err(SqlError::new(4925, 16, 0, format!(
                        "ALTER TABLE ALTER COLUMN ADD ROWGUIDCOL failed because a column already exists in table '{table}' with ROWGUIDCOL property."))
                        .followed_by(SqlError::new(1750, 16, 0, "Could not create constraint or index. See previous errors.")));
                }
                if *on && col.sql_type != SqlType::UniqueIdentifier {
                    return Err(super::column_properties::rowguid_type());
                }
                set_column_flag(conn, &meta, col, "is_rowguidcol", *on)?;
                meta = reload(conn, stmt)?;
            }
            AlterTableAction::SetColumnSparse { column, on } => {
                let col = meta.columns.iter().find(|c| c.name.same_name(column))
                    .ok_or_else(|| missing_column("ALTER", column, table))?;
                if *on && (!col.nullable || col.rowguid || !super::column_properties::takes_sparse(&col.sql_type)) {
                    return Err(super::column_properties::invalid_sparse(&col.name, table));
                }
                set_column_flag(conn, &meta, col, "is_sparse", *on)?;
            }
            AlterTableAction::AlterColumnMask {
                column,
                masking_function,
            } => {
                conn.execute(
                    "UPDATE __sys_columns SET masking_function = ?1 WHERE object_id = ?2 AND name = ?3 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![masking_function, meta.object_id, column],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
            AlterTableAction::EnableChangeTracking {
                track_columns_updated,
            } => {
                pockettsql_catalog::change_tracking::enable_table_change_tracking(conn, database, &meta, *track_columns_updated)?;
            }
            AlterTableAction::DisableChangeTracking => {
                pockettsql_catalog::change_tracking::disable_table_change_tracking(conn, &meta)?;
            }
        }
        if meta.versioning == pockettsql_catalog::schema::Versioning::Current {
            mirror_action(conn, database, compatibility, &meta, action)?;
        }
    }
    let meta = reload(conn, stmt)?;
    pockettsql_catalog::change_tracking::refresh_table_change_tracking(conn, &meta)?;
    capture::after_alter(conn, stmt, &meta, database, compatibility)?;
    system_versioning::install_triggers(conn, &meta)
}

/// The history table follows the columns of its table.
fn mirror_action(
    conn: &Connection, database: &str, compatibility: i32, meta: &TableMeta, action: &AlterTableAction,
) -> Result<(), SqlError> {
    let Some(action) = system_versioning::mirrored(action, meta) else { return Ok(()) };
    let history = system_versioning::history_of(conn, meta)?;
    let name = ObjectName::from(vec![history.schema_name.clone(), history.table_name.clone()]);
    let added = match &action {
        AlterTableAction::AddColumn(col) if col.default.is_some() => Some(col.name.clone()),
        _ => None,
    };
    let stmt = AlterTableStmt { name, actions: vec![action], text: String::new() };
    alter_table_inner(conn, &stmt, database, compatibility, true)?;
    // The default fills the rows but does not stay on the history table.
    if let Some(column) = added {
        let history = reload(conn, &stmt)?;
        let default: String = conn.query_row(
            "SELECT default_constraint_name FROM __sys_columns WHERE object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![history.object_id, column], |r| r.get(0)).map_err(storage_error)?;
        constraint_names::forget_generated_name(conn, history.object_id, &default)?;
        drop_default(conn, &history, &default)?;
    }
    Ok(())
}

fn reload(conn: &Connection, stmt: &AlterTableStmt) -> Result<TableMeta, SqlError> {
    find_table(conn, stmt.name.schema_name().unwrap_or("dbo"), stmt.name.table_name())?
        .ok_or_else(|| SqlError::invalid_object(&stmt.name.display()))
}

fn has_rows(conn: &Connection, meta: &TableMeta) -> Result<bool, SqlError> {
    conn.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {})", sqlite_table_ref(&meta.physical_name)), [], |r| r.get(0))
        .map_err(storage_error)
}

fn set_column_flag(conn: &Connection, meta: &TableMeta, column: &ColumnCatalogMeta, flag: &str, on: bool) -> Result<(), SqlError> {
    conn.execute(&format!("UPDATE __sys_columns SET {flag}=?3 WHERE object_id=?1 AND column_id=?2"),
        params![meta.object_id, column.column_id, on]).map_err(storage_error)?;
    Ok(())
}

fn missing_column(action: &str, column: &str, table: &str) -> SqlError {
    SqlError::new(4924, 16, 1, format!(
        "ALTER TABLE {action} COLUMN failed because column '{column}' does not exist in table '{table}'."))
}

fn could_not_drop(error: SqlError) -> SqlError {
    error.followed_by(SqlError::new(3727, 16, 0, "Could not drop constraint. See previous errors."))
}

/// Only CHECK and FOREIGN KEY constraints can be disabled.
fn require_toggle_target(conn: &Connection, meta: &TableMeta, name: &str) -> Result<(), SqlError> {
    use rusqlite::OptionalExtension;
    let kind: Option<String> = conn.query_row(
        "SELECT trim(type) FROM __view_sys_objects WHERE parent_object_id=?1
         AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS AND type IN ('PK','UQ','C','F','D')",
        params![meta.object_id, name], |r| r.get(0),
    ).optional().map_err(storage_error)?;
    let error = match kind.as_deref() {
        Some("C" | "F") => return Ok(()),
        Some(_) => SqlError::new(11415, 16, 1, format!(
            "Object '{name}' cannot be disabled or enabled. This action applies only to foreign key and check constraints.")),
        None => SqlError::new(4917, 16, 0, format!("Constraint '{name}' does not exist.")),
    };
    Err(error.followed_by(SqlError::new(4916, 16, 0,
        "Could not enable or disable the constraint. See previous errors.")))
}

// Inline defaults also exist in the physical declaration. Remove only
// the exact clause reported by SQLite, never search inside quoted values.
fn drop_default(conn: &Connection, meta: &TableMeta, name: &str) -> Result<(), SqlError> {
    let (id, column): (i64, String) = conn.query_row(
        "SELECT c.column_id,c.name FROM __view_sys_default_constraints d
         JOIN __sys_columns c ON c.object_id=d.parent_object_id AND c.column_id=d.parent_column_id
         WHERE d.parent_object_id=?1 AND d.name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
        params![meta.object_id, name], |r| Ok((r.get(0)?, r.get(1)?))
    ).map_err(storage_error)?;
    let default: Option<String> = conn.query_row(
        "SELECT dflt_value FROM pragma_table_xinfo(?1) WHERE name=?2 COLLATE NOCASE",
        params![meta.physical_name, column], |r| r.get(0)
    ).map_err(storage_error)?;
    if let Some(sql) = default {
        let mut clauses = pockettsql_catalog::schema::table_clauses(conn, &meta.physical_name)?;
        let field = sqlite_ident(&column);
        let clause = clauses.iter_mut().find(|c| c.trim_start().starts_with(&field))
            .ok_or_else(|| SqlError::internal("Missing physical default target."))?;
        *clause = clause.strip_suffix(&format!(" DEFAULT ({sql})"))
            .ok_or_else(|| SqlError::internal("Cannot safely remove this physical default."))?.to_owned();
        pockettsql_catalog::schema::rebuild_table(conn, &meta.physical_name, &clauses, None)?;
    }
    conn.execute("UPDATE __sys_columns SET default_expr=NULL,default_definition=NULL,default_constraint_name=NULL
                  WHERE object_id=?1 AND column_id=?2", params![meta.object_id, id]).map_err(storage_error)?;
    Ok(())
}

/// Only memory-optimized tables accept an index in ALTER TABLE.
pub fn index_not_allowed() -> SqlError {
    SqlError::constraint_creation(10785, 1,
        "The operation 'ALTER TABLE ADD INDEX' is supported only with memory optimized tables.")
}

fn execute_add_constraint(
    conn: &Connection,
    database: &str,
    written: &ObjectName,
    meta: &TableMeta,
    constraint: &TableConstraint,
    with_check: bool,
    check_column_id: i32,
) -> Result<(), SqlError> {
    let table = written.table_name();
    let mut constraint = constraint.clone();
    let mut generator = constraint_names::Generator::new(conn, meta.schema_id, &meta.table_name, meta.object_id);
    generator.constraint(&mut constraint, |expr| constraint_names::single_column(
        expr, conn, &DdlScope::catalog(meta), meta.columns.iter().map(|c| c.name.as_str())))?;
    generator.record(meta.object_id)?;
    let constraint = &constraint;
    match constraint {
        TableConstraint::Index(_) => return Err(index_not_allowed()),
        TableConstraint::Unique { name, columns, clustered, descending, ignore_dup_key, data_space }
        | TableConstraint::PrimaryKey { name, columns, clustered, descending, ignore_dup_key, data_space } => {
            let primary = matches!(constraint, TableConstraint::PrimaryKey { .. });
            keys::add_key(conn, meta, &keys::NewKey {
                name: constraint_name(name)?,
                columns, descending, primary,
                clustered: if primary { *clustered } else { Some(clustered.unwrap_or(false)) },
                ignore_dup_key: *ignore_dup_key,
                data_space: data_space.as_ref(),
            })?;
        }
        TableConstraint::ForeignKey {
            name,
            columns,
            references,
        } => {
            let fk_name = constraint_name(name)?;
            let clause = declare_foreign_key(conn, meta, &foreign_keys::Declaration {
                name: &fk_name, table: written, columns, target: references,
            })?;
            if with_check {
                validate_table_constraints_in_conn(conn, database, meta, Some(&fk_name), false)?;
            } else {
                conn.execute(
                    "UPDATE __sys_fks SET is_not_trusted = 1 WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![meta.object_id, fk_name],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
            match clause {
                Some(clause) => {
                    rebuild_sqlite_table(conn, &meta.physical_name, Some(clause), None, |_| true)?;
                }
                None => refresh_binary_references(conn)?,
            }
        }
        TableConstraint::Check { name, expr } => {
            let col_scope = DdlScope::catalog(meta);
            let ck_sql = lower_ddl_expr(expr, conn, &col_scope)?;
            for column in meta.columns.iter().filter(|c| c.is_computed) {
                if dependents::uses(&ck_sql, &column.name)? && !determinism::is_persisted(conn, meta, &column.name)? {
                    return Err(not_persisted(&column.name, &meta.table_name, "CHECK CONSTRAINT"));
                }
            }
            let ck_name = constraint_name(name)?;
            let check_column_id = if check_column_id == 0 {
                let used = constraint_names::single_column(expr, conn, &col_scope, meta.columns.iter().map(|c| c.name.as_str()))?;
                used.and_then(|name| meta.columns.iter().find(|c| c.name == name)).map_or(0, |c| c.column_id)
            } else {
                check_column_id
            };
            record_check_constraint(conn, meta.object_id, check_column_id, &ck_name, &format!("({ck_sql})"), definition::definition(expr).as_deref())?;
            if with_check {
                validate_table_constraints_in_conn(conn, database, meta, Some(&ck_name), false)?;
            } else {
                conn.execute(
                    "UPDATE __sys_check_constraints SET is_not_trusted = 1 WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![meta.object_id, ck_name],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
            let clause = format!("CONSTRAINT {} CHECK ({ck_sql})", sqlite_ident(&ck_name));
            // WITH NOCHECK exempts existing rows only. New writes must still
            // evaluate the constraint, including on cached and bulk paths.
            rebuild_sqlite_table(conn, &meta.physical_name, Some(clause), None, |_| true)?;
        }
        TableConstraint::Default { column, expr, name, definition } => {
            let target = meta.columns.iter().find(|c| c.name.same_name(column) && !c.is_computed)
                .ok_or_else(|| SqlError::constraint_creation(1752, 0, format!(
                    "Column '{column}' in table '{table}' is invalid for creating a default constraint.")))?;
            if target.is_identity {
                return Err(constraint_names::identity_default(table, column));
            }
            if target.default_expr.is_some() {
                return Err(SqlError::constraint_creation(1781, 1, "Column already has a DEFAULT bound to it."));
            }
            let tagged = catalog_default(Some(expr), conn)?;
            conn.execute(
                "UPDATE __sys_columns SET default_expr = ?1, default_definition = ?4, default_constraint_name = ?5 WHERE object_id = ?2 AND name = ?3 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![tagged, meta.object_id, column, definition, name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        }
    }
    Ok(())
}

fn alter_conflict(kind: &str, name: &str, database: &str, table: &str, column: Option<&str>) -> SqlError {
    let column = column.map(|c| format!(", column '{c}'")).unwrap_or_default();
    SqlError::new(547, 16, 0, format!(
        "The ALTER TABLE statement conflicted with the {kind} constraint \"{name}\". The conflict occurred in database \"{database}\", table \"{table}\"{column}."))
}

pub fn validate_table_constraints_in_conn(
    conn: &Connection,
    database: &str,
    meta: &TableMeta,
    target_constraint: Option<&str>,
    only_enabled: bool,
) -> Result<(), SqlError> {
    let phys = sqlite_table_ref(&meta.physical_name);
    let enabled_cond = if only_enabled { " AND is_disabled = 0" } else { "" };

    // 1. Validate FOREIGN KEY constraints
    // Resolve key components using catalog IDs, never comma-separated names.
    let mut fk_stmt = conn.prepare(
        "SELECT f.object_id, f.name, t.physical_name, s.name||'.'||t.name FROM __sys_fks f
         JOIN __sys_tables t ON t.object_id=f.referenced_object_id
         JOIN __sys_schemas s ON s.schema_id=t.schema_id
         WHERE f.parent_object_id=?1 AND (?2 IS NULL OR f.name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS)
         AND (?3=0 OR f.is_disabled=0) ORDER BY f.object_id DESC"
    ).map_err(storage_error)?;
    let mut key_stmt = conn.prepare(
        "SELECT p.name, r.name FROM __sys_fk_columns k
         LEFT JOIN __sys_columns p ON p.object_id=k.parent_object_id AND p.column_id=k.parent_column_id
         LEFT JOIN __sys_columns r ON r.object_id=k.referenced_object_id AND r.column_id=k.referenced_column_id
         WHERE k.constraint_object_id=?1 ORDER BY k.constraint_column_id"
    ).map_err(storage_error)?;
    let mut fks = fk_stmt.query(params![meta.object_id, target_constraint, only_enabled]).map_err(storage_error)?;
    while let Some(row) = fks.next().map_err(storage_error)? {
        let id: i64 = row.get(0).map_err(storage_error)?;
        let fk_name: String = row.get(1).map_err(storage_error)?;
        let ref_phys: String = row.get(2).map_err(storage_error)?;
        let ref_name: String = row.get(3).map_err(storage_error)?;
        let mut keys = key_stmt.query([id]).map_err(storage_error)?;
        let (mut pcols, mut rcols) = (Vec::<String>::new(), Vec::<String>::new());
        while let Some(key) = keys.next().map_err(storage_error)? {
            pcols.push(key.get(0).map_err(storage_error)?);
            rcols.push(key.get(1).map_err(storage_error)?);
        }
        if pcols.is_empty() {
            return Err(SqlError::internal("Missing foreign key components."));
        }
        let non_null: Vec<String> = pcols
            .iter()
            .map(|c| format!("p.{} IS NOT NULL", sqlite_ident(c)))
            .collect();
        let joins: Vec<String> = pcols
            .iter()
            .zip(rcols.iter())
            .map(|(pc, rc)| {
                let binary = meta.columns.iter().any(|c| c.name.same_name(pc) && matches!(c.sql_type, SqlType::VarBinary(_)));
                reference_equal(binary, &format!("r.{}", sqlite_ident(rc)), &format!("p.{}", sqlite_ident(pc)))
            })
            .collect();
        let probe = format!(
            "SELECT COUNT(*) FROM {phys} p WHERE ({}) AND NOT EXISTS (SELECT 1 FROM {} r WHERE {})",
            non_null.join(" AND "),
            sqlite_table_ref(&ref_phys),
            joins.join(" AND ")
        );
        let bad: i64 = conn
            .query_row(&probe, [], |r| r.get(0))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if bad > 0 {
            return Err(alter_conflict("FOREIGN KEY", &fk_name, database, &ref_name,
                (rcols.len() == 1).then(|| rcols[0].as_str())));
        }
    }

    // 2. Validate CHECK constraints
    let ck_sql = if target_constraint.is_some() {
        format!(
            "SELECT name, definition FROM __sys_check_constraints WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS{enabled_cond}"
        )
    } else {
        format!(
            "SELECT name, definition FROM __sys_check_constraints WHERE parent_object_id = ?1{enabled_cond}"
        )
    };
    let mut ck_rows = Vec::new();
    {
        let mut st = conn.prepare(&ck_sql).map_err(|e| SqlError::internal(e.to_string()))?;
        if let Some(cname) = target_constraint {
            let mut it = st
                .query(params![meta.object_id, cname])
                .map_err(|e| SqlError::internal(e.to_string()))?;
            while let Some(r) = it.next().map_err(|e| SqlError::internal(e.to_string()))? {
                ck_rows.push((
                    r.get::<_, String>(0).map_err(|e| SqlError::internal(e.to_string()))?,
                    r.get::<_, String>(1).map_err(|e| SqlError::internal(e.to_string()))?,
                ));
            }
        } else {
            let mut it = st
                .query(params![meta.object_id])
                .map_err(|e| SqlError::internal(e.to_string()))?;
            while let Some(r) = it.next().map_err(|e| SqlError::internal(e.to_string()))? {
                ck_rows.push((
                    r.get::<_, String>(0).map_err(|e| SqlError::internal(e.to_string()))?,
                    r.get::<_, String>(1).map_err(|e| SqlError::internal(e.to_string()))?,
                ));
            }
        }
    }
    for (ck_name, def) in ck_rows {
        let probe = format!("SELECT COUNT(*) FROM {phys} WHERE ({def}) = 0");
        let bad: i64 = conn
            .query_row(&probe, [], |r| r.get(0))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if bad > 0 {
            let used = dependents::used_columns(meta, &def)?;
            return Err(alter_conflict("CHECK", &ck_name, database, &format!("{}.{}", meta.schema_name, meta.table_name),
                (used.len() == 1).then(|| used[0])));
        }
    }
    Ok(())
}

pub fn execute_create_index(conn: &Connection, stmt: &CreateIndexStmt) -> Result<(), SqlError> {
    let schema = stmt.table.schema_name().unwrap_or("dbo");
    let table = stmt.table.table_name();
    let meta = find_table(conn, schema, table)?
        .ok_or_else(|| SqlError::invalid_object(&stmt.table.display()))?;
    execute_create_index_on_meta(conn, &meta, stmt, true)
}

pub fn execute_create_index_on_meta(
    conn: &Connection,
    meta: &TableMeta,
    stmt: &CreateIndexStmt,
    record_catalog: bool,
) -> Result<(), SqlError> {
    atomic_ddl(conn, || create_index_inner(conn, meta, stmt, record_catalog))
}

fn create_index_inner(
    conn: &Connection,
    meta: &TableMeta,
    stmt: &CreateIndexStmt,
    record_catalog: bool,
) -> Result<(), SqlError> {
    let mut kept = None;
    if stmt.drop_existing {
        match special_indexes::replace(conn, meta, stmt, record_catalog)? {
            special_indexes::Replaced::Constraint => return Ok(()),
            special_indexes::Replaced::Index(id) => kept = id,
        }
    }
    if stmt.kind != IndexKind::Rows {
        let filter = stmt.where_clause.as_ref()
            .map(|filter| lower_ddl_expr(filter, conn, &DdlScope::catalog(meta))).transpose()?;
        return special_indexes::create(conn, meta, stmt, filter.as_deref(), kept, record_catalog);
    }
    let keyed = stmt.columns.iter().filter_map(|key| match &key.expr {
        Expr::Ident(name) => Some(name),
        Expr::CompoundIdent(parts) => parts.last(),
        _ => None,
    }).filter_map(|name| meta.columns.iter().find(|c| c.name.same_name(name))).map(|c| c.sql_type.clone());
    keys::check_key_size(&stmt.name, keyed, stmt.clustered).map_err(|e| SqlError::new(e.number, e.severity, e.state, e.message))?;
    if stmt.ignore_dup_key && !stmt.unique {
        return Err(SqlError::new(1916, 16, 4, "CREATE INDEX options nonunique and ignore_dup_key are mutually exclusive."));
    }
    if stmt.ignore_dup_key && stmt.where_clause.is_some() {
        return Err(SqlError::new(10618, 16, 1, format!(
            "Cannot create filtered index '{}' on table '{}' because the statement sets the IGNORE_DUP_KEY option to ON. Rewrite the statement so that it does not use the IGNORE_DUP_KEY option.",
            stmt.name, stmt.table.display())));
    }
    let next_idx = match kept {
        Some(id) => id,
        None if record_catalog => special_indexes::allocate_id(conn, meta, stmt)?,
        None => 0,
    };
    let mut cols = Vec::with_capacity(stmt.columns.len());
    let mut col_names = Vec::with_capacity(stmt.columns.len());
    for o in &stmt.columns {
        let name = match &o.expr {
            Expr::Ident(s) => s.clone(),
            Expr::CompoundIdent(p) => p.last().cloned().unwrap_or_default(),
            _ => return Err(SqlError::invalid_syntax("Invalid index column.")),
        };
        let dir = if o.asc { "ASC" } else { "DESC" };
        // Existing databases may predate typed column collations. Index
        // creation must still validate the comparison key of the catalog type.
        let key = meta.columns.iter().find(|c| c.name.same_name(&name))
            .ok_or_else(|| SqlError::invalid_column(&name))?;
        if key.sql_type == SqlType::Xml {
            return Err(SqlError::new(1977, 16, 1, format!(
                "Could not create index '{}' on table '{}'. Only XML Index can be created on XML column '{}'.",
                stmt.name, stmt.table.display(), key.name)));
        }
        check_spatial_key(key, &stmt.table.display())?;
        if !keys::is_key_type(&key.sql_type) {
            return Err(SqlError::new(1919, 16, 1, format!(
                "Column '{}' in table '{}' is of a type that is invalid for use as a key column in an index.",
                key.name, stmt.table.display())));
        }
        let expr = crate::expr::BoundExpr {
            sql: sqlite_ident(&name),
            sql_type: key.sql_type.clone(),
            nullable: key.nullable,
        }.with_key_collation();
        cols.push(format!("{} {dir}", expr.sql));
        col_names.push(name);
    }

    let used = col_names.iter().chain(&stmt.included_columns).map(String::as_str);
    determinism::check_indexed(conn, meta, &stmt.name, used)?;
    for key in &stmt.included_columns {
        let Some(column) = meta.columns.iter().find(|c| c.name.same_name(key)) else {
            return Err(SqlError::invalid_column(key));
        };
        if matches!(column.sql_type, SqlType::Text | SqlType::NText | SqlType::Image) {
            return Err(SqlError::new(1999, 16, 1, format!(
                "Column '{}' in table '{}' is of a type that is invalid for use as included column in an index.",
                column.name, stmt.table.display())));
        }
    }
    let mut sqlite_cols = cols.clone();
    if !stmt.unique {
        for inc in &stmt.included_columns {
            if !col_names.iter().any(|k| k.same_name(inc)) {
                sqlite_cols.push(format!("{} ASC", sqlite_ident(inc)));
            }
        }
    }

    let uniq = if stmt.unique { "UNIQUE " } else { "" };
    let idx_phys = format!("{}__{}", meta.physical_name, stmt.name.to_ascii_lowercase());
    let where_sql = if let Some(w) = &stmt.where_clause {
        let col_scope = DdlScope::catalog(meta);
        format!(" WHERE {}", lower_ddl_expr(w, conn, &col_scope)?)
    } else {
        String::new()
    };
    let (idx_qual, tbl_bare) = match meta.physical_name.split_once('.') {
        Some((schema_alias, bare)) => (
            format!("{}.{}", sqlite_ident(schema_alias), sqlite_ident(&idx_phys)),
            sqlite_ident(bare),
        ),
        None => (sqlite_ident(&idx_phys), sqlite_ident(&meta.physical_name)),
    };
    if record_catalog {
        special_indexes::require_new_name(conn, meta, stmt)?;
    }
    conn.execute_batch(&format!(
        "CREATE {uniq}INDEX {idx_qual} ON {tbl_bare} ({}){where_sql}",
        sqlite_cols.join(", ")
    ))
    .map_err(|e| {
        if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
            keys::duplicate_key(conn, meta, &stmt.name, &col_names, where_sql.strip_prefix(" WHERE "))
        } else if e.to_string().contains("already exists") {
            SqlError::new(1913, 16, 1, format!(
                "The operation failed because an index or statistics with name '{}' already exists on table '{}'.",
                stmt.name, stmt.table.display()))
        } else {
            // The expression of a computed column fails on a row.
            SqlError::from_storage_function(&e.to_string())
                .map_or_else(|| storage_error(e), |error| error.with_origin(pockettsql_types::error::ErrorOrigin::ColumnRewrite))
        }
    })?;

    let has_filter = if stmt.where_clause.is_some() { 1i32 } else { 0i32 };
    let filter_def = stmt
        .where_clause
        .as_ref()
        .map(|_| where_sql.trim_start_matches(" WHERE ").to_string());
    if stmt.unique {
        create_null_guard(conn, meta, &stmt.name, &col_names, filter_def.as_deref(), false)?;
    }
    if !record_catalog {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, has_filter, filter_definition, is_disabled, columns_json, is_clustered, tsql_filter, ignore_dup_key) VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?6, 0, ?7, ?2=1, ?8, ?9)",
        params![
            meta.object_id,
            next_idx,
            stmt.name,
            if stmt.unique { 1 } else { 0 },
            has_filter,
            filter_def,
            col_names.join(","),
            stmt.where_clause.as_ref().and_then(definition::filter_definition),
            stmt.ignore_dup_key,
        ],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;

    conn.execute(
        "DELETE FROM __sys_index_columns WHERE object_id = ?1 AND index_id = ?2",
        params![meta.object_id, next_idx],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;

    let mut next_ic_id = 1i32;
    for (ord, (cname, o)) in col_names.iter().zip(stmt.columns.iter()).enumerate() {
        if let Some(cmeta) = meta
            .columns
            .iter()
            .find(|c| c.name.same_name(cname))
        {
            conn.execute(
                "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key, is_included_column) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
                params![
                    meta.object_id,
                    next_idx,
                    next_ic_id,
                    cmeta.column_id,
                    (ord + 1) as i32,
                    if o.asc { 0 } else { 1 },
                ],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
            next_ic_id += 1;
        }
    }
    for inc in &stmt.included_columns {
        if let Some(cmeta) = meta
            .columns
            .iter()
            .find(|c| c.name.same_name(inc))
        {
            conn.execute(
                "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key, is_included_column) VALUES (?1, ?2, ?3, ?4, 0, 0, 1)",
                params![meta.object_id, next_idx, next_ic_id, cmeta.column_id],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
            next_ic_id += 1;
        }
    }
    super::partitions::place_index(conn, meta, &stmt.name, stmt.data_space.as_ref())?;
    if stmt.ignore_dup_key {
        refresh_ignored_keys(conn, meta)?;
    }
    Ok(())
}

fn check_spatial_key(column: &pockettsql_catalog::ColumnCatalogMeta, table: &str) -> Result<(), SqlError> {
    if !matches!(column.sql_type, SqlType::Geometry | SqlType::Geography) {
        return Ok(());
    }
    Err(SqlError::new(1978, 16, 1, format!(
        "Column '{}' in table '{table}' is of a type that is invalid for use as a key column in an index or statistics.", column.name)))
}

pub fn execute_create_statistics(
    conn: &Connection,
    name: &str,
    table: &ObjectName,
    columns: &[String],
    where_clause: Option<&Expr>,
) -> Result<pockettsql_catalog::TableMeta, SqlError> {
    let schema = table.schema_name().unwrap_or("dbo");
    let tbl = table.table_name();
    let meta = find_table(conn, schema, tbl)?.ok_or_else(|| SqlError::missing_ddl_target(&table.display(), 12))?;

    let stats_src = pockettsql_catalog::schema::catalog_view_sql_for_conn(
        conn,
        "__view_sys_stats",
        None,
    )?;
    let dup: i64 = conn
        .query_row(
            &format!("SELECT COUNT(*) FROM {stats_src} WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS"),
            params![meta.object_id, name],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if dup > 0 {
        return Err(SqlError::statistics_exist(tbl, name));
    }
    if let Some(column) = columns.iter().find(|c| !meta.columns.iter().any(|m| m.name.same_name(c))) {
        return Err(SqlError::missing_key_column(column));
    }
    for column in meta.columns.iter().filter(|m| columns.iter().any(|c| m.name.same_name(c))) {
        check_spatial_key(column, &table.display())?;
    }
    determinism::check_indexed(conn, &meta, name, columns.iter().map(String::as_str))?;

    let filter_def = if let Some(w) = where_clause {
        let col_scope = DdlScope::catalog(&meta);
        Some(lower_ddl_expr(w, conn, &col_scope)?)
    } else {
        None
    };

    let next_id: i32 = conn
        .query_row(
            "SELECT COALESCE(MAX(stats_id), 1000) + 1 FROM __sys_user_stats WHERE object_id = ?1",
            params![meta.object_id],
            |r| r.get(0),
        )
        .unwrap_or(1001);
    conn.execute(
        "INSERT INTO __sys_user_stats (object_id, stats_id, name, columns_json, filter_definition) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![meta.object_id, next_id, name, columns.join(","), filter_def],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;

    Ok(meta)
}

pub fn execute_drop_statistics(
    conn: &Connection,
    table: &ObjectName,
    stat_name: &str,
) -> Result<(), SqlError> {
    let missing = |state| SqlError::missing_statistics(&table.display(), stat_name, state);
    let meta = find_table(conn, table.schema_name().unwrap_or("dbo"), table.table_name())?.ok_or_else(|| missing(6))?;
    let deleted = conn
        .execute(
            "DELETE FROM __sys_user_stats WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![meta.object_id, stat_name],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if deleted == 0 { Err(missing(7)) } else { Ok(()) }
}

pub fn execute_drop_index(
    conn: &Connection,
    name: &str,
    table: Option<&ObjectName>,
    if_exists: bool,
) -> Result<(), SqlError> {
    if let Some(tbl) = table {
        let schema = tbl.schema_name().unwrap_or("dbo");
        if let Some(meta) = find_table(conn, schema, tbl.table_name())? {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM __sys_indexes WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                params![meta.object_id, name], |r| r.get(0)
            ).map_err(storage_error)?;
            if exists {
                return execute_drop_index_on_meta(conn, &meta, name, true);
            }
        }
    }
    if if_exists {
        return Ok(());
    }
    Err(SqlError::new(
        3701,
        11,
        7,
        format!(
            "Cannot drop the index '{}', because it does not exist or you do not have permission.",
            table.map_or_else(|| name.to_owned(), |table| format!("{}.{name}", table.display()))
        ),
    ))
}

pub fn execute_drop_index_on_meta(
    conn: &Connection,
    meta: &TableMeta,
    name: &str,
    record_catalog: bool,
) -> Result<(), SqlError> {
    atomic_ddl(conn, || drop_index_inner(conn, meta, name, record_catalog))
}

pub(super) fn drop_index_inner(
    conn: &Connection,
    meta: &TableMeta,
    name: &str,
    record_catalog: bool,
) -> Result<(), SqlError> {
    use rusqlite::OptionalExtension;
    if record_catalog {
        capture::require_free_index(conn, meta, name, false)?;
        let shown = |used: &str, state| SqlError::new(3723, 16, state, format!(
            "An explicit DROP INDEX is not allowed on index '{}.{}.{name}'. It is being used for {used} constraint enforcement.",
            meta.schema_name, meta.table_name));
        let primary: Option<bool> = conn.query_row(
            "SELECT is_primary_key FROM __sys_indexes WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS AND (is_primary_key = 1 OR is_unique_constraint = 1)",
            params![meta.object_id, name], |r| r.get(0)
        ).optional().map_err(storage_error)?;
        if let Some(primary) = primary {
            return Err(if primary { shown("PRIMARY KEY", 4) } else { shown("UNIQUE KEY", 5) });
        }
        pockettsql_catalog::schema::require_unreferenced_key(conn, meta.object_id, name)
            .map_err(|e| if e.number == 3725 { shown("FOREIGN KEY", 6) } else { e })?;
    }
    // The storage name comes from the name that created the index.
    let stored: Option<String> = conn.query_row(
        "SELECT name FROM __sys_indexes WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
        params![meta.object_id, name], |r| r.get(0),
    ).optional().map_err(storage_error)?;
    let idx_phys = format!("{}__{}", meta.physical_name, stored.as_deref().unwrap_or(name).to_ascii_lowercase());
    let idx_drop = match meta.physical_name.split_once('.') {
        Some((schema_alias, _)) => {
            format!("{}.{}", sqlite_ident(schema_alias), sqlite_ident(&idx_phys))
        }
        None => sqlite_ident(&idx_phys),
    };
    conn.execute_batch(&format!("DROP INDEX IF EXISTS {idx_drop}"))
        .map_err(|e| SqlError::internal(e.to_string()))?;
    remove_null_guard(conn, meta, name, false)?;
    if !record_catalog {
        return Ok(());
    }
    special_indexes::drop_secondary(conn, meta, name)?;
    conn.execute(
        "DELETE FROM __sys_index_columns WHERE object_id = ?1 AND index_id IN (SELECT index_id FROM __sys_indexes WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
        params![meta.object_id, name],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "DELETE FROM __sys_indexes WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
        params![meta.object_id, name],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    refresh_ignored_keys(conn, meta)?;
    Ok(())
}

/// Resolve conversion legality from catalog types before scanning for NULLs
/// or choosing a metadata-only change. No data-dependent type dispatch.
#[derive(Clone, Copy, PartialEq)]
enum ColumnConversion {
    Preserve,
    Numeric,
    Text,
    Binary,
    StorageFunction,
    /// The conversion of INSERT ... SELECT.
    Assignment,
}

impl ColumnConversion {
    fn bind(name: &str, source: &SqlType, target: &SqlType) -> Result<Self, SqlError> {
        use SqlType::*;
        if *source == RowVersion {
            return Err(SqlError::new(4928, 16, 1,
                format!("Cannot alter column '{name}' because it is 'timestamp'.")));
        }
        if *target == RowVersion {
            return Err(SqlError::new(4927, 16, 1,
                format!("Cannot alter column '{name}' to be data type timestamp.")));
        }
        if source == target {
            return Ok(Self::Preserve);
        }
        let money = matches!(source, Money | SmallMoney);
        if target.is_numeric() && !money && (source.is_numeric() || source.is_string()) {
            return Ok(Self::Numeric);
        }
        if target.is_string() && (source.is_string() || source.is_integer()
            || matches!(source, Decimal { .. } | Numeric { .. })) {
            return Ok(Self::Text);
        }
        if source.is_binary() && target.is_binary() {
            return Ok(Self::Binary);
        }
        if (*target == UniqueIdentifier && source.is_string())
            || (target.is_datetime() && (source.is_string() || source.is_datetime())
                && !matches!((source, target), (Date, Time(_)) | (Time(_), Date))) {
            return Ok(Self::StorageFunction);
        }
        if *source == Xml && target.is_binary() {
            return Err(SqlError::internal("Unsupported ALTER COLUMN conversion from xml to a binary type."));
        }
        if *source == Xml && target.is_string() {
            return Ok(Self::Assignment);
        }
        source.validate_assignment_pair(target)?;
        if *source == SqlVariant {
            return Err(SqlError::implicit_variant(target.sql_server_name()));
        }
        Ok(Self::Assignment)
    }
}

struct ColumnRewrite<'a> {
    compatibility: i32,
    table: String,
    conversion: ColumnConversion,
    name: &'a str,
    source: &'a SqlType,
    collation: Option<&'static str>,
    target: &'a SqlType,
    nullable: bool,
}

impl ColumnRewrite<'_> {
    fn required(source: &SqlType, target: &SqlType) -> bool {
        // Only widenings with the same representation and checked integer
        // range changes can reuse physical keys. BIT needs normalization.
        if source == target {
            return false;
        }
        match (source, target) {
            (SqlType::VarChar(a), SqlType::VarChar(b))
            | (SqlType::NVarChar(a), SqlType::NVarChar(b))
            | (SqlType::VarBinary(a), SqlType::VarBinary(b)) =>
                b.is_some_and(|limit| a.is_none_or(|old| old > limit)),
            _ => !(source.is_integer() && target.is_integer() && *target != SqlType::Bit),
        }
    }

    fn copy_assigned(&self, conn: &Connection, original: &str, staging: &str, columns: &[String], projection: &str) -> Result<(), SqlError> {
        let mut ctx = BindContext::new(conn, &EmptySessionVars);
        let input = crate::expr::BoundExpr { sql: sqlite_ident(self.name), sql_type: self.source.clone(), nullable: true };
        let page = self.collation.and_then(pockettsql_types::CollationInfo::find).map_or(1252, |info| info.code_page);
        let input = if *self.source == SqlType::Xml {
            // Only CONVERT accepts XML in a query.
            let whole = SqlType::NVarChar(None);
            crate::expr::BoundExpr {
                sql: format!("tsql_convert('{}', {}, 0, 0{})", whole.serialize_spec(), input.sql, crate::expr::conversion_source(self.source, &whole)),
                sql_type: whole, nullable: true,
            }
        } else {
            input
        };
        let value = crate::binder::assignment_sql(input, self.target, page, &self.table, self.name, self.compatibility, &mut ctx)?;
        let values = columns.iter().map(|c| if c.same_name(self.name) { value.clone() } else { sqlite_ident(c) }).collect::<Vec<_>>();
        let params = ctx.params.iter().map(crate::lower::sql_value_to_sqlite_param);
        conn.execute(&format!("INSERT INTO {staging} ({projection}) SELECT {} FROM {original}", values.join(", ")),
            rusqlite::params_from_iter(params)).map(drop).map_err(storage_error)
    }

    fn convert(&self, raw: rusqlite::types::ValueRef<'_>) -> Result<SqlValue, SqlError> {
        let value = crate::lower::sqlite_value_to_sql_value(raw, self.source)?;
        if value.is_null() {
            return Ok(value);
        }
        if self.conversion == ColumnConversion::Numeric {
            return value.coerce_numeric(self.target).map_err(|mut e| {
                if e.number == 245 {
                    e.message = e.message.replacen("the nvarchar value", &format!("the {} value", self.source.sql_server_name()), 1);
                }
                if self.source.is_string() && matches!(e.number, 245 | 8114)
                    && matches!(self.target, SqlType::BigInt | SqlType::Decimal { .. } | SqlType::Numeric { .. } | SqlType::Float | SqlType::Real)
                {
                    let target = if matches!(self.target, SqlType::Decimal { .. } | SqlType::Numeric { .. }) { "numeric" }
                        else { self.target.sql_server_name() };
                    SqlError::new(8114, 16, 5, format!("Error converting data type {} to {target}.", self.source.sql_server_name()))
                } else { e }
            });
        }
        if self.conversion == ColumnConversion::Binary
            && let SqlValue::Binary(mut bytes) = value
        {
            let limit = match self.target {
                SqlType::Binary(n) | SqlType::VarBinary(Some(n)) => usize::from(*n),
                SqlType::VarBinary(None) => bytes.len(),
                _ => return Err(SqlError::internal("Unsupported binary column rewrite.")),
            };
            if bytes.len() > limit {
                return Err(SqlError::truncation(self.compatibility, &self.table, self.name, ""));
            }
            if matches!(self.target, SqlType::Binary(_)) {
                bytes.resize(limit, 0);
            }
            return Ok(SqlValue::Binary(bytes));
        }
        if self.conversion != ColumnConversion::Text {
            return Err(SqlError::internal("Unexpected storage class during column conversion."));
        }
        let mut text = value.to_display_string();
        if self.target.is_ansi()
            && let Some(page) = self.collation.and_then(pockettsql_types::CollationInfo::find).and_then(|info| info.page())
        {
            text = page.fit(&text).into_owned();
        }
        let (width, fixed) = match self.target {
            SqlType::Char(n) | SqlType::NChar(n) => (*n, true),
            SqlType::VarChar(Some(n)) | SqlType::NVarChar(Some(n)) => (*n, false),
            SqlType::VarChar(None) | SqlType::NVarChar(None) => return Ok(SqlValue::String(text)),
            _ => return Err(SqlError::internal("Unsupported column rewrite.")),
        };
        let unicode = matches!(self.target, SqlType::NChar(_) | SqlType::NVarChar(_));
        let assigned = SqlType::checked_text_width(&text, width, unicode, fixed)
            .map_err(|prefix| SqlError::truncation(self.compatibility, &self.table, self.name, prefix))?;
        Ok(SqlValue::String(assigned.into_owned()))
    }
}

impl pockettsql_catalog::schema::TableCopy for ColumnRewrite<'_> {
    fn copy_rows(&self, conn: &Connection, original: &str, staging: &str, columns: &[String], projection: &str) -> Result<(), SqlError> {
        let pos = columns.iter().position(|c| c.same_name(self.name))
            .ok_or_else(|| SqlError::internal("Cannot convert a generated column."))?;
        if self.conversion == ColumnConversion::Assignment {
            return self.copy_assigned(conn, original, staging, columns, projection);
        }
        let via_function = self.conversion == ColumnConversion::StorageFunction;
        let mut markers = vec!["?"; columns.len()];
        let conversion;
        if via_function {
            // Reuse DML conversion including the session DATEFORMAT and target precision.
            let source = if self.source.is_string() { format!(", '~{}'", self.source.serialize_spec()) } else { String::new() };
            conversion = format!("tsql_convert('{}', ?, 0, 0{source})", self.target.serialize_spec());
            markers[pos] = &conversion;
        }
        let markers = markers.join(", ");
        let ended = |e: SqlError| match e.number {
            295 | 8169 => e.with_origin(pockettsql_types::error::ErrorOrigin::Dml),
            _ => e,
        };
        let mut read = conn.prepare(&format!("SELECT {projection} FROM {original}")).map_err(storage_error)?;
        let mut write = conn.prepare(&format!("INSERT INTO {staging} ({projection}) VALUES ({markers})")).map_err(storage_error)?;
        let mut rows = read.query([]).map_err(storage_error)?;
        while let Some(row) = rows.next().map_err(storage_error)? {
            for i in 0..columns.len() {
                let raw = row.get_ref(i).map_err(storage_error)?;
                if i == pos && via_function && let rusqlite::types::ValueRef::Text(text) = raw {
                    crate::lower::storage_text(text, self.target)?;
                }
                if i == pos && !via_function && self.conversion != ColumnConversion::Preserve {
                    let value = self.convert(raw)?;
                    write.raw_bind_parameter(i + 1, crate::lower::sql_value_to_sqlite_param(&value)).map_err(storage_error)?;
                } else {
                    write.raw_bind_parameter(i + 1, raw).map_err(storage_error)?;
                }
            }
            write.raw_execute().map_err(storage_error).map_err(ended)?;
        }
        Ok(())
    }
}

fn rebuild_sqlite_table(
    conn: &Connection,
    phys: &str,
    addition: Option<String>,
    rewrite: Option<ColumnRewrite<'_>>,
    keep_clause: impl Fn(&str) -> bool,
) -> Result<bool, SqlError> {
    let clauses = pockettsql_catalog::schema::table_clauses(conn, phys)?;
    let mut kept: Vec<String> = clauses
        .iter()
        .filter(|c| keep_clause(c))
        .cloned()
        .collect();
    if let Some(edit) = &rewrite {
        let name = sqlite_ident(edit.name);
        let clause = kept.iter_mut().find(|c| c.trim_start().starts_with(&name))
            .ok_or_else(|| SqlError::internal("Missing physical column definition."))?;
        // type [COLLATE name] [NOT NULL] [everything else]
        let old = clause.trim_start()[name.len()..].trim();
        let word = |text: &str| text.find(' ').unwrap_or(text.len());
        let mut end = word(old);
        if !matches!(&old[..end], "TEXT" | "REAL" | "BLOB" | "INTEGER" | "INT") {
            return Err(SqlError::internal("Unsupported source column definition."));
        }
        if let Some(rest) = old[end..].strip_prefix(" COLLATE ") {
            end += " COLLATE ".len() + word(rest);
        }
        let (storage, rest) = old.split_at(end);
        let rest = rest.strip_prefix(" NOT NULL").unwrap_or(rest);
        let declaration = if edit.source == edit.target && edit.collation.is_none() {
            // Only nullability changed. Keep the actual collation and affinity.
            storage.to_owned()
        } else if edit.target.is_string() && let Some(collation) = edit.collation {
            format!("TEXT COLLATE {}", pockettsql_types::collation::comparison_name(collation, edit.target))
        } else {
            sql_type_to_sqlite_affinity(edit.target).to_owned()
        };
        *clause = format!("{name} {declaration}{}{rest}", if edit.nullable { "" } else { " NOT NULL" });
    } else if let Some(clause) = addition {
        kept.push(clause);
    } else if kept.len() == clauses.len() || kept.is_empty() {
        return Ok(false);
    }

    if kept.len() + 1 < clauses.len() {
        return Err(SqlError::internal("Ambiguous physical constraint name."));
    }

    pockettsql_catalog::schema::rebuild_table(
        conn, phys, &kept, rewrite.as_ref().map(|edit| edit as &dyn pockettsql_catalog::schema::TableCopy),
    )?;
    Ok(true)
}

/// Validate existing non-null column values before changing a column's type in `ALTER TABLE ... ALTER COLUMN`.
fn validate_alter_column_existing_rows(
    conn: &Connection,
    physical_table: &str,
    col_name: &str,
    source_ty: &SqlType,
    target_ty: &SqlType,
) -> Result<(), SqlError> {
    let integer = matches!(target_ty, SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt);
    let is_dt_check = matches!(target_ty, SqlType::DateTime | SqlType::SmallDateTime);
    if !integer && !is_dt_check {
        return Ok(());
    }

    let sql = format!(
        "SELECT {} FROM {} WHERE {} IS NOT NULL",
        sqlite_ident(col_name),
        sqlite_ident(physical_table),
        sqlite_ident(col_name),
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| SqlError::internal(e.to_string()))?;

    while let Some(row) = rows.next().map_err(|e| SqlError::internal(e.to_string()))? {
        let v = row
            .get_ref(0)
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if integer {
            // A decimal stored as text and a varchar containing digits have distinct
            // conversion rules. Decode using the old catalog before checking the new type.
            crate::lower::sqlite_value_to_sql_value(v, source_ty)?.coerce_numeric(target_ty)?;
        } else if is_dt_check
            && let rusqlite::types::ValueRef::Text(b) = v
        {
            let s = crate::lower::storage_text(b, target_ty)?.trim();
            if let Some(dt) = parse_datetime_any(s) {
                let y = dt.year();
                if matches!(target_ty, SqlType::DateTime) && !(1753..=9999).contains(&y) {
                    return Err(SqlError::new(
                        517,
                        16,
                        1,
                        "Adding a value to a 'datetime' column caused an overflow.",
                    ));
                }
                if matches!(target_ty, SqlType::SmallDateTime)
                    && pockettsql_catalog::functions::round_smalldatetime(dt).is_err()
                {
                    return Err(SqlError::new(
                        517,
                        16,
                        1,
                        "Adding a value to a 'smalldatetime' column caused an overflow.",
                    ));
                }
            }
        }
    }
    Ok(())
}
