use chrono::{Datelike, Utc};
use pockettsql_catalog::{
    TableMeta, ensure_schema, find_table, parse_datetime_any, physical_table_name,
    record_check_constraint, set_temporal_enabled, upsert_temporal_meta,
};
use pockettsql_parser::{
    AlterTableAction, AlterTableStmt, ColumnDef, CreateIndexStmt, CreateTableStmt, Expr,
    ObjectName, ReferentialAction, TableConstraint,
};
use pockettsql_types::{SqlError, SqlType, SqlValue, canonical_collation_name};
use rusqlite::{Connection, params};

use crate::binder::{BindContext, EmptySessionVars, ScopeColumn};
use crate::expr::lower_expr;
use crate::lower::{sqlite_ident, sqlite_table_ref};


mod alter_index;
mod constraint_names;
mod nullable_keys;
pub use nullable_keys::{create_null_guard, null_guard_identity, remove_null_guard};

pub use alter_index::{
    atomic_ddl, execute_alter_table, execute_alter_table_in_database, execute_create_index, execute_create_index_on_meta,
    execute_create_statistics, execute_drop_index, execute_drop_index_on_meta,
    execute_drop_statistics, validate_table_constraints_in_conn,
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
        let first = if ["dbo", "sys", "guest", "information_schema"].iter().any(|s| s.eq_ignore_ascii_case(name)) {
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
        name.to_ascii_lowercase().as_str(),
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

pub fn execute_create_table(conn: &Connection, stmt: &CreateTableStmt) -> Result<(), SqlError> {
    create_table_with_initial_rows(conn, stmt, &[])
}

/// SELECT INTO copies stored column values before enabling generated
/// writes. Never publish a table with only a prefix of the source rows.
pub fn create_table_with_initial_rows(
    conn: &Connection, stmt: &CreateTableStmt, rows: &[Vec<SqlValue>],
) -> Result<(), SqlError> {
    atomic_ddl(conn, || create_table_inner(conn, stmt, rows))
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
    columns: &[ColumnDef],
    constraints: &[TableConstraint],
) -> Result<(Vec<String>, Option<String>), SqlError> {
    let mut keys = constraints.iter().filter_map(|c| match c {
        TableConstraint::PrimaryKey { columns, name, .. } => Some((columns.clone(), name.clone())),
        _ => None,
    }).chain(columns.iter().filter(|c| c.is_primary_key)
        .map(|c| (vec![c.name.clone()], c.pk_constraint_name.clone())));
    let (names, name) = keys.next().unwrap_or_default();
    if keys.next().is_some() {
        return Err(SqlError::new(1779, 16, 1, "Table already has a primary key defined."));
    }
    for (i, key) in names.iter().enumerate() {
        if !columns.iter().any(|c| c.name.eq_ignore_ascii_case(key)) {
            return Err(SqlError::invalid_column(key));
        }
        if names[..i].iter().any(|s| s.eq_ignore_ascii_case(key)) {
            return Err(SqlError::new(1909, 16, 1, format!("Column '{key}' is specified more than once.")));
        }
    }
    Ok((names, name))
}

fn create_table_inner(conn: &Connection, stmt: &CreateTableStmt, rows: &[Vec<SqlValue>]) -> Result<(), SqlError> {
    let schema_name = stmt.name.schema_name().unwrap_or("dbo");
    let table_name = stmt.name.table_name();

    if find_table(conn, schema_name, table_name)?.is_some() {
        return Err(SqlError::object_already_exists(table_name));
    }

    validate_identity_count(table_name, stmt.columns.iter().filter(|c| c.identity.is_some()).count())?;
    validate_rowversion_count(stmt.columns.iter().map(|col| &col.sql_type))?;
    // Reject duplicate column names in CREATE TABLE (Msg 2705)
    let mut seen_cols: std::collections::HashSet<String> = std::collections::HashSet::new();
    for col in &stmt.columns {
        let lower = col.name.to_ascii_lowercase();
        if !seen_cols.insert(lower) {
            return Err(SqlError::new(
                2705,
                16,
                3,
                format!(
                    "Column names in each table must be unique. Column name '{}' in table '{}' is specified more than once.",
                    col.name,
                    stmt.name.display()
                ),
            ));
        }
    }

    let schema_id = ensure_schema(conn, schema_name)?;
    let mut declarations = constraint_names::Declarations::default();
    for col in &stmt.columns {
        declarations.column(&stmt.name, col)?;
    }
    for constraint in &stmt.constraints {
        declarations.constraint(constraint)?;
    }
    declarations.check_schema(conn, schema_id, table_name)?;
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
            .to_ascii_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
            .collect();
        let expected_alias = format!("fg_{fg_safe}");
        if let Ok(mut st) = conn.prepare("PRAGMA database_list")
            && let Ok(rows) = st.query_map([], |r| r.get::<_, String>(1))
        {
            for alias in rows.flatten() {
                if alias.eq_ignore_ascii_case(&expected_alias) {
                    phys = format!("{alias}.{bare_phys}");
                    break;
                }
            }
        }
    }

    let (table_pk_cols, pk_custom_name) = primary_key(&stmt.columns, &stmt.constraints)?;
    let table_col_scope = DdlScope::definitions(&stmt.columns);
    let explicit_unique = stmt.columns.iter().filter(|c| c.uq_clustered).count()
        + stmt.constraints.iter().filter(|c| matches!(c, TableConstraint::Unique { clustered: Some(true), .. })).count();
    let mut pk_mode = stmt.columns.iter().find_map(|c| c.pk_clustered);
    let mut pk_desc = &[][..];
    for constraint in &stmt.constraints {
        if let TableConstraint::PrimaryKey { clustered, descending, .. } = constraint {
            pk_mode = *clustered;
            pk_desc = descending;
        }
    }
    let pk_clustered = !table_pk_cols.is_empty() && pk_mode.unwrap_or(explicit_unique == 0);
    if explicit_unique + usize::from(pk_clustered) > 1 {
        return Err(SqlError::new(1902, 16, 3, "Cannot create more than one clustered index on a table."));
    }
    let single_pk = table_pk_cols.len() == 1;
    let mut col_defs_sql = Vec::with_capacity(stmt.columns.len() + stmt.constraints.len());
    let mut resolved = Vec::with_capacity(stmt.columns.len());

    for col in &stmt.columns {
        let is_pk_col = table_pk_cols
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&col.name));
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

    let mut foreign_keys = Vec::new();
    // Give inline declarations a named physical table clause so
    // constraint removal can address just that key, including after reopen.
    for col in &stmt.columns {
        if let Some(fk) = &col.references {
            let columns = std::slice::from_ref(&col.name);
            let name = foreign_key_name(table_name, col.fk_constraint_name.as_deref(), columns, fk);
            foreign_keys.push((name, columns, fk));
        }
        if let Some(check) = &col.check_expr {
            let name = column_check_name(table_name, col);
            let sql = lower_ddl_expr(check, conn, &table_col_scope)?;
            col_defs_sql.push(format!("CONSTRAINT {} CHECK ({sql})", sqlite_ident(&name)));
        }
        if col.is_unique && !col.is_primary_key {
            let name = col.uq_constraint_name.clone().unwrap_or_else(|| format!("UQ_{table_name}_{}", col.name));
            col_defs_sql.push(format!("CONSTRAINT {} UNIQUE ({})", sqlite_ident(&name), sqlite_ident(&col.name)));
        }
    }

    // Add composite PK or non-inline constraints
    if table_pk_cols.len() > 1 {
        let cols: Vec<String> = table_pk_cols.iter().map(|c| sqlite_ident(c)).collect();
        if let Some(pkn) = &pk_custom_name {
            col_defs_sql.push(format!("CONSTRAINT {} PRIMARY KEY ({})", sqlite_ident(pkn), cols.join(", ")));
        } else {
            col_defs_sql.push(format!("PRIMARY KEY ({})", cols.join(", ")));
        }
    } else if table_pk_cols.len() == 1 {
        let pk_name = &table_pk_cols[0];
        let pk_col_def = stmt.columns.iter().find(|c| c.name.eq_ignore_ascii_case(pk_name));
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

    let mut check_counter = 0usize;
    let mut uq_counter = 0usize;
    for constraint in &stmt.constraints {
        match constraint {
            TableConstraint::PrimaryKey { .. } => {}
            TableConstraint::Unique { name, columns, .. } => {
                uq_counter += 1;
                let uq_name = name
                    .clone()
                    .unwrap_or_else(|| format!("UQ_{}_{}", table_name, uq_counter));
                let cols: Vec<String> = columns.iter().map(|c| sqlite_ident(c)).collect();
                col_defs_sql.push(format!("CONSTRAINT {} UNIQUE ({})", sqlite_ident(&uq_name), cols.join(", ")));
            }
            TableConstraint::ForeignKey {
                name,
                columns,
                references,
            } => {
                let name = foreign_key_name(table_name, name.as_deref(), columns, references);
                foreign_keys.push((name, columns.as_slice(), references));
            }
            TableConstraint::Check { name, expr } => {
                check_counter += 1;
                let ck_name = name
                    .clone()
                    .unwrap_or_else(|| format!("CK_{}_{}", table_name, check_counter));
                let check_sql = lower_ddl_expr(expr, conn, &table_col_scope)?;
                col_defs_sql.push(format!("CONSTRAINT {} CHECK ({check_sql})", sqlite_ident(&ck_name)));
            }
            TableConstraint::Default { .. } => {}
        }
    }

    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    conn.execute(
        "INSERT INTO __sys_tables (schema_id, name, physical_name, create_date, modify_date, is_user_table, filegroup) VALUES (?1, ?2, ?3, ?4, ?4, 1, ?5)",
        params![schema_id, table_name, phys, now, filegroup],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;

    let object_id = conn.last_insert_rowid();

    for (idx, col) in stmt.columns.iter().enumerate() {
        let col_ty = &resolved[idx].ty;
        let is_pk = table_pk_cols
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&col.name));
        let nullable = if is_pk {
            false
        } else {
            resolved[idx].nullable.unwrap_or(true)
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
                encryption_type, encryption_type_desc, encryption_algorithm_name, column_encryption_key_id, computed_definition, default_definition, default_constraint_name
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)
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
            ],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        if let SqlType::UserDefined(raw_name) = &col.sql_type {
            let (dom_schema, dom_name) = if let Some((s, n)) = raw_name.split_once('.') {
                (s.trim(), n.trim())
            } else {
                ("dbo", raw_name.trim())
            };
            conn.execute(
                "INSERT OR REPLACE INTO __sys_column_domains (object_id, column_id, domain_schema, domain_name) VALUES (?1, ?2, ?3, ?4)",
                params![object_id, (idx + 1) as i32, dom_schema, dom_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        }
    }

    let unique_meta = if stmt.columns.iter().any(|c| c.is_unique) || uq_counter > 0 {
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
        let pk_name = pk_custom_name.unwrap_or_else(|| format!("PK_{table_name}"));
        conn.execute(
            "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, columns_json, is_clustered) VALUES (?1, ?4, ?2, 1, 1, 0, ?3, ?5)",
            params![object_id, pk_name, table_pk_cols.join(","), pk_id, pk_clustered],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;


        for (ord, pk_col) in table_pk_cols.iter().enumerate() {
            if let Some(col_idx) = stmt
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(pk_col))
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
    for (name, columns, fk) in &foreign_keys {
        col_defs_sql.push(foreign_key_clause(conn, name, columns, fk)?);
    }
    let create_sql = format!(
        "CREATE TABLE {} ({})",
        sqlite_table_ref(&phys),
        col_defs_sql.join(", ")
    );
    conn.execute_batch(&create_sql)
        .map_err(|e| SqlError::internal(format!("CREATE TABLE failed: {e}")))?;

    for (col_idx, col) in stmt.columns.iter().enumerate() {
        if col.is_unique && !col.is_primary_key {
            let uq_name = col.uq_constraint_name.clone()
                .unwrap_or_else(|| format!("UQ_{table_name}_{}", col.name));
            if let Some(meta) = &unique_meta {
                create_null_guard(conn, meta, &uq_name, std::slice::from_ref(&col.name), None, true)?;
            }
            let idx_id = allocate_index(col.uq_clustered);
            conn.execute(
                "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, columns_json, is_clustered) VALUES (?1, ?2, ?3, 1, 0, 1, ?4, ?2=1)",
                params![object_id, idx_id, uq_name, col.name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
            conn.execute(
                "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key) VALUES (?1, ?2, 1, ?3, 1, 0)",
                params![object_id, idx_id, (col_idx + 1) as i32],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;

        }
    }
    let mut rec_uq_counter = 0usize;
    for constraint in &stmt.constraints {
        if let TableConstraint::Unique { name, columns, clustered, descending } = constraint {
            rec_uq_counter += 1;
            let uq_name = name
                .clone()
                .unwrap_or_else(|| format!("UQ_{table_name}_{rec_uq_counter}"));
            if let Some(meta) = &unique_meta {
                create_null_guard(conn, meta, &uq_name, columns, None, true)?;
            }
            let idx_id = allocate_index(clustered.unwrap_or(false));
            conn.execute(
                "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, columns_json, is_clustered) VALUES (?1, ?2, ?3, 1, 0, 1, ?4, ?2=1)",
                params![object_id, idx_id, uq_name, columns.join(",")],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
            for (ord, uq_col) in columns.iter().enumerate() {
                if let Some(col_idx) = stmt
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(uq_col))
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

    for (name, columns, fk) in foreign_keys {
        record_fk_metadata(conn, object_id, table_name, Some(&name), columns, fk)?;
    }
    // Record Check constraints in __sys_check_constraints
    for (idx, col) in stmt.columns.iter().enumerate() {
        if let Some(ck) = &col.check_expr {
            let ck_sql = lower_ddl_expr(ck, conn, &table_col_scope)?;
            let ck_name = column_check_name(table_name, col);
            record_check_constraint(conn, object_id, (idx + 1) as i32, &ck_name, &format!("({ck_sql})"))?;
        }
    }
    let mut check_counter = 0;
    for constraint in &stmt.constraints {
        if let TableConstraint::Check { name, expr } = constraint {
            check_counter += 1;
            let ck_sql = lower_ddl_expr(expr, conn, &table_col_scope)?;
            let ck_name = name
                .clone()
                .unwrap_or_else(|| format!("CK_{table_name}_{check_counter}"));
            record_check_constraint(conn, object_id, 0, &ck_name, &format!("({ck_sql})"))?;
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

    if stmt.system_versioning {
        let (start_col, end_col) = if let Some((s, e)) = &stmt.period_system_time {
            (s.clone(), e.clone())
        } else {
            let s = stmt
                .columns
                .iter()
                .find(|c| c.is_row_start)
                .map(|c| c.name.clone())
                .ok_or_else(|| {
                    SqlError::invalid_syntax("Temporal table requires PERIOD FOR SYSTEM_TIME or GENERATED ALWAYS AS ROW START/END.")
                })?;
            let e = stmt
                .columns
                .iter()
                .find(|c| c.is_row_end)
                .map(|c| c.name.clone())
                .ok_or_else(|| {
                    SqlError::invalid_syntax("Temporal table requires GENERATED ALWAYS AS ROW END.")
                })?;
            (s, e)
        };
        let hist_obj = stmt.history_table.clone().unwrap_or_else(|| ObjectName {
            parts: vec![schema_name.to_string(), format!("{table_name}_History")],
        });
        let hist_cols: Vec<ColumnDef> = stmt
            .columns
            .iter()
            .filter(|c| c.computed_expr.is_none())
            .map(|c| ColumnDef {
                name: c.name.clone(),
                sql_type: if matches!(c.sql_type, SqlType::RowVersion) {
                    SqlType::Binary(8)
                } else {
                    c.sql_type.clone()
                },
                nullable: c.nullable,
                identity: None,
                default: None,
                is_primary_key: false,
                is_unique: false,
                references: None,
                collation: c.collation.clone(),
                computed_expr: None,
                default_metadata: None,
                computed_definition: None,
                persisted: false,
                check_expr: None,
                is_row_start: false,
                is_row_end: false,
                masking_function: None,
                encrypted_with: None,
                fk_constraint_name: None,
                check_constraint_name: None,
                pk_clustered: None,
                uq_clustered: false,
                pk_constraint_name: None,
                uq_constraint_name: None,
            })
            .collect();
        let hist_ct = CreateTableStmt {
            name: hist_obj.clone(),
            columns: hist_cols,
            constraints: Vec::new(),
            period_system_time: None,
            system_versioning: false,
            history_table: None,
            filegroup: None,
        };
        let hist_schema = hist_obj.schema_name().unwrap_or(schema_name);
        if find_table(conn, hist_schema, hist_obj.table_name())?.is_none() {
            execute_create_table(conn, &hist_ct)?;
        }
        let hist_meta = find_table(conn, hist_schema, hist_obj.table_name())?
            .ok_or_else(|| SqlError::invalid_object(&hist_obj.display()))?;
        upsert_temporal_meta(
            conn,
            object_id,
            &start_col,
            &end_col,
            hist_meta.object_id,
            &hist_meta.physical_name,
            true,
        )?;
        create_temporal_triggers(
            conn,
            object_id,
            &phys,
            &hist_meta.physical_name,
            &stmt.columns,
            &start_col,
            &end_col,
        )?;
    }

    if stmt.columns.iter().any(|c| c.identity.is_some()) {
        let table = find_table(conn, schema_name, table_name)?
            .ok_or_else(|| SqlError::invalid_object(table_name))?;
        pockettsql_catalog::schema::install_identity_state(conn, &table)?;
    }
    Ok(())
}

fn period_scale(ty: &SqlType) -> u8 {
    if let SqlType::DateTime2(scale) = ty { *scale } else { 7 }
}

fn period_start(ty: &SqlType) -> String {
    format!("tsql_period_start({})", period_scale(ty))
}

pub(super) fn create_temporal_triggers(
    conn: &Connection,
    object_id: i64,
    phys: &str,
    hist_phys: &str,
    cols: &[ColumnDef],
    start_col: &str,
    end_col: &str,
) -> Result<(), SqlError> {
    let t_q = sqlite_ident(phys);
    let h_q = sqlite_ident(hist_phys);
    let start_q = sqlite_ident(start_col);
    let start = cols.iter().find(|c| c.name.eq_ignore_ascii_case(start_col))
        .map_or_else(|| period_start(&SqlType::DateTime2(7)), |c| period_start(&c.sql_type));
    let key = pockettsql_catalog::schema::storage_rowid(cols.iter().map(|c| c.name.as_str()))?;
    let col_names: Vec<String> = cols
        .iter()
        .filter(|c| c.computed_expr.is_none())
        .map(|c| sqlite_ident(&c.name))
        .collect();
    let old_vals: Vec<String> = cols
        .iter()
        .filter(|c| c.computed_expr.is_none())
        .map(|c| {
            if c.name.eq_ignore_ascii_case(end_col) {
                period_start(&c.sql_type)
            } else {
                format!("OLD.{}", sqlite_ident(&c.name))
            }
        })
        .collect();
    let cols_csv = col_names.join(", ");
    let old_csv = old_vals.join(", ");
    let trig_upd = sqlite_ident(&format!("__temporal_au_{phys}"));
    let trig_del = sqlite_ident(&format!("__temporal_ad_{phys}"));

    conn.execute_batch(&format!(
        r#"
        DROP TRIGGER IF EXISTS {trig_upd};
        DROP TRIGGER IF EXISTS {trig_del};
        CREATE TRIGGER {trig_upd} AFTER UPDATE ON {t_q}
        WHEN EXISTS (SELECT 1 FROM __sys_temporal_tables WHERE object_id = {object_id} AND enabled = 1)
        BEGIN
            INSERT INTO {h_q} ({cols_csv}) VALUES ({old_csv});
            UPDATE {t_q} SET {start_q} = {start} WHERE {key} = NEW.{key};
        END;
        CREATE TRIGGER {trig_del} AFTER DELETE ON {t_q}
        WHEN EXISTS (SELECT 1 FROM __sys_temporal_tables WHERE object_id = {object_id} AND enabled = 1)
        BEGIN
            INSERT INTO {h_q} ({cols_csv}) VALUES ({old_csv});
        END;
        "#,
    ))
    .map_err(|e| SqlError::internal(format!("Failed to create temporal triggers: {e}")))?;
    Ok(())
}

/// The type of a column, which a computed expression decides, and its catalog
/// default.
pub type TempColumn = (SqlType, Option<String>);

pub fn build_temp_table_ddl(
    phys: &str,
    columns: &[ColumnDef],
    constraints: &[TableConstraint],
    conn: &Connection,
) -> Result<(String, Vec<TempColumn>), SqlError> {
    validate_identity_count(phys, columns.iter().filter(|c| c.identity.is_some()).count())?;
    validate_rowversion_count(columns.iter().map(|col| &col.sql_type))?;
    let (table_pk_cols, _) = primary_key(columns, constraints)?;
    let single_pk = table_pk_cols.len() == 1;
    let scope = DdlScope::definitions(columns);
    let mut parts = Vec::with_capacity(columns.len() + 1);
    let mut types = Vec::with_capacity(columns.len());
    for col in columns {
        let is_pk_col = table_pk_cols
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&col.name));
        let bound = build_column_sql_with_scope_named(col, is_pk_col, single_pk, conn, &scope, None)?;
        parts.push(bound.sql);
        types.push((bound.ty, catalog_default(col.default.as_ref(), conn)?));
    }
    let inline_pk = single_pk && columns.iter().any(|c| {
        c.name.eq_ignore_ascii_case(&table_pk_cols[0])
            && (c.is_primary_key || (c.identity.is_some() && c.sql_type.is_integer()))
    });
    if !table_pk_cols.is_empty() && !inline_pk {
        let cols: Vec<String> = table_pk_cols.iter().map(|c| sqlite_ident(c)).collect();
        parts.push(format!("PRIMARY KEY ({})", cols.join(", ")));
    }
    for constraint in constraints {
        if let TableConstraint::Unique { columns, .. } = constraint {
            let keys: Vec<_> = columns.iter().map(|c| sqlite_ident(c)).collect();
            parts.push(format!("UNIQUE ({})", keys.join(", ")));
        }
        if let TableConstraint::Check { name, expr } = constraint {
            let name = name.as_deref().map(|n| format!("CONSTRAINT {} ", sqlite_ident(n))).unwrap_or_default();
            parts.push(format!("{name}CHECK ({})", lower_ddl_expr(expr, conn, &scope)?));
        }
    }
    Ok((format!(
        "CREATE TEMP TABLE {} ({})",
        sqlite_ident(phys),
        parts.join(", ")
    ), types))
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
                    input, &target.sql_type, &new.schema_name, &new.table_name, &target.name, &mut ctx)?
            }
            TempSource::Default => {
                let default = target.default_expr.as_deref()
                    .ok_or_else(|| SqlError::internal("Missing column default."))?;
                crate::binder::bind_default_assignment(default, &target.name, &target.sql_type, new, &mut ctx)?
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
    lower_ddl_expr(expr, conn, &DdlScope::definitions(columns))
}

fn foreign_target(
    conn: &Connection,
    fk: &pockettsql_parser::ForeignKeyRef,
    arity: usize,
) -> Result<(TableMeta, Vec<String>), SqlError> {
    let schema = fk.table.schema_name().unwrap_or("dbo");
    let target = find_table(conn, schema, fk.table.table_name())?
        .ok_or_else(|| SqlError::invalid_object(&fk.table.display()))?;
    let names = if fk.columns.is_empty() {
        let mut stmt = conn.prepare(
            "SELECT c.name FROM __sys_indexes i JOIN __sys_index_columns k
             ON k.object_id=i.object_id AND k.index_id=i.index_id
             JOIN __sys_columns c ON c.object_id=k.object_id AND c.column_id=k.column_id
             WHERE i.object_id=?1 AND i.is_primary_key=1 ORDER BY k.key_ordinal"
        ).map_err(|e| SqlError::internal(e.to_string()))?;
        stmt.query_map([target.object_id], |row| row.get::<_,String>(0))
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
            .map_err(|e| SqlError::internal(e.to_string()))?
    } else {
        fk.columns.clone()
    };
    if names.is_empty() || names.len() != arity {
        return Err(SqlError::new(1774, 16, 1, "Foreign key column count does not match referenced key."));
    }
    for name in &names {
        if !target.columns.iter().any(|c| c.name.eq_ignore_ascii_case(name)) {
            return Err(SqlError::invalid_column(name));
        }
    }
    Ok((target, names))
}

fn column_check_name(table: &str, col: &ColumnDef) -> String {
    col.check_constraint_name.clone().unwrap_or_else(|| format!("CK_{table}_{}", col.name))
}

fn foreign_key_name(table: &str, name: Option<&str>, columns: &[String], fk: &pockettsql_parser::ForeignKeyRef) -> String {
    name.map(str::to_owned).unwrap_or_else(|| {
        let first = columns.first().map(String::as_str).unwrap_or("Id");
        format!("FK_{table}_{}_{first}", fk.table.table_name())
    })
}

fn foreign_key_clause(
    conn: &Connection,
    name: &str,
    columns: &[String],
    fk: &pockettsql_parser::ForeignKeyRef,
) -> Result<String, SqlError> {
    let (target, keys) = foreign_target(conn, fk, columns.len())?;
    let quote = |cols: &[String]| cols.iter().map(|c| sqlite_ident(c)).collect::<Vec<_>>().join(", ");
    let prefix = format!("CONSTRAINT {} ", sqlite_ident(name));
    let mut sql = format!("{prefix}FOREIGN KEY ({}) REFERENCES {} ({})",
        quote(columns), sqlite_ident(&target.physical_name), quote(&keys));
    if let Some(act) = fk.on_delete {
        sql.push_str(&format!(" ON DELETE {}", ref_action_sql(act)));
    }
    if let Some(act) = fk.on_update {
        sql.push_str(&format!(" ON UPDATE {}", ref_action_sql(act)));
    }
    Ok(sql)
}

pub(super) fn record_fk_metadata(
    conn: &Connection,
    parent_object_id: i64,
    table_name: &str,
    fk_name_opt: Option<&str>,
    parent_cols: &[String],
    fk: &pockettsql_parser::ForeignKeyRef,
) -> Result<(), SqlError> {
    let (ref_meta, ref_col_names) = foreign_target(conn, fk, parent_cols.len())?;
    let fk_name = foreign_key_name(table_name, fk_name_opt, parent_cols, fk);
    let del_act = fk.on_delete.map(ref_action_code).unwrap_or(0);
    let upd_act = fk.on_update.map(ref_action_code).unwrap_or(0);
    conn.execute(
        r#"
        INSERT INTO __sys_fks (
            name, parent_object_id, referenced_object_id, parent_columns,
            referenced_columns, delete_referential_action, update_referential_action
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        "#,
        params![
            fk_name,
            parent_object_id,
            ref_meta.object_id,
            parent_cols.join(","),
            ref_col_names.join(","),
            del_act,
            upd_act,
        ],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    let fk_id = conn.last_insert_rowid();

    for (idx, pcol) in parent_cols.iter().enumerate() {
        let pcol_id: i32 = conn.query_row(
            "SELECT column_id FROM __sys_columns WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![parent_object_id, pcol], |r| r.get(0)
        ).map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => SqlError::invalid_column(pcol),
            _ => SqlError::internal(e.to_string()),
        })?;
        let rcol = &ref_col_names[idx];
        let rcol_id = ref_meta.columns.iter().find(|c| c.name.eq_ignore_ascii_case(rcol))
            .ok_or_else(|| SqlError::invalid_column(rcol))?.column_id;
        conn.execute(
            r#"
            INSERT INTO __sys_fk_columns (
                constraint_object_id, constraint_column_id, parent_object_id,
                parent_column_id, referenced_object_id, referenced_column_id
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            "#,
            params![
                fk_id,
                (idx + 1) as i32,
                parent_object_id,
                pcol_id,
                ref_meta.object_id,
                rcol_id,
            ],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    pockettsql_catalog::schema::bind_foreign_key_index(conn, Some(fk_id))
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
        return Err(SqlError::new(2749, 16, 2, format!("Invalid data type for identity column '{column}'.")));
    }
    if nullable == Some(true) {
        return Err(SqlError::new(8147, 16, 1, format!(
            "Could not create IDENTITY attribute on nullable column '{column}', table '{table}'."
        )));
    }
    Ok(())
}

fn validate_rowversion_count<'a>(columns: impl Iterator<Item = &'a SqlType>) -> Result<(), SqlError> {
    if columns.filter(|ty| **ty == SqlType::RowVersion).nth(1).is_some() {
        return Err(SqlError::new(2738, 16, 1, "A table can only have one timestamp column."));
    }
    Ok(())
}

struct BoundColumn {
    sql: String,
    ty: SqlType,
    nullable: Option<bool>,
    collation: Option<&'static str>,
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
        let collation = be.sql_type.is_string().then(|| {
            crate::expr::projected_collation(comp_expr, &ctx).unwrap_or("SQL_Latin1_General_CP1_CI_AS")
        });
        let sqlite_ty = match collation {
            Some(name) => format!("TEXT COLLATE {name}"),
            None => sql_type_to_sqlite_affinity(&be.sql_type).to_owned(),
        };
        let storage = if col.persisted { "STORED" } else { "VIRTUAL" };
        let col_sql = format!(
            "{} {sqlite_ty} GENERATED ALWAYS AS ({expr_sql}) {storage}",
            sqlite_ident(&col.name)
        );
        return Ok(BoundColumn { sql: col_sql, ty: be.sql_type, nullable: col.nullable, collation });
    }

    let (eff_ty, alias_nullable) = pockettsql_catalog::resolve_sql_type_alias(conn, &col.sql_type)?;
    let eff_nullable = if col.identity.is_some() {
        validate_identity_type(&eff_ty, &col.name, col.nullable, table_name_opt.unwrap_or("temporary table"))?;
        if col.encrypted_with.is_some() {
            return Err(SqlError::new(2749, 16, 1, "An identity column cannot be encrypted."));
        }
        Some(false)
    } else {
        col.nullable.or(alias_nullable)
    };

    let mut parts = vec![sqlite_ident(&col.name)];

    let is_int_identity_pk =
        is_single_pk && col.identity.is_some() && eff_ty.is_integer();

    if is_int_identity_pk {
        parts.push("INTEGER PRIMARY KEY AUTOINCREMENT".into());
        return Ok(BoundColumn { sql: parts.join(" "), ty: eff_ty, nullable: eff_nullable, collation: None });
    }

    if col.encrypted_with.is_some() {
        parts.push("BLOB".into());
    } else if let Some(col_raw) = &col.collation
        && eff_ty.is_string()
    {
        let canon = canonical_collation_name(col_raw).ok_or_else(|| {
            SqlError::new(448, 16, 1, format!("Invalid collation '{col_raw}'."))
        })?;
        parts.push(format!("TEXT COLLATE {canon}"));
    } else if is_single_pk && col.identity.is_none() && eff_ty.is_integer() {
        // Avoid SQLite's `INTEGER PRIMARY KEY` rowid alias so inserting NULL raises Msg 515.
        parts.push("INT".into());
    } else {
        parts.push(sql_type_to_sqlite_affinity(&eff_ty).into());
    }

    if eff_nullable == Some(false) || is_pk {
        parts.push("NOT NULL".into());
    }
    if col.is_primary_key && is_single_pk {
        parts.push("PRIMARY KEY".into());
    } else if col.is_unique && table_name_opt.is_none() {
        parts.push("UNIQUE".into());
    }
    if let Some(def_expr) = &col.default {
        if !matches!(def_expr, Expr::NextValueFor(_)) {
            let default = bind_default_expr(def_expr, conn)?;
            default.sql_type.validate_assignment_pair(&eff_ty)?;
            parts.push(format!("DEFAULT ({})", default.sql));
        }
    } else if col.is_row_start {
        parts.push(format!("DEFAULT ({})", period_start(&eff_ty)));
    } else if col.is_row_end {
        let digits = usize::from(period_scale(&eff_ty));
        parts.push(format!("DEFAULT ('9999-12-31 23:59:59.{:0<3}')", "9".repeat(digits)));
    } else if matches!(eff_ty, SqlType::RowVersion) {
        parts.push("DEFAULT X'0000000000000000'".into());
    }
    if table_name_opt.is_none() && let Some(fk) = &col.references {
        let (ref_meta, names) = foreign_target(conn, fk, 1)?;
        let ref_col = &names[0];
        let mut fk_sql = format!(
            "REFERENCES {} ({})",
            sqlite_ident(&ref_meta.physical_name),
            sqlite_ident(ref_col)
        );
        if let Some(act) = fk.on_delete {
            fk_sql.push_str(&format!(" ON DELETE {}", ref_action_sql(act)));
        }
        if let Some(act) = fk.on_update {
            fk_sql.push_str(&format!(" ON UPDATE {}", ref_action_sql(act)));
        }
        parts.push(fk_sql);
    }
    if table_name_opt.is_none() && let Some(ck) = &col.check_expr {
        let ck_sql = lower_ddl_expr(ck, conn, table_scope)?;
        let name = col.check_constraint_name.as_deref()
            .map(|n| format!("CONSTRAINT {} ", sqlite_ident(n))).unwrap_or_default();
        parts.push(format!("{name}CHECK ({ck_sql})"));
    }

    let collation = ddl_collation(&eff_ty, col.collation.as_deref());
    Ok(BoundColumn { sql: parts.join(" "), ty: eff_ty, nullable: eff_nullable, collation })
}

pub(super) fn sql_type_to_sqlite_affinity(ty: &SqlType) -> &'static str {
    match ty {
        SqlType::Bit | SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt => {
            "INTEGER"
        }
        SqlType::Real | SqlType::Float => "REAL",
        SqlType::Decimal { .. } | SqlType::Numeric { .. } | SqlType::Money | SqlType::SmallMoney => "TEXT COLLATE TSQL_DECIMAL",
        SqlType::Text | SqlType::NText | SqlType::Char(_) | SqlType::VarChar(_) | SqlType::NChar(_) | SqlType::NVarChar(_) => {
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
    fn definitions(columns: &[ColumnDef]) -> Self {
        let mut scope = Self::default();
        for c in columns.iter().filter(|c| c.computed_expr.is_none()) {
            scope.add(&c.name, &c.sql_type, c.nullable.unwrap_or(true), c.identity.is_some(), c.collation.as_deref());
        }
        scope
    }

    fn catalog(meta: &TableMeta) -> Self {
        let mut scope = Self::default();
        for c in &meta.columns {
            scope.add(&c.name, &c.sql_type, c.nullable, c.is_identity, c.collation_name.as_deref());
        }
        scope
    }

    fn add(&mut self, name: &str, ty: &SqlType, nullable: bool, is_identity: bool, label: Option<&str>) {
        self.columns.push(ScopeColumn {
            qualifier: None,
            display_name: name.into(),
            physical_name: name.into(),
            sql_type: ty.clone(),
            nullable,
            is_identity,
            computed_sql: None,
        });
        if let Some(collation) = ddl_collation(ty, label) {
            self.semantics.insert(name.to_ascii_lowercase(), crate::binder::ProjectionSemantics {
                collation: Some(collation), ..Default::default()
            });
        }
    }

    fn context<'a>(&self, conn: &'a Connection) -> BindContext<'a> {
        let mut ctx = BindContext::new(conn, &EmptySessionVars);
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
        Some(Expr::NextValueFor(obj)) => Ok(Some(format!("NEXT VALUE FOR {}.{}",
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
    conn.execute_batch(&format!("DROP TABLE {}", sqlite_table_ref(&meta.physical_name)))
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for sql in [
        "DELETE FROM __sys_modules WHERE object_id IN (SELECT object_id FROM __sys_triggers WHERE parent_class=1 AND parent_object_id=?1)",
        "DELETE FROM __sys_triggers WHERE parent_class=1 AND parent_object_id=?1",
        "DELETE FROM __sys_check_constraints WHERE parent_object_id=?1",
        "DELETE FROM __sys_column_domains WHERE object_id=?1",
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
    conn.execute("DELETE FROM __sys_columns WHERE object_id = ?1", params![meta.object_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute("DELETE FROM __sys_indexes WHERE object_id = ?1", params![meta.object_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute("DELETE FROM __sys_tables WHERE object_id = ?1", params![meta.object_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

