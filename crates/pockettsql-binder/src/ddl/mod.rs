use pockettsql_types::collation::Name;
use chrono::{Datelike, Utc};
use pockettsql_catalog::{
    ColumnCatalogMeta, TableMeta, ensure_schema, find_table, parse_datetime_any, physical_table_name,
    record_check_constraint, upsert_temporal_meta,
};
use pockettsql_parser::{IndexKind, definition,
    AlterTableAction, AlterTableStmt, ColumnDef, CreateIndexStmt, CreateTableStmt, Expr,
    ObjectName, OrderByExpr, ReferentialAction, TableConstraint,
};
use pockettsql_types::collation::database_collation;
use pockettsql_types::{SqlError, SqlType, SqlValue, canonical_collation_name};
use rusqlite::{Connection, params};

use crate::binder::{BindContext, EmptySessionVars, ScopeColumn};
use crate::expr::lower_expr;
use crate::lower::{sqlite_ident, sqlite_table_ref};


mod alter_index;
pub mod capture;
mod column_properties;
pub use column_properties::check_column_properties;
mod constraint_names;
mod constraint_state;
pub use constraint_state::{disable_key, disable_references, duplicate_index_key, enable_key, stored_while_disabled};
mod declaration;
pub use declaration::{check_indexes, check_batch, check_own_columns, check_statement, refused_substitution};
mod dependents;
mod determinism;
pub use determinism::is_persisted;
mod binary_references;
pub use binary_references::{reference_equal, refresh_binary_references};
mod foreign_keys;
mod ignored_keys;
mod keys;
pub(crate) use keys::is_key_type;
pub use keys::key_size_limit;
pub use special_indexes::is_columnstore;
mod nullable_keys;
pub mod partitions;
mod rename;
mod row_size;
pub use row_size::check_row_size;
mod special_indexes;
mod system_versioning;
pub use system_versioning::{period_default, refused};
pub use ignored_keys::{declared_ignored_keys, install_ignored_keys, refresh_ignored_keys};
pub use nullable_keys::{create_null_guard, null_guard_identity, remove_null_guard};

pub use constraint_names::generated_name;
pub use rename::{ColumnUse, column_use, rename_column, rename_constraint, rename_index, rename_table};
pub use alter_index::{
    atomic_ddl, execute_alter_table, execute_alter_table_in_database, execute_create_index, execute_create_index_on_meta,
    execute_create_statistics, execute_drop_index, execute_drop_index_on_meta,
    execute_drop_statistics, index_not_allowed, validate_table_constraints_in_conn,
};

pub fn execute_create_schema(conn: &Connection, name: &str) -> Result<(), SqlError> {
    let existing: Option<i64> = conn
        .query_row(
            "SELECT schema_id FROM __sys_schemas WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
            |r| r.get(0),
        )
        .ok();
    if existing.is_some() {
        let first = if ["dbo", "sys", "guest", "information_schema"].iter().any(|s| s.same_name(name)) {
            SqlError::new(2760, 16, 1, format!(
                "The specified schema name \"{name}\" either does not exist or you do not have permission to use it."))
        } else {
            SqlError::object_already_exists(name)
        };
        return Err(first.followed_by(SqlError::new(2759, 16, 0, "CREATE SCHEMA failed due to previous errors.")));
    }
    ensure_schema(conn, name)?;
    Ok(())
}

pub fn execute_drop_schema(conn: &Connection, name: &str, if_exists: bool) -> Result<(), SqlError> {
    if matches!(
        name.name_key().as_str(),
        "dbo" | "sys" | "information_schema" | "guest"
    ) {
        return Err(SqlError::new(
            15151,
            16,
            1,
            format!(
                "Cannot drop the schema '{name}', because it does not exist or you do not have permission."
            ),
        ));
    }
    let schema_id: Option<i64> = conn
        .query_row(
            "SELECT schema_id FROM __sys_schemas WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
            |r| r.get(0),
        )
        .ok();
    let Some(sid) = schema_id else {
        if if_exists {
            return Ok(());
        }
        return Err(SqlError::new(
            15151,
            16,
            1,
            format!(
                "Cannot drop the schema '{name}', because it does not exist or you do not have permission."
            ),
        ));
    };
    let ref_queries = [
        "SELECT name FROM __sys_tables WHERE schema_id = ?1 LIMIT 1",
        "SELECT name FROM __sys_modules WHERE schema_id = ?1 LIMIT 1",
        "SELECT name FROM __sys_sequences WHERE schema_id = ?1 LIMIT 1",
        "SELECT name FROM __sys_table_types WHERE schema_id = ?1 LIMIT 1",
        "SELECT name FROM __sys_alias_types WHERE schema_id = ?1 LIMIT 1",
        "SELECT name FROM __sys_synonyms WHERE schema_id = ?1 LIMIT 1",
    ];
    for q in ref_queries {
        if let Ok(obj) = conn.query_row(q, params![sid], |r| r.get::<_, String>(0)) {
            return Err(SqlError::new(
                3729,
                16,
                1,
                format!("Cannot drop schema '{name}' because it is being referenced by object '{obj}'."),
            ));
        }
    }
    conn.execute("DELETE FROM __sys_schemas WHERE schema_id = ?1", params![sid])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn execute_create_table(conn: &Connection, stmt: &CreateTableStmt, database: &str) -> Result<(), SqlError> {
    atomic_ddl(conn, || {
        system_versioning::check_definition(stmt, database)?;
        create_table_inner(conn, stmt, &[], database)
    })
}

/// SELECT INTO copies stored column values before enabling generated
/// writes. Never publish a table with only a prefix of the source rows.
pub fn create_table_with_initial_rows(
    conn: &Connection, stmt: &CreateTableStmt, rows: &[Vec<SqlValue>],
) -> Result<(), SqlError> {
    atomic_ddl(conn, || create_table_inner(conn, stmt, rows, ""))
}

pub fn seed_copied_stamps(conn: &Connection, temporary: bool, rows: &[Vec<SqlValue>], index: usize) -> Result<(), SqlError> {
    let mut floor = 0;
    for row in rows {
        match &row[index] {
            SqlValue::Null => continue,
            SqlValue::Binary(bytes) => {
                let raw = bytes.as_slice().try_into().map_err(|_| SqlError::internal("Invalid ROWVERSION width."))?;
                let token = i64::try_from(u64::from_be_bytes(raw))
                    .map_err(|_| SqlError::arithmetic_overflow("ROWVERSION exceeds storage range."))?;
                floor = floor.max(token);
            }
            _ => return Err(SqlError::internal("Invalid ROWVERSION representation.")),
        }
    }
    if floor > 0 { pockettsql_catalog::schema::advance_rowversion(conn, temporary, floor)?; }
    Ok(())
}

pub fn populate_new_table(
    conn: &Connection, phys: &str, columns: &[ColumnDef], rows: &[Vec<SqlValue>],
) -> Result<(), SqlError> {
    if rows.is_empty() { return Ok(()); }
    let names = columns.iter().map(|c| sqlite_ident(&c.name)).collect::<Vec<_>>().join(",");
    let params = vec!["?"; columns.len()].join(",");
    let sql = format!("INSERT INTO {} ({names}) VALUES ({params})", sqlite_table_ref(phys));
    let mut insert = conn.prepare(&sql).map_err(|e| SqlError::internal(e.to_string()))?;
    for row in rows {
        insert.execute(rusqlite::params_from_iter(row.iter().map(crate::lower::sql_value_to_sqlite_param)))
            .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

fn primary_key(
    table: &ObjectName,
    columns: &[ColumnDef],
    constraints: &[TableConstraint],
) -> Result<(Vec<String>, Option<String>), SqlError> {
    if let Some(col) = columns.iter().find(|c| c.duplicate_primary_key) {
        return Err(
            SqlError::new(
                8148,
                16,
                1,
                format!(
                    "More than one column PRIMARY KEY constraint specified for column '{}', table '{}'.",
                    col.name,
                    table.display()
                ),
            )
            .followed_by(SqlError::new(
                8110,
                16,
                1,
                format!("Cannot add multiple PRIMARY KEY constraints to table '{}'.", table.display()),
            )),
        );
    }
    let mut keys = constraints.iter().filter_map(|c| match c {
        TableConstraint::PrimaryKey { columns, name, .. } => Some((columns.clone(), name.clone())),
        _ => None,
    }).chain(columns.iter().filter(|c| c.is_primary_key)
        .map(|c| (vec![c.name.clone()], c.pk_constraint_name.clone())));
    let (names, name) = keys.next().unwrap_or_default();
    if keys.next().is_some() {
        return Err(SqlError::new(8110, 16, 0, format!(
            "Cannot add multiple PRIMARY KEY constraints to table '{}'.", table.display())));
    }
    Ok((names, name))
}

fn create_table_inner(
    conn: &Connection, stmt: &CreateTableStmt, rows: &[Vec<SqlValue>], database: &str,
) -> Result<(), SqlError> {
    let schema_name = stmt.name.schema_name().unwrap_or("dbo");
    let table_name = stmt.name.table_name();

    if find_table(conn, schema_name, table_name)?.is_some() {
        return Err(SqlError::object_already_exists(table_name));
    }

    declaration::check_table(stmt)?;
    declaration::check_columns_size(stmt.name.table_name(), &stmt.columns)?;
    check_column_properties(table_name, &stmt.columns)?;
    validate_rowversion_count(stmt.name.table_name(), stmt.columns.iter().map(|col| (col.name.as_str(), &col.sql_type)))?;

    let schema_id = ensure_schema(conn, schema_name)?;
    let mut declarations = constraint_names::Declarations::default();
    for col in &stmt.columns {
        declarations.column(&stmt.name, col)?;
    }
    for constraint in &stmt.constraints {
        declarations.constraint(constraint)?;
    }
    declarations.check_schema(conn, schema_id, table_name)?;
    let (stmt, generated) = &name_constraints(conn, schema_id, stmt)?;
    let bare_phys = physical_table_name(schema_name, table_name);
    let raw_fg = stmt
        .filegroup
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("PRIMARY");
    let filegroup = if raw_fg.eq_ignore_ascii_case("PRIMARY") {
        "PRIMARY".to_string()
    } else {
        raw_fg.to_string()
    };
    let mut phys = bare_phys.clone();
    if !filegroup.eq_ignore_ascii_case("PRIMARY") {
        let fg_safe: String = filegroup
            .name_key()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
            .collect();
        let expected_alias = format!("fg_{fg_safe}");
        if let Ok(mut st) = conn.prepare("PRAGMA database_list")
            && let Ok(rows) = st.query_map([], |r| r.get::<_, String>(1))
        {
            for alias in rows.flatten() {
                if alias.same_name(&expected_alias) {
                    phys = format!("{alias}.{bare_phys}");
                    break;
                }
            }
        }
    }

    let (table_pk_cols, pk_custom_name) = primary_key(&stmt.name, &stmt.columns, &stmt.constraints)?;
    let table_col_scope = DdlScope::definitions(&stmt.columns, conn);
    let constraint_scope = DdlScope::complete(&stmt.columns, conn, &table_col_scope)?;
    // SQLite accepts no generated column in a PRIMARY KEY clause.
    let separate_pk = table_pk_cols.iter().any(|name| is_computed(&stmt.columns, name));
    let explicit_unique = stmt.columns.iter().filter(|c| c.uq_clustered).count()
        + stmt.constraints.iter().filter(|c| matches!(c, TableConstraint::Unique { clustered: Some(true), .. })).count()
        + declaration::inline_indexes(&stmt.constraints).filter(|c| c.index.clustered).count();
    let mut pk_mode = stmt.columns.iter().find_map(|c| c.pk_clustered);
    let mut pk_desc = &[][..];
    for constraint in &stmt.constraints {
        if let TableConstraint::PrimaryKey { clustered, descending, .. } = constraint {
            pk_mode = *clustered;
            pk_desc = descending;
        }
    }
    let pk_clustered = !table_pk_cols.is_empty() && pk_mode.unwrap_or(explicit_unique == 0);
    let single_pk = table_pk_cols.len() == 1;
    let mut col_defs_sql = Vec::with_capacity(stmt.columns.len() + stmt.constraints.len());
    let mut resolved = Vec::with_capacity(stmt.columns.len());

    for col in &stmt.columns {
        let is_pk_col = table_pk_cols
            .iter()
            .any(|p| p.same_name(&col.name));
        let mut bound = build_column_sql_with_scope_named(
            col,
            is_pk_col,
            single_pk,
            conn,
            &table_col_scope,
            Some(table_name),
        )?;
        col_defs_sql.push(std::mem::take(&mut bound.sql));
        resolved.push(bound);
    }
    let key_column = |name: &str| stmt.columns.iter().position(|c| c.name.same_name(name)).map(|i| {
        (resolved[i].ty.clone(), stmt.columns[i].nullable == Some(true) && stmt.columns[i].computed_expr.is_none())
    });
    let size = |name: &str, columns: &[String], clustered| keys::check_key_size(
        name, columns.iter().filter_map(|c| key_column(c)).map(|(ty, _)| ty), clustered);
    keys::check_key_columns(table_name, &table_pk_cols, true, key_column)?;
    size(pk_custom_name.as_deref().unwrap_or_default(), &table_pk_cols, pk_clustered)?;
    for column in stmt.columns.iter().filter(|c| c.is_unique) {
        let columns = std::slice::from_ref(&column.name);
        keys::check_key_columns(table_name, columns, false, key_column)?;
        size(column.uq_constraint_name.as_deref().unwrap_or_default(), columns, column.uq_clustered)?;
    }
    for constraint in &stmt.constraints {
        if let TableConstraint::Unique { name, columns, clustered, .. } = constraint {
            keys::check_key_columns(table_name, columns, false, key_column)?;
            size(name.as_deref().unwrap_or_default(), columns, clustered.unwrap_or(false))?;
        }
    }

    let mut foreign_keys = Vec::new();
    // Give inline declarations a named physical table clause so
    // constraint removal can address just that key, including after reopen.
    for col in &stmt.columns {
        if let Some(fk) = &col.references {
            let columns = std::slice::from_ref(&col.name);
            let name = constraint_name(&col.fk_constraint_name)?;
            foreign_keys.push((name, columns, fk));
        }
        if let Some(check) = &col.check_expr {
            let name = constraint_name(&col.check_constraint_name)?;
            let sql = lower_ddl_expr(check, conn, &constraint_scope)?;
            col_defs_sql.push(format!("CONSTRAINT {} CHECK ({sql})", sqlite_ident(&name)));
        }
        if col.is_unique && !col.is_primary_key {
            let name = constraint_name(&col.uq_constraint_name)?;
            col_defs_sql.push(format!("CONSTRAINT {} UNIQUE ({})", sqlite_ident(&name), sqlite_ident(&col.name)));
        }
    }

    // Add composite PK or non-inline constraints
    if separate_pk {
        // The key becomes an index after the table exists.
    } else if table_pk_cols.len() > 1 {
        let cols: Vec<String> = table_pk_cols.iter().map(|c| sqlite_ident(c)).collect();
        if let Some(pkn) = &pk_custom_name {
            col_defs_sql.push(format!("CONSTRAINT {} PRIMARY KEY ({})", sqlite_ident(pkn), cols.join(", ")));
        } else {
            col_defs_sql.push(format!("PRIMARY KEY ({})", cols.join(", ")));
        }
    } else if table_pk_cols.len() == 1 {
        let pk_name = &table_pk_cols[0];
        let pk_col_def = stmt.columns.iter().find(|c| c.name.same_name(pk_name));
        let handled_inline = pk_col_def
            .map(|c| c.is_primary_key || (c.identity.is_some() && c.sql_type.is_integer()))
            .unwrap_or(false);
        if !handled_inline {
            if let Some(pkn) = &pk_custom_name {
                col_defs_sql.push(format!("CONSTRAINT {} PRIMARY KEY ({})", sqlite_ident(pkn), sqlite_ident(pk_name)));
            } else {
                col_defs_sql.push(format!("PRIMARY KEY ({})", sqlite_ident(pk_name)));
            }
        }
    }

    for constraint in &stmt.constraints {
        match constraint {
            TableConstraint::PrimaryKey { .. } => {}
            TableConstraint::Unique { name, columns, .. } => {
                let uq_name = constraint_name(name)?;
                let cols: Vec<String> = columns.iter().map(|c| sqlite_ident(c)).collect();
                col_defs_sql.push(format!("CONSTRAINT {} UNIQUE ({})", sqlite_ident(&uq_name), cols.join(", ")));
            }
            TableConstraint::ForeignKey {
                name,
                columns,
                references,
            } => {
                let name = constraint_name(name)?;
                foreign_keys.push((name, columns.as_slice(), references));
            }
            TableConstraint::Check { name, expr } => {
                let ck_name = constraint_name(name)?;
                let check_sql = lower_ddl_expr(expr, conn, &constraint_scope)?;
                col_defs_sql.push(format!("CONSTRAINT {} CHECK ({check_sql})", sqlite_ident(&ck_name)));
            }
            TableConstraint::Default { .. } | TableConstraint::Index(_) => {}
        }
    }

    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    conn.execute(
        "INSERT INTO __sys_tables (schema_id, name, physical_name, create_date, modify_date, is_user_table, filegroup) VALUES (?1, ?2, ?3, ?4, ?4, 1, ?5)",
        params![schema_id, table_name, phys, now, filegroup],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;

    let object_id = conn.last_insert_rowid();
    generated.record(object_id)?;

    for (idx, col) in stmt.columns.iter().enumerate() {
        let col_ty = &resolved[idx].ty;
        let is_pk = table_pk_cols
            .iter()
            .any(|p| p.same_name(&col.name));
        let nullable = if is_pk {
            false
        } else {
            resolved[idx].nullable.unwrap_or(true) && system_versioning::declared_end(col).is_none()
        };
        let (is_id, seed, inc) = match col.identity {
            Some((s, i)) => (1i64, s, i),
            None => (0i64, 1, 1),
        };
        let collation = resolved[idx].collation;
        let default_str = catalog_default(col.default.as_ref(), conn)?;
        let (prec, scale) = col_ty.precision_and_scale();

        let (enc_type, enc_type_desc, enc_alg, enc_cek_id) = match &col.encrypted_with {
            Some((cek, etype, alg)) => {
                let cek_id = pockettsql_catalog::tde::find_column_encryption_key_id(conn, cek)?;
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
                generated_always_type, is_hidden, is_rowguidcol, is_sparse, user_type_id
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29)
            "#,
            params![
                object_id,
                (idx + 1) as i32,
                col.name,
                col_ty.serialize_spec(),
                col_ty.system_type_id() as i32,
                col_ty.max_length_bytes() as i32,
                prec,
                scale,
                if nullable { 1 } else { 0 },
                is_id,
                seed,
                inc,
                if is_pk { 1 } else { 0 },
                if col.computed_expr.is_some() { 1 } else { 0 },
                default_str,
                collation,
                col.masking_function,
                enc_type,
                enc_type_desc,
                enc_alg,
                enc_cek_id,
                col.computed_definition,
                col.default_metadata.as_ref().map(|m| &m.definition),
                col.default_metadata.as_ref().and_then(|m| m.name.as_ref()),
                system_versioning::declared_end(col).map_or(0, |end| end as i64),
                col.is_hidden,
                col.is_rowguid,
                col.is_sparse,
                col.user_type.or(resolved[idx].user_type),
            ],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }

    let unique_meta = if stmt.columns.iter().any(|c| c.is_unique)
        || stmt.constraints.iter().any(|c| matches!(c, TableConstraint::Unique { .. }))
    {
        Some(find_table(conn, schema_name, table_name)?.ok_or_else(|| SqlError::invalid_object(table_name))?)
    } else {
        None
    };
    // Index id 1 is reserved for the clustered index, even on a heap.
    let mut next_index_id = 2i32;
    let mut allocate_index = |clustered| {
        if clustered { return 1; }
        let id = next_index_id;
        next_index_id += 1;
        id
    };
    if !table_pk_cols.is_empty() {
        let pk_id = allocate_index(pk_clustered);
        let pk_name = constraint_name(&pk_custom_name)?;
        let pk_ignores = stmt.columns.iter().any(|c| c.is_primary_key && c.ignore_dup_key)
            || stmt.constraints.iter().any(|c| matches!(c, TableConstraint::PrimaryKey { ignore_dup_key: true, .. }));
        conn.execute(
            "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, columns_json, is_clustered, ignore_dup_key) VALUES (?1, ?4, ?2, 1, 1, 0, ?3, ?5, ?6)",
            params![object_id, pk_name, table_pk_cols.join(","), pk_id, pk_clustered, pk_ignores],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;


        for (ord, pk_col) in table_pk_cols.iter().enumerate() {
            if let Some(col_idx) = stmt
                .columns
                .iter()
                .position(|c| c.name.same_name(pk_col))
            {
                conn.execute(
                    "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key) VALUES (?1, ?4, ?2, ?3, ?2, ?5)",
                    params![object_id, (ord + 1) as i32, (col_idx + 1) as i32, pk_id, pk_desc.get(ord).copied().unwrap_or(false)],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
        }
    }

    // Resolve references after staging the columns and ordered primary key
    // in the DDL savepoint. Self-references now use the same catalog lookup
    // as external keys, including REFERENCES without an explicit column list.
    if !foreign_keys.is_empty() {
        let child = find_table(conn, schema_name, table_name)?.ok_or_else(|| SqlError::invalid_object(table_name))?;
        for (name, columns, target) in &foreign_keys {
            col_defs_sql.extend(declare_foreign_key(conn, &child, &foreign_keys::Declaration {
                name, table: &stmt.name, columns, target,
            })?);
        }
    }
    let create_sql = format!(
        "CREATE TABLE {} ({})",
        sqlite_table_ref(&phys),
        col_defs_sql.join(", ")
    );
    conn.execute_batch(&create_sql)
        .map_err(|e| SqlError::internal(format!("CREATE TABLE failed: {e}")))?;
    if !foreign_keys.is_empty() {
        refresh_binary_references(conn)?;
    }
    if separate_pk {
        let meta = find_table(conn, schema_name, table_name)?.ok_or_else(|| SqlError::invalid_object(table_name))?;
        conn.execute_batch(&keys::storage_index_sql(&meta, &constraint_name(&pk_custom_name)?, &table_pk_cols))
            .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    if !table_pk_cols.is_empty() {
        let meta = find_table(conn, schema_name, table_name)?.ok_or_else(|| SqlError::invalid_object(table_name))?;
        create_null_guard(conn, &meta, &constraint_name(&pk_custom_name)?, &table_pk_cols, None, true)?;
    }

    for (col_idx, col) in stmt.columns.iter().enumerate() {
        if col.is_unique && !col.is_primary_key {
            let uq_name = constraint_name(&col.uq_constraint_name)?;
            if let Some(meta) = &unique_meta {
                create_null_guard(conn, meta, &uq_name, std::slice::from_ref(&col.name), None, true)?;
            }
            let idx_id = allocate_index(col.uq_clustered);
            conn.execute(
                "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, columns_json, is_clustered, ignore_dup_key) VALUES (?1, ?2, ?3, 1, 0, 1, ?4, ?2=1, ?5)",
                params![object_id, idx_id, uq_name, col.name, col.ignore_dup_key],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
            conn.execute(
                "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key) VALUES (?1, ?2, 1, ?3, 1, 0)",
                params![object_id, idx_id, (col_idx + 1) as i32],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;

        }
    }
    for constraint in &stmt.constraints {
        if let TableConstraint::Unique { name, columns, clustered, descending, ignore_dup_key, .. } = constraint {
            let uq_name = constraint_name(name)?;
            if let Some(meta) = &unique_meta {
                create_null_guard(conn, meta, &uq_name, columns, None, true)?;
            }
            let idx_id = allocate_index(clustered.unwrap_or(false));
            conn.execute(
                "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, columns_json, is_clustered, ignore_dup_key) VALUES (?1, ?2, ?3, 1, 0, 1, ?4, ?2=1, ?5)",
                params![object_id, idx_id, uq_name, columns.join(","), ignore_dup_key],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
            for (ord, uq_col) in columns.iter().enumerate() {
                if let Some(col_idx) = stmt
                    .columns
                    .iter()
                    .position(|c| c.name.same_name(uq_col))
                {
                    conn.execute(
                        "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key) VALUES (?1, ?2, ?3, ?4, ?3, ?5)",
                        params![object_id, idx_id, (ord + 1) as i32, (col_idx + 1) as i32, descending[ord]],
                    )
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                }
            }

        }
    }

    // Record Check constraints in __sys_check_constraints
    for (idx, col) in stmt.columns.iter().enumerate() {
        if let Some(ck) = &col.check_expr {
            let ck_sql = lower_ddl_expr(ck, conn, &constraint_scope)?;
            let ck_name = constraint_name(&col.check_constraint_name)?;
            record_check_constraint(conn, object_id, (idx + 1) as i32, &ck_name, &format!("({ck_sql})"), definition::definition(ck).as_deref())?;
        }
    }
    for constraint in &stmt.constraints {
        if let TableConstraint::Check { name, expr } = constraint {
            let ck_sql = lower_ddl_expr(expr, conn, &constraint_scope)?;
            let ck_name = constraint_name(name)?;
            let used = constraint_names::single_column(expr, conn, &constraint_scope, stmt.columns.iter().map(|c| c.name.as_str()))?;
            let column = used.and_then(|name| stmt.columns.iter().position(|c| c.name == name)).map_or(0, |i| i as i32 + 1);
            record_check_constraint(conn, object_id, column, &ck_name, &format!("({ck_sql})"), definition::definition(expr).as_deref())?;
        }
    }

    populate_new_table(conn, &phys, &stmt.columns, rows)?;

    // Auto-increment ROWVERSION / TIMESTAMP triggers
    for (index, col) in stmt.columns.iter().enumerate() {
        if matches!(col.sql_type, SqlType::RowVersion) {
            let key = pockettsql_catalog::schema::storage_rowid(stmt.columns.iter().map(|c| c.name.as_str()))?;
            pockettsql_catalog::schema::install_rowversion(conn, &phys, &col.name, key, false)?;
            seed_copied_stamps(conn, false, rows, index)?;
        }
    }

    if stmt.partitioned_on.is_some() || stmt.filegroup.is_some()
        || stmt.columns.iter().any(|c| c.pk_data_space.is_some() || c.uq_data_space.is_some())
        || stmt.constraints.iter().any(|c| matches!(c,
            TableConstraint::PrimaryKey { data_space: Some(_), .. } | TableConstraint::Unique { data_space: Some(_), .. }))
    {
        let meta = find_table(conn, schema_name, table_name)?.ok_or_else(|| SqlError::invalid_object(table_name))?;
        partitions::place_table(conn, &meta, stmt)?;
    }

    if declaration::inline_indexes(&stmt.constraints).next().is_some() {
        let meta = find_table(conn, schema_name, table_name)?
            .ok_or_else(|| SqlError::invalid_object(&stmt.name.display()))?;
        for inline in declaration::inline_indexes(&stmt.constraints).rev() {
            execute_create_index_on_meta(conn, &meta, &inline.on(stmt.name.clone()), true)?;
        }
    }
    number_indexes(conn, object_id, stmt, &pk_custom_name)?;

    if stmt.period_system_time.is_some() {
        let find = || find_table(conn, schema_name, table_name)?.ok_or_else(|| SqlError::invalid_object(table_name));
        if stmt.system_versioning {
            system_versioning::start(conn, database, &find()?, stmt.history_table.as_ref(), true)?;
        }
        system_versioning::install_triggers(conn, &find()?)?;
    }

    if stmt.columns.iter().any(|c| c.identity.is_some()) {
        let table = find_table(conn, schema_name, table_name)?
            .ok_or_else(|| SqlError::invalid_object(table_name))?;
        pockettsql_catalog::schema::install_identity_state(conn, &table)?;
    }
    if !declared_ignored_keys(&stmt.columns, &stmt.constraints, None).is_empty() {
        let table = find_table(conn, schema_name, table_name)?
            .ok_or_else(|| SqlError::invalid_object(table_name))?;
        refresh_ignored_keys(conn, &table)?;
    }
    Ok(())
}

/// Number the nonclustered indexes like the server: the constraints and the
/// indexes of the statement together, from the last to the first.
fn number_indexes(conn: &Connection, object_id: i64, stmt: &CreateTableStmt, primary: &Option<String>) -> Result<(), SqlError> {
    let mut names: Vec<&str> = Vec::new();
    for column in &stmt.columns {
        if column.is_primary_key {
            names.extend(primary.as_deref());
        } else if column.is_unique {
            names.extend(column.uq_constraint_name.as_deref());
        }
        names.extend(declaration::inline_indexes(&stmt.constraints)
            .filter(|inline| inline.column.as_deref() == Some(column.name.as_str())).map(|inline| inline.index.name.as_str()));
    }
    names.extend(stmt.constraints.iter().filter_map(|constraint| match constraint {
        TableConstraint::PrimaryKey { .. } => primary.as_deref(),
        TableConstraint::Unique { name, .. } => name.as_deref(),
        TableConstraint::Index(inline) if inline.column.is_none() => Some(inline.index.name.as_str()),
        _ => None,
    }));
    let mut stmt = conn.prepare("SELECT index_id, name FROM __sys_indexes WHERE object_id=?1 AND index_id>1 ORDER BY index_id")
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let mut current = stmt.query_map([object_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .and_then(Iterator::collect::<Result<Vec<(i64, String)>, _>>).map_err(|e| SqlError::internal(e.to_string()))?;
    let ids: Vec<i64> = current.iter().map(|(id, _)| *id).collect();
    current.sort_by_key(|(_, name)| std::cmp::Reverse(names.iter().position(|known| known.same_name(name))));
    let moved: Vec<(i64, i64)> = current.iter().zip(ids).map(|((old, _), new)| (*old, new)).filter(|(old, new)| old != new).collect();
    // The ids are unique, so that they move over negative numbers.
    let steps = moved.iter().map(|(old, new)| (*old, -new)).chain(moved.iter().map(|(_, new)| (-new, *new)));
    for (from, to) in steps {
        for (table, object, index) in [
            ("__sys_indexes", "object_id", "index_id"),
            ("__sys_index_columns", "object_id", "index_id"),
            ("__sys_fks", "referenced_object_id", "key_index_id"),
        ] {
            conn.execute(&format!("UPDATE {table} SET {index}=?3 WHERE {object}=?1 AND {index}=?2"), params![object_id, from, to])
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
    }
    Ok(())
}

/// The type of a column, which a computed expression decides, and its catalog
/// default.
pub type TempColumn = (SqlType, Option<String>, Option<&'static str>);

pub fn build_temp_table_ddl(
    table: &str,
    phys: &str,
    columns: &[ColumnDef],
    constraints: &[TableConstraint],
    conn: &Connection,
) -> Result<(String, Vec<TempColumn>), SqlError> {
    validate_identity_count(phys, columns.iter().filter(|c| c.identity.is_some()).count())?;
    validate_rowversion_count(table, columns.iter().map(|col| (col.name.as_str(), &col.sql_type)))?;
    let (table_pk_cols, _) = primary_key(&ObjectName::single(table), columns, constraints)?;
    let single_pk = table_pk_cols.len() == 1;
    check_computed(conn, table, columns, constraints)?;
    let scope = DdlScope::definitions(columns, conn);
    let constraint_scope = DdlScope::complete(columns, conn, &scope)?;
    let mut parts = Vec::with_capacity(columns.len() + 1);
    let mut types = Vec::with_capacity(columns.len());
    for col in columns {
        let is_pk_col = table_pk_cols
            .iter()
            .any(|p| p.same_name(&col.name));
        let bound = build_column_sql_with_scope_named(col, is_pk_col, single_pk, conn, &scope, None)?;
        parts.push(bound.sql);
        types.push((bound.ty, catalog_default(col.default.as_ref(), conn)?, bound.collation));
    }
    let key_column = |name: &str| columns.iter().position(|c| c.name.same_name(name)).map(|i| {
        (types[i].0.clone(), columns[i].nullable == Some(true) && columns[i].computed_expr.is_none())
    });
    keys::check_key_columns(table, &table_pk_cols, true, key_column)?;
    for constraint in constraints {
        if let TableConstraint::Unique { columns, .. } = constraint {
            keys::check_key_columns(table, columns, false, key_column)?;
        }
    }
    let inline_pk = single_pk && columns.iter().any(|c| {
        c.computed_expr.is_none() && c.name.same_name(&table_pk_cols[0])
            && (c.is_primary_key || (c.identity.is_some() && c.sql_type.is_integer()))
    });
    if !table_pk_cols.is_empty() && !inline_pk {
        let cols: Vec<String> = table_pk_cols.iter().map(|c| sqlite_ident(c)).collect();
        // SQLite accepts no generated column in a PRIMARY KEY clause.
        let kind = if table_pk_cols.iter().any(|name| is_computed(columns, name)) { "UNIQUE" } else { "PRIMARY KEY" };
        parts.push(format!("{kind} ({})", cols.join(", ")));
    }
    for constraint in constraints {
        if let TableConstraint::Unique { columns, .. } = constraint {
            let keys: Vec<_> = columns.iter().map(|c| sqlite_ident(c)).collect();
            parts.push(format!("UNIQUE ({})", keys.join(", ")));
        }
        if let TableConstraint::Check { name, expr } = constraint {
            let name = name.as_deref().map(|n| format!("CONSTRAINT {} ", sqlite_ident(n))).unwrap_or_default();
            parts.push(format!("{name}CHECK ({})", lower_ddl_expr(expr, conn, &constraint_scope)?));
        }
    }
    Ok((format!(
        "CREATE TEMP TABLE {} ({})",
        sqlite_ident(phys),
        parts.join(", ")
    ), types))
}

/// The columns of a table variable with the types and the nullability that
/// aliases, keys, identities and computed expressions decide.
pub fn declared_columns(
    columns: &[ColumnDef], constraints: &[TableConstraint], conn: &Connection,
) -> Result<Vec<ColumnDef>, SqlError> {
    let mut resolved = columns.to_vec();
    for column in resolved.iter_mut().filter(|c| c.computed_expr.is_none()) {
        let (ty, nullable) = pockettsql_catalog::resolve_sql_type_alias(conn, &column.sql_type)?;
        let required = column.identity.is_some() || column.is_primary_key || ty == SqlType::RowVersion
            || constraints.iter().any(|c| matches!(c, TableConstraint::PrimaryKey { columns: keys, .. }
                if keys.iter().any(|k| k.same_name(&column.name))));
        column.nullable = if required { Some(false) } else { column.nullable.or(nullable).or(Some(true)) };
        column.sql_type = ty;
    }
    if resolved.iter().any(|c| c.computed_expr.is_some()) {
        let scope = DdlScope::complete(&resolved, conn, &DdlScope::definitions(&resolved, conn))?;
        for column in resolved.iter_mut().filter(|c| c.computed_expr.is_some()) {
            if let Some(found) = scope.columns.iter().find(|c| c.display_name.same_name(&column.name)) {
                column.sql_type = found.sql_type.clone();
                column.nullable = Some(column.nullable != Some(false) && !column.is_primary_key && found.nullable);
            }
        }
    }
    Ok(resolved)
}

/// How ALTER TABLE fills one column of the new storage of a temporary table.
pub enum TempSource<'a> {
    Column(&'a pockettsql_catalog::ColumnCatalogMeta),
    Default,
    /// A nullable column does not apply its default to existing rows.
    Null,
    Identity { seed: i64, increment: i64 },
}

/// The statement that copies the rows of a temporary table to its new storage.
pub fn temp_copy_sql(
    conn: &Connection, old: &TableMeta, new: &TableMeta, sources: &[(usize, TempSource<'_>)],
) -> Result<(String, Vec<SqlValue>), SqlError> {
    let mut ctx = BindContext::new(conn, &EmptySessionVars);
    let mut names = Vec::with_capacity(sources.len());
    let mut values = Vec::with_capacity(sources.len());
    for (index, source) in sources {
        let target = &new.columns[*index];
        names.push(sqlite_ident(&target.name));
        values.push(match source {
            TempSource::Column(from) if from.sql_type == target.sql_type => sqlite_ident(&from.name),
            TempSource::Column(from) => {
                let input = crate::expr::BoundExpr {
                    sql: sqlite_ident(&from.name), sql_type: from.sql_type.clone(), nullable: from.nullable,
                };
                crate::binder::checked_assignment(
                    input, &target.sql_type, target.code_page(), &new.schema_name, &new.table_name, &target.name, &mut ctx)?
            }
            TempSource::Default => {
                let default = target.default_expr.as_deref()
                    .ok_or_else(|| SqlError::internal("Missing column default."))?;
                crate::binder::bind_default_assignment(default, &target.name, &target.sql_type, target.code_page(), new, &mut ctx)?
            }
            TempSource::Null => "NULL".to_owned(),
            TempSource::Identity { seed, increment } =>
                format!("{seed} + {increment} * (row_number() OVER (ORDER BY rowid) - 1)"),
        });
    }
    let sql = format!(
        "INSERT INTO temp.{} ({}) SELECT {} FROM temp.{} ORDER BY rowid",
        sqlite_ident(&new.physical_name), names.join(", "), values.join(", "), sqlite_ident(&old.physical_name),
    );
    Ok((sql, ctx.params))
}

/// The storage form of an expression over the columns of a temporary table.
/// Fails when the expression names a column that is not in the list.
pub fn temp_expression_sql(expr: &Expr, columns: &[ColumnDef], conn: &Connection) -> Result<String, SqlError> {
    lower_ddl_expr(expr, conn, &DdlScope::complete(columns, conn, &DdlScope::definitions(columns, conn))?)
}

/// An alias can name a large type.
fn may_be_large(ty: &SqlType) -> bool {
    !(ty.is_numeric() || ty.is_datetime() || matches!(ty, SqlType::UniqueIdentifier | SqlType::RowVersion | SqlType::SqlVariant
        | SqlType::Char(_) | SqlType::NChar(_) | SqlType::Binary(_)
        | SqlType::VarChar(Some(_)) | SqlType::NVarChar(Some(_)) | SqlType::VarBinary(Some(_))))
}

fn is_computed(columns: &[ColumnDef], name: &str) -> bool {
    columns.iter().any(|c| c.computed_expr.is_some() && c.name.same_name(name))
}

/// The constraints that a computed column accepts depend on PERSISTED.
fn check_computed(conn: &Connection, table: &str, columns: &[ColumnDef], constraints: &[TableConstraint]) -> Result<(), SqlError> {
    let indexed = |name: &str| declaration::inline_indexes(constraints)
        .any(|i| i.column.as_deref().is_some_and(|c| c.same_name(name)));
    for column in columns.iter().filter(|c| c.computed_expr.is_some()) {
        let stored = column.check_expr.is_some() || column.references.is_some() || column.nullable == Some(false);
        if column.default.is_some() || column.identity.is_some() || column.nullable == Some(true)
            || stored && !column.persisted || indexed(&column.name)
        {
            return Err(SqlError::new(8183, 16, 1,
                "Only UNIQUE or PRIMARY KEY constraints can be created on computed columns, while CHECK, FOREIGN KEY, and NOT NULL constraints require that computed columns be persisted."));
        }
    }
    determinism::check_declared(conn, table, columns, constraints)?;
    for constraint in constraints {
        if let TableConstraint::ForeignKey { columns: names, .. } = constraint
            && let Some(name) = names.iter().find(|name| columns.iter()
                .any(|c| c.computed_expr.is_some() && !c.persisted && c.name.same_name(name)))
        {
            return Err(not_persisted(name, table, "FOREIGN KEY CONSTRAINT"));
        }
    }
    Ok(())
}

fn not_persisted(column: &str, table: &str, kind: &str) -> SqlError {
    SqlError::new(1764, 16, 1, format!(
        "Computed Column '{column}' in table '{table}' is invalid for use in '{kind}' because it is not persisted."))
        .with_origin(pockettsql_types::error::ErrorOrigin::ConstraintCreation {
            summary_state: u8::from(kind.starts_with("FOREIGN")), local_binding: true,
        })
}

/// `name_constraints` gave every constraint a name.
fn constraint_name(name: &Option<String>) -> Result<String, SqlError> {
    name.clone().ok_or_else(|| SqlError::internal("A constraint has no name."))
}

fn name_constraints<'a>(
    conn: &'a Connection, schema: i64, stmt: &'a CreateTableStmt,
) -> Result<(CreateTableStmt, constraint_names::Generator<'a>), SqlError> {
    let previous: i64 = conn.query_row(
        "SELECT COALESCE(MAX(seq), 0) FROM main.sqlite_sequence WHERE name='__sys_tables'", [], |r| r.get(0),
    ).map_err(|e| SqlError::internal(e.to_string()))?;
    let mut generator = constraint_names::Generator::new(conn, schema, stmt.name.table_name(), previous + 1);
    let mut stmt = stmt.clone();
    for column in &mut stmt.columns {
        generator.column(column)?;
    }
    if stmt.text_place && !stmt.columns.iter().any(|c| may_be_large(&c.sql_type)) {
        return Err(SqlError::new(1709, 16, 1,
            "Cannot use TEXTIMAGE_ON when a table has no text, ntext, image, varchar(max), nvarchar(max), non-FILESTREAM varbinary(max), xml or large CLR type columns."));
    }
    check_computed(conn, stmt.name.table_name(), &stmt.columns, &stmt.constraints)?;
    let scope = DdlScope::complete(&stmt.columns, conn, &DdlScope::definitions(&stmt.columns, conn))?;
    for column in &stmt.columns {
        constraint_names::check_own_column(column, stmt.name.table_name(), conn, &scope,
            stmt.columns.iter().map(|c| c.name.as_str()))?;
    }
    for constraint in &stmt.constraints {
        if let TableConstraint::Check { expr, .. } = constraint {
            let sql = lower_ddl_expr(expr, conn, &scope)?;
            for column in stmt.columns.iter().filter(|c| c.computed_expr.is_some() && !c.persisted) {
                if dependents::uses(&sql, &column.name)? {
                    return Err(not_persisted(&column.name, stmt.name.table_name(), "CHECK CONSTRAINT"));
                }
            }
        }
    }
    for constraint in &mut stmt.constraints {
        generator.constraint(constraint, |expr| constraint_names::single_column(
            expr, conn, &scope, stmt.columns.iter().map(|c| c.name.as_str())))?;
    }
    Ok((stmt, generator))
}

/// Record a foreign key and return its clause in the table definition, if
/// SQLite checks it.
fn declare_foreign_key(
    conn: &Connection, child: &TableMeta, key: &foreign_keys::Declaration<'_>,
) -> Result<Option<String>, SqlError> {
    let (target, names) = foreign_keys::resolve(conn, child, key)?;
    let error = |e: rusqlite::Error| SqlError::internal(e.to_string());
    conn.execute(
        "INSERT INTO __sys_fks (name, parent_object_id, referenced_object_id, parent_columns,
            referenced_columns, delete_referential_action, update_referential_action)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![key.name, child.object_id, target.object_id, key.columns.join(","), names.join(","),
            key.target.on_delete.map_or(0, ref_action_code), key.target.on_update.map_or(0, ref_action_code)],
    ).map_err(error)?;
    let id = conn.last_insert_rowid();
    let find = |table: &TableMeta, name: &str| table.columns.iter()
        .find(|c| c.name.same_name(name)).map(|c| c.column_id)
        .ok_or_else(|| SqlError::invalid_column(name));
    for (i, (own, other)) in key.columns.iter().zip(&names).enumerate() {
        conn.execute(
            "INSERT INTO __sys_fk_columns (constraint_object_id, constraint_column_id, parent_object_id,
                parent_column_id, referenced_object_id, referenced_column_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, (i + 1) as i32, child.object_id, find(child, own)?, target.object_id, find(&target, other)?],
        ).map_err(error)?;
    }
    pockettsql_catalog::schema::bind_foreign_key_index(conn, Some(id))
        .map_err(|e| if e.number == 1776 { foreign_keys::no_matching_key(key) } else { e })?;
    if binary_references::is_binary_reference(conn, id)? {
        return Ok(None);
    }
    let quote = |names: &[String]| names.iter().map(|c| sqlite_ident(c)).collect::<Vec<_>>().join(", ");
    let mut sql = format!("CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})", sqlite_ident(key.name),
        quote(key.columns), sqlite_ident(&target.physical_name), quote(&names));
    if let Some(action) = key.target.on_delete {
        sql.push_str(&format!(" ON DELETE {}", ref_action_sql(action)));
    }
    if let Some(action) = key.target.on_update {
        sql.push_str(&format!(" ON UPDATE {}", ref_action_sql(action)));
    }
    Ok(Some(sql))
}

pub(super) fn ref_action_code(act: ReferentialAction) -> i32 {
    match act {
        ReferentialAction::NoAction => 0,
        ReferentialAction::Cascade => 1,
        ReferentialAction::SetNull => 2,
        ReferentialAction::SetDefault => 3,
    }
}

fn validate_identity_count(table: &str, count: usize) -> Result<(), SqlError> {
    if count > 1 {
        return Err(SqlError::new(2744, 16, 2, format!(
            "Multiple identity columns specified for table '{table}'. Only one identity column per table is allowed."
        )));
    }
    Ok(())
}

fn validate_identity_type(ty: &SqlType, column: &str, nullable: Option<bool>, table: &str) -> Result<(), SqlError> {
    if !matches!(ty, SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt | SqlType::Decimal { scale: 0, .. } | SqlType::Numeric { scale: 0, .. }) {
        return Err(SqlError::new(2749, 16, 2, format!(
            "Identity column '{column}' must be of data type int, bigint, smallint, tinyint, or decimal or numeric with a scale of 0, unencrypted, and constrained to be nonnullable.")));
    }
    if nullable == Some(true) {
        return Err(SqlError::new(8147, 16, 1, format!(
            "Could not create IDENTITY attribute on nullable column '{column}', table '{table}'."
        )));
    }
    Ok(())
}

fn validate_rowversion_count<'a>(table: &str, columns: impl Iterator<Item = (&'a str, &'a SqlType)>) -> Result<(), SqlError> {
    if let Some((column, _)) = columns.filter(|(_, ty)| **ty == SqlType::RowVersion).nth(1) {
        return Err(SqlError::new(2738, 16, 2, format!(
            "A table can only have one timestamp column. Because table '{table}' already has one, the column '{column}' cannot be added.")));
    }
    Ok(())
}

struct BoundColumn {
    sql: String,
    ty: SqlType,
    nullable: Option<bool>,
    collation: Option<&'static str>,
    user_type: Option<i32>,
}

fn build_column_sql_with_scope_named(
    col: &ColumnDef,
    is_pk: bool,
    single_pk: bool,
    conn: &Connection,
    table_scope: &DdlScope,
    table_name_opt: Option<&str>,
) -> Result<BoundColumn, SqlError> {
    let is_single_pk = is_pk && single_pk;
    if let Some(comp_expr) = &col.computed_expr {
        let mut ctx = table_scope.context(conn);
        let be = lower_expr(comp_expr, &mut ctx, &table_scope.columns)?;
        let expr_sql = inline_ddl_params(&be.sql, &ctx.params);
        let row_column = table_scope.columns.first().map(|c| c.physical_name.as_str());
        let expr_sql = pockettsql_catalog::functions::generated_expression(conn, &expr_sql, row_column)
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let collation = be.sql_type.is_string().then(|| {
            crate::expr::projected_collation(comp_expr, &ctx).unwrap_or_else(|| database_collation().name)
        });
        let user_type = crate::expr::user_type(comp_expr, &ctx);
        let sqlite_ty = match collation {
            Some(name) => format!("TEXT COLLATE {}", pockettsql_types::collation::comparison_name(name, &be.sql_type)),
            None => sql_type_to_sqlite_affinity(&be.sql_type).to_owned(),
        };
        let (storage, expr_sql) = match col.persisted {
            true => ("STORED", expr_sql),
            false if is_pk => ("VIRTUAL", expr_sql),
            false => ("VIRTUAL", pockettsql_catalog::functions::computed::unstored_expression(table_name_opt.unwrap_or_default(), &col.name, &expr_sql)),
        };
        let mut col_sql = format!(
            "{} {sqlite_ty} GENERATED ALWAYS AS ({expr_sql}) {storage}",
            sqlite_ident(&col.name)
        );
        if is_pk && !col.persisted && be.nullable {
            return Err(SqlError::constraint_creation(1711, 1, format!(
                "Cannot define PRIMARY KEY constraint on column '{}' in table '{}'. The computed column has to be persisted and not nullable.",
                col.name, table_name_opt.unwrap_or_default())));
        }
        if is_pk || col.nullable == Some(false) {
            col_sql.push_str(" NOT NULL");
        }
        if table_name_opt.is_none() {
            if col.is_unique && !is_pk {
                col_sql.push_str(" UNIQUE");
            }
            if let Some(check) = &col.check_expr {
                let check = lower_ddl_expr(check, conn, &DdlScope::complete(std::slice::from_ref(col), conn, table_scope)?)?;
                let name = col.check_constraint_name.as_deref()
                    .map(|n| format!("CONSTRAINT {} ", sqlite_ident(n))).unwrap_or_default();
                col_sql.push_str(&format!(" {name}CHECK ({check})"));
            }
        }
        return Ok(BoundColumn { sql: col_sql, ty: be.sql_type, nullable: col.nullable.or(Some(be.nullable)), collation, user_type });
    }

    let (eff_ty, alias_nullable) = pockettsql_catalog::resolve_sql_type_alias(conn, &col.sql_type)?;
    let eff_nullable = if col.identity.is_some() {
        validate_identity_type(&eff_ty, &col.name, col.nullable, table_name_opt.unwrap_or("temporary table"))?;
        if col.encrypted_with.is_some() {
            return Err(SqlError::new(2749, 16, 1, "An identity column cannot be encrypted."));
        }
        Some(false)
    } else {
        col.nullable.or(alias_nullable).or((eff_ty == SqlType::RowVersion).then_some(false))
    };

    let mut parts = vec![sqlite_ident(&col.name)];

    let is_int_identity_pk =
        is_single_pk && col.identity.is_some() && eff_ty.is_integer();

    if is_int_identity_pk {
        parts.push("INTEGER PRIMARY KEY AUTOINCREMENT".into());
        return Ok(BoundColumn { sql: parts.join(" "), ty: eff_ty, nullable: eff_nullable, collation: None, user_type: pockettsql_catalog::schema::user_type(conn, &col.sql_type)? });
    }

    if col.encrypted_with.is_some() {
        parts.push("BLOB".into());
    } else if eff_ty.is_string() {
        let col_raw = col.collation.as_deref().unwrap_or("DATABASE_DEFAULT");
        let canon = canonical_collation_name(col_raw).ok_or_else(|| {
            SqlError::new(448, 16, 2, format!("Invalid collation '{col_raw}'."))
        })?;
        parts.push(format!("TEXT COLLATE {}", pockettsql_types::collation::comparison_name(canon, &eff_ty)));
    } else if is_single_pk && col.identity.is_none() && eff_ty.is_integer() {
        // Avoid SQLite's `INTEGER PRIMARY KEY` rowid alias so inserting NULL raises Msg 515.
        parts.push("INT".into());
    } else {
        parts.push(sql_type_to_sqlite_affinity(&eff_ty).into());
    }

    let period = system_versioning::declared_end(col);
    if eff_nullable == Some(false) || is_pk || period.is_some() {
        parts.push("NOT NULL".into());
    }
    if col.is_primary_key && is_single_pk {
        parts.push("PRIMARY KEY".into());
    } else if col.is_unique && table_name_opt.is_none() {
        parts.push("UNIQUE".into());
    }
    if let Some(def_expr) = &col.default {
        if !matches!(def_expr, Expr::NextValueFor { .. }) {
            let default = bind_default_expr(def_expr, conn)?;
            default.sql_type.validate_assignment_pair(&eff_ty)?;
            parts.push(format!("DEFAULT ({})", default.sql));
        }
    } else if let Some(end) = period {
        parts.push(format!("DEFAULT ({})", period_default(end, &eff_ty)));
    } else if matches!(eff_ty, SqlType::RowVersion) {
        parts.push("DEFAULT X'0000000000000000'".into());
    }
    if table_name_opt.is_none() && let Some(ck) = &col.check_expr {
        let ck_sql = lower_ddl_expr(ck, conn, table_scope)?;
        let name = col.check_constraint_name.as_deref()
            .map(|n| format!("CONSTRAINT {} ", sqlite_ident(n))).unwrap_or_default();
        parts.push(format!("{name}CHECK ({ck_sql})"));
    }

    let collation = ddl_collation(&eff_ty, col.collation.as_deref());
    Ok(BoundColumn {
        sql: parts.join(" "), ty: eff_ty, nullable: eff_nullable, collation,
        user_type: pockettsql_catalog::schema::user_type(conn, &col.sql_type)?,
    })
}

pub(super) fn sql_type_to_sqlite_affinity(ty: &SqlType) -> &'static str {
    match ty {
        SqlType::Bit | SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt => {
            "INTEGER"
        }
        SqlType::Real | SqlType::Float => "REAL",
        SqlType::Decimal { .. } | SqlType::Numeric { .. } | SqlType::Money | SqlType::SmallMoney => "TEXT COLLATE TSQL_DECIMAL",
        SqlType::NChar(_) | SqlType::NVarChar(_) => "TEXT COLLATE TSQL_UNICODE_WORD_CI_AS",
        SqlType::Text | SqlType::NText | SqlType::Char(_) | SqlType::VarChar(_) => {
            "TEXT COLLATE SQL_Latin1_General_CP1_CI_AS"
        }
        SqlType::Binary(_)
        | SqlType::VarBinary(_)
        | SqlType::Image
        | SqlType::UniqueIdentifier
        | SqlType::RowVersion => "BLOB",
        SqlType::Date
        | SqlType::Time(_)
        | SqlType::DateTime
        | SqlType::SmallDateTime
        | SqlType::DateTime2(_)
        | SqlType::Xml
        | SqlType::HierarchyId
        | SqlType::Geometry
        | SqlType::Geography
        | SqlType::Json
        | SqlType::Vector(_)
        | SqlType::UserDefined(_) => "TEXT",
        SqlType::SqlVariant => "TEXT COLLATE TSQL_VARIANT",
        SqlType::DateTimeOffset(_) => "TEXT COLLATE DateTimeOffset_UTC",
        SqlType::Null => "TEXT",
    }
}

fn ddl_collation(ty: &SqlType, name: Option<&str>) -> Option<&'static str> {
    ty.is_string().then(|| canonical_collation_name(name.unwrap_or("DATABASE_DEFAULT"))).flatten()
}

#[derive(Default)]
struct DdlScope {
    columns: Vec<ScopeColumn>,
    semantics: std::collections::HashMap<String, crate::binder::ProjectionSemantics>,
}

impl DdlScope {
    fn definitions(columns: &[ColumnDef], conn: &Connection) -> Self {
        let mut scope = Self::default();
        for c in columns.iter().filter(|c| c.computed_expr.is_none()) {
            // An unknown type is reported where the column is made.
            let (ty, nullable) = pockettsql_catalog::resolve_sql_type_alias(conn, &c.sql_type)
                .unwrap_or_else(|_| (c.sql_type.clone(), None));
            scope.add(&c.name, &ty, c.nullable.or(nullable).unwrap_or(true), c.identity.is_some(), c.collation.as_deref());
            scope.alias(&c.name, pockettsql_catalog::schema::user_type(conn, &c.sql_type).ok().flatten());
        }
        scope
    }

    /// The scope of a constraint, which can also read computed columns.
    fn complete(columns: &[ColumnDef], conn: &Connection, inputs: &DdlScope) -> Result<Self, SqlError> {
        let mut scope = Self { columns: inputs.columns.clone(), semantics: inputs.semantics.clone() };
        for column in columns {
            let Some(expr) = &column.computed_expr else { continue };
            let mut ctx = inputs.context(conn);
            let bound = lower_expr(expr, &mut ctx, &inputs.columns)?;
            let (collation, user_type) = (crate::expr::projected_collation(expr, &ctx), crate::expr::user_type(expr, &ctx));
            scope.add(&column.name, &bound.sql_type, bound.nullable, false, collation);
            scope.alias(&column.name, user_type);
        }
        Ok(scope)
    }

    fn catalog(meta: &TableMeta) -> Self {
        let mut scope = Self::default();
        for c in &meta.columns {
            scope.add(&c.name, &c.sql_type, c.nullable, c.is_identity, c.collation_name.as_deref());
            scope.alias(&c.name, c.user_type);
        }
        scope
    }

    fn alias(&mut self, name: &str, user_type: Option<i32>) {
        if user_type.is_some() {
            self.semantics.entry(name.name_key()).or_default().user_type = user_type;
        }
    }

    fn add(&mut self, name: &str, ty: &SqlType, nullable: bool, is_identity: bool, label: Option<&str>) {
        self.columns.push(ScopeColumn {
            qualifier: None,
            display_name: name.into(),
            physical_name: name.into(),
            sql_type: ty.clone(),
            nullable,
            is_identity,
            hidden: false,
            rowguid: false,
            computed_sql: None,
        });
        if let Some(collation) = ddl_collation(ty, label) {
            self.semantics.insert(name.name_key(), crate::binder::ProjectionSemantics {
                collation: Some(collation), ..Default::default()
            });
        }
    }

    fn context<'a>(&self, conn: &'a Connection) -> BindContext<'a> {
        let mut ctx = BindContext::new(conn, &EmptySessionVars);
        ctx.declares = true;
        ctx.relation_semantics.insert(String::new(), self.semantics.clone());
        ctx
    }
}

fn lower_ddl_expr(expr: &Expr, conn: &Connection, scope: &DdlScope) -> Result<String, SqlError> {
    let mut ctx = scope.context(conn);
    let be = lower_expr(expr, &mut ctx, &scope.columns)?;
    Ok(inline_ddl_params(&be.sql, &ctx.params))
}

pub(super) fn inline_ddl_params(sql: &str, params: &[SqlValue]) -> String {
    let mut out = sql.to_string();
    for idx in (1..=params.len()).rev() {
        let lit = match &params[idx - 1] {
            SqlValue::Null => "NULL".to_string(),
            SqlValue::Bit(b) => if *b { "1" } else { "0" }.to_string(),
            SqlValue::TinyInt(v) => v.to_string(),
            SqlValue::SmallInt(v) => v.to_string(),
            SqlValue::Int(v) => v.to_string(),
            SqlValue::BigInt(v) => v.to_string(),
            SqlValue::Real(f) => f.to_string(),
            SqlValue::Float(f) => f.to_string(),
            SqlValue::Decimal(d) => format!("'{}'", d),
            SqlValue::Binary(bytes) => format!("X'{}'", crate::lower::hex::encode_upper(bytes)),
            SqlValue::String(s) => format!("'{}'", s.replace('\'', "''")),
            SqlValue::Date(d) => format!("'{}'", d.format("%Y-%m-%d")),
            SqlValue::DateTime2(dt) => format!("'{}'", dt.format("%Y-%m-%d %H:%M:%S%.3f")),
            other => format!("'{}'", other.to_display_string().replace('\'', "''")),
        };
        out = replace_param_placeholder(&out, &format!("?{idx}"), &lit);
    }
    out
}

fn replace_param_placeholder(sql: &str, needle: &str, replacement: &str) -> String {
    let mut res = String::with_capacity(sql.len());
    let mut chars = sql.char_indices().peekable();
    let mut in_quote = false;
    while let Some((i, ch)) = chars.next() {
        if ch == '\'' {
            in_quote = !in_quote;
            res.push(ch);
            continue;
        }
        if !in_quote && sql[i..].starts_with(needle) {
            let after_idx = i + needle.len();
            let boundary_ok = sql[after_idx..]
                .chars()
                .next()
                .map(|c| !c.is_ascii_digit())
                .unwrap_or(true);
            if boundary_ok {
                res.push_str(replacement);
                for _ in 1..needle.len() {
                    chars.next();
                }
                continue;
            }
        }
        res.push(ch);
    }
    res
}

fn catalog_default(expr: Option<&Expr>, conn: &Connection) -> Result<Option<String>, SqlError> {
    match expr {
        None => Ok(None),
        Some(Expr::NextValueFor { name: obj, .. }) => Ok(Some(format!("NEXT VALUE FOR {}.{}",
            obj.schema_name().unwrap_or("dbo"), obj.table_name()))),
        Some(expr) => {
            let bound = bind_default_expr(expr, conn)?;
            // Keep the operand type until DML binding. Runtime storage classes
            // cannot distinguish a decimal literal from a quoted string.
            Ok(Some(format!("__BOUND__:{}:{}", bound.sql_type.serialize_spec(), bound.sql)))
        }
    }
}

fn bind_default_expr(expr: &Expr, conn: &Connection) -> Result<crate::expr::BoundExpr, SqlError> {
    let special = match expr {
        Expr::FunctionCall { name, args, .. } if args.is_empty() && name.table_name().eq_ignore_ascii_case("NEWSEQUENTIALID") =>
            Some(("tsql_newid()", SqlType::UniqueIdentifier)),
        Expr::Ident(id) if id.eq_ignore_ascii_case("USER") || id.eq_ignore_ascii_case("CURRENT_USER")
            || id.eq_ignore_ascii_case("SESSION_USER") => Some(("'dbo'", SqlType::NVarChar(Some(128)))),
        Expr::Ident(id) if id.eq_ignore_ascii_case("SYSTEM_USER") =>
            Some(("tsql_suser_sname()", SqlType::NVarChar(Some(128)))),
        _ => None,
    };
    if let Some((sql, sql_type)) = special {
        return Ok(crate::expr::BoundExpr { sql: sql.into(), sql_type, nullable: false });
    }
    let mut ctx = BindContext::new(conn, &EmptySessionVars);
    ctx.declares = true;
    let mut bound = lower_expr(expr, &mut ctx, &[])?;
    bound.sql = inline_ddl_params(&bound.sql, &ctx.params);
    Ok(bound)
}

pub(super) fn ref_action_sql(act: ReferentialAction) -> &'static str {
    match act {
        ReferentialAction::Cascade => "CASCADE",
        ReferentialAction::SetNull => "SET NULL",
        ReferentialAction::SetDefault => "SET DEFAULT",
        ReferentialAction::NoAction => "NO ACTION",
    }
}

pub fn execute_drop_table(
    conn: &Connection,
    name: &ObjectName,
    if_exists: bool,
) -> Result<(), SqlError> {
    atomic_ddl(conn, || drop_table_inner(conn, name, if_exists))
}

fn drop_table_inner(
    conn: &Connection,
    name: &ObjectName,
    if_exists: bool,
) -> Result<(), SqlError> {
    let schema = name.schema_name().unwrap_or("dbo");
    let table = name.table_name();
    let Some(meta) = find_table(conn, schema, table)? else {
        if if_exists {
            return Ok(());
        }
        return Err(SqlError::new(
            3701,
            11,
            5,
            format!(
                "Cannot drop the table '{}', because it does not exist or you do not have permission.",
                name.display()
            ),
        ));
    };

    // SQLite DROP TABLE implicitly deletes the rows and can cascade into
    // other tables. T-SQL rejects the DDL even when both tables are empty.
    let referenced: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM __sys_fks WHERE referenced_object_id=?1 AND parent_object_id<>?1)",
        [meta.object_id], |r| r.get(0),
    ).map_err(|e| SqlError::internal(e.to_string()))?;
    if referenced {
        return Err(SqlError::new(3726, 16, 1, format!(
            "Could not drop object '{}' because it is referenced by a FOREIGN KEY constraint.", name.display()
        )));
    }
    capture::before_drop(conn, &meta, &name.display())?;
    conn.execute_batch(&format!("DROP TABLE {}", sqlite_table_ref(&meta.physical_name)))
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for sql in [
        "DELETE FROM __sys_modules WHERE object_id IN (SELECT object_id FROM __sys_triggers WHERE parent_class=1 AND parent_object_id=?1)",
        "DELETE FROM __sys_triggers WHERE parent_class=1 AND parent_object_id=?1",
        "DELETE FROM __sys_check_constraints WHERE parent_object_id=?1",
        "DELETE FROM __sys_generated_names WHERE parent_object_id=?1",
        "DELETE FROM __sys_table_stats WHERE object_id=?1",
        "DELETE FROM __sys_temporal_tables WHERE object_id=?1",
    ] {
        conn.execute(sql, [meta.object_id]).map_err(|e| SqlError::internal(e.to_string()))?;
    }
    conn.execute("DELETE FROM __sys_index_columns WHERE object_id = ?1", params![meta.object_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute("DELETE FROM __sys_user_stats WHERE object_id = ?1", params![meta.object_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute("DELETE FROM __sys_fk_columns WHERE parent_object_id = ?1", params![meta.object_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute("DELETE FROM __sys_fks WHERE parent_object_id = ?1", params![meta.object_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    refresh_binary_references(conn)?;
    pockettsql_catalog::change_tracking::forget_table_change_tracking(conn, meta.object_id)?;
    conn.execute("DELETE FROM __sys_columns WHERE object_id = ?1", params![meta.object_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute("DELETE FROM __sys_indexes WHERE object_id = ?1", params![meta.object_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute("DELETE FROM __sys_tables WHERE object_id = ?1", params![meta.object_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

