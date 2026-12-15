use chrono::{Datelike, Utc};
use pockettsql_catalog::{
    TableMeta, ensure_schema, find_table, parse_datetime_any, physical_table_name,
    record_check_constraint, set_temporal_enabled, upsert_temporal_meta,
};
use pockettsql_parser::{
    AlterTableAction, AlterTableStmt, ColumnDef, CreateIndexStmt, CreateTableStmt, Expr,
    ObjectName, ReferentialAction, TableConstraint, UnaryOp,
};
use pockettsql_types::{SqlError, SqlType, SqlValue, canonical_collation_name};
use rusqlite::{Connection, params};

use crate::binder::{BindContext, EmptySessionVars, ScopeColumn};
use crate::expr::lower_expr;
use crate::lower::{sqlite_ident, sqlite_table_ref};

fn ddl_prec_scale(ty: &SqlType) -> (i32, i32) {
    match ty {
        SqlType::Decimal { precision, scale } => (*precision as i32, *scale as i32),
        SqlType::Money => (19, 4),
        SqlType::SmallMoney => (10, 4),
        SqlType::Int => (10, 0),
        SqlType::BigInt => (19, 0),
        SqlType::SmallInt => (5, 0),
        SqlType::TinyInt => (3, 0),
        SqlType::Bit => (1, 0),
        SqlType::Date => (10, 0),
        SqlType::Time(s) => (16, *s as i32),
        SqlType::DateTime => (23, 3),
        SqlType::SmallDateTime => (16, 0),
        SqlType::DateTime2(s) => (27, *s as i32),
        SqlType::DateTimeOffset(s) => (34, *s as i32),
        _ => (0, 0),
    }
}

pub fn execute_create_schema(conn: &Connection, name: &str) -> Result<(), SqlError> {
    let existing: Option<i64> = conn
        .query_row(
            "SELECT schema_id FROM __sys_schemas WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
            |r| r.get(0),
        )
        .ok();
    if existing.is_some() {
        return Err(SqlError::object_already_exists(name));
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
    let schema_name = stmt.name.schema_name().unwrap_or("dbo");
    let table_name = stmt.name.table_name();

    if find_table(conn, schema_name, table_name)?.is_some() {
        return Err(SqlError::object_already_exists(table_name));
    }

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

    // Collect table-level PK columns & optional PK constraint name
    let mut table_pk_cols: Vec<String> = Vec::new();
    let mut pk_custom_name: Option<String> = None;
    for c in &stmt.constraints {
        if let TableConstraint::PrimaryKey { name, columns } = c {
            table_pk_cols.extend(columns.clone());
            if pk_custom_name.is_none() {
                pk_custom_name = name.clone();
            }
        }
    }
    for col in &stmt.columns {
        if col.is_primary_key && !table_pk_cols.iter().any(|x| x.eq_ignore_ascii_case(&col.name)) {
            table_pk_cols.push(col.name.clone());
        }
    }

    let table_col_scope = build_ddl_col_scope(&stmt.columns);
    let single_pk = table_pk_cols.len() == 1;
    let mut col_defs_sql = Vec::with_capacity(stmt.columns.len() + stmt.constraints.len());
    let mut resolved_col_types = Vec::with_capacity(stmt.columns.len());
    let mut resolved_col_nullables = Vec::with_capacity(stmt.columns.len());

    for col in &stmt.columns {
        let is_pk_col = table_pk_cols
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&col.name));
        let (col_sql, inferred_ty, inferred_nullable) = build_column_sql_with_scope_named(
            col,
            is_pk_col && single_pk,
            conn,
            &table_col_scope,
            Some(table_name),
        )?;
        col_defs_sql.push(col_sql);
        resolved_col_types.push(inferred_ty);
        resolved_col_nullables.push(inferred_nullable);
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
            TableConstraint::Unique { name, columns } => {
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
                let ref_schema = references.table.schema_name().unwrap_or("dbo");
                let ref_table = references.table.table_name();
                let ref_meta = find_table(conn, ref_schema, ref_table)?
                    .ok_or_else(|| SqlError::invalid_object(&references.table.display()))?;
                let local_cols: Vec<String> = columns.iter().map(|c| sqlite_ident(c)).collect();
                let ref_cols: Vec<String> = if references.columns.is_empty() {
                    ref_meta
                        .columns
                        .iter()
                        .filter(|c| c.is_primary_key)
                        .map(|c| sqlite_ident(&c.name))
                        .collect()
                } else {
                    references.columns.iter().map(|c| sqlite_ident(c)).collect()
                };
                let mut fk_sql = String::new();
                if let Some(fk_name) = name {
                    fk_sql.push_str(&format!("CONSTRAINT {} ", sqlite_ident(fk_name)));
                }
                fk_sql.push_str(&format!(
                    "FOREIGN KEY ({}) REFERENCES {} ({})",
                    local_cols.join(", "),
                    sqlite_ident(&ref_meta.physical_name),
                    ref_cols.join(", ")
                ));
                if let Some(act) = references.on_delete {
                    fk_sql.push_str(&format!(" ON DELETE {}", ref_action_sql(act)));
                }
                if let Some(act) = references.on_update {
                    fk_sql.push_str(&format!(" ON UPDATE {}", ref_action_sql(act)));
                }
                col_defs_sql.push(fk_sql);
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

    let create_sql = format!(
        "CREATE TABLE {} ({})",
        sqlite_table_ref(&phys),
        col_defs_sql.join(", ")
    );
    conn.execute_batch(&create_sql)
        .map_err(|e| SqlError::internal(format!("CREATE TABLE failed: {e}")))?;

    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    conn.execute(
        "INSERT INTO __sys_tables (schema_id, name, physical_name, create_date, modify_date, is_user_table, filegroup) VALUES (?1, ?2, ?3, ?4, ?4, 1, ?5)",
        params![schema_id, table_name, phys, now, filegroup],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;

    let object_id = conn.last_insert_rowid();

    for (idx, col) in stmt.columns.iter().enumerate() {
        let col_ty = &resolved_col_types[idx];
        let is_pk = table_pk_cols
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&col.name));
        let nullable = if is_pk {
            false
        } else {
            resolved_col_nullables[idx].unwrap_or(true)
        };
        let (is_id, seed, inc) = match col.identity {
            Some((s, i)) => (1i64, s, i),
            None => (0i64, 1, 1),
        };
        let collation = if col_ty.is_string() {
            Some(
                col.collation
                    .as_deref()
                    .map(|c| canonical_collation_name(c).unwrap_or(c).to_string())
                    .unwrap_or_else(|| "SQL_Latin1_General_CP1_CI_AS".into()),
            )
        } else {
            None
        };
        let default_str = match col.default.as_ref() {
            Some(Expr::NextValueFor(obj)) => Some(format!(
                "NEXT VALUE FOR {}.{}",
                obj.schema_name().unwrap_or("dbo"),
                obj.table_name()
            )),
            Some(e) => Some(format!("{e:?}")),
            None => None,
        };
        let (prec, scale) = ddl_prec_scale(col_ty);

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
                encryption_type, encryption_type_desc, encryption_algorithm_name, column_encryption_key_id
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)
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

    let mut next_index_id = 1i32;
    if !table_pk_cols.is_empty() {
        let pk_name = pk_custom_name.unwrap_or_else(|| format!("PK_{table_name}"));
        conn.execute(
            "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, columns_json) VALUES (?1, 1, ?2, 1, 1, 0, ?3)",
            params![object_id, pk_name, table_pk_cols.join(",")],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        next_index_id = 2;

        for (ord, pk_col) in table_pk_cols.iter().enumerate() {
            if let Some(col_idx) = stmt
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(pk_col))
            {
                conn.execute(
                    "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key) VALUES (?1, 1, ?2, ?3, ?2, 0)",
                    params![object_id, (ord + 1) as i32, (col_idx + 1) as i32],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
        }
    }

    for (col_idx, col) in stmt.columns.iter().enumerate() {
        if col.is_unique && !col.is_primary_key {
            let uq_name = format!("UQ_{table_name}_{}", col.name);
            let idx_id = next_index_id;
            conn.execute(
                "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, columns_json) VALUES (?1, ?2, ?3, 1, 0, 1, ?4)",
                params![object_id, idx_id, uq_name, col.name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
            conn.execute(
                "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key) VALUES (?1, ?2, 1, ?3, 1, 0)",
                params![object_id, idx_id, (col_idx + 1) as i32],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
            next_index_id += 1;
        }
    }
    let mut rec_uq_counter = 0usize;
    for constraint in &stmt.constraints {
        if let TableConstraint::Unique { name, columns } = constraint {
            rec_uq_counter += 1;
            let uq_name = name
                .clone()
                .unwrap_or_else(|| format!("UQ_{table_name}_{rec_uq_counter}"));
            let idx_id = next_index_id;
            conn.execute(
                "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, columns_json) VALUES (?1, ?2, ?3, 1, 0, 1, ?4)",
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
                        "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key) VALUES (?1, ?2, ?3, ?4, ?3, 0)",
                        params![object_id, idx_id, (ord + 1) as i32, (col_idx + 1) as i32],
                    )
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                }
            }
            next_index_id += 1;
        }
    }

    // Record Foreign Keys in __sys_fks and __sys_fk_columns
    for col in &stmt.columns {
        if let Some(fk) = &col.references {
            record_fk_metadata(
                conn,
                object_id,
                table_name,
                &stmt.columns,
                col.fk_constraint_name.as_deref(),
                std::slice::from_ref(&col.name),
                fk,
            )?;
        }
    }
    // Record Check constraints in __sys_check_constraints
    for (idx, col) in stmt.columns.iter().enumerate() {
        if let Some(ck) = &col.check_expr {
            let ck_sql = lower_ddl_expr(ck, conn, &table_col_scope)?;
            let ck_name = col
                .check_constraint_name
                .clone()
                .unwrap_or_else(|| format!("CK_{}_{}", table_name, col.name));
            record_check_constraint(conn, object_id, (idx + 1) as i32, &ck_name, &format!("({ck_sql})"))?;
        }
    }
    for (idx, constraint) in stmt.constraints.iter().enumerate() {
        match constraint {
            TableConstraint::ForeignKey {
                name,
                columns,
                references,
            } => {
                record_fk_metadata(
                    conn,
                    object_id,
                    table_name,
                    &stmt.columns,
                    name.as_deref(),
                    columns,
                    references,
                )?;
            }
            TableConstraint::Check { name, expr } => {
                let ck_sql = lower_ddl_expr(expr, conn, &table_col_scope)?;
                let ck_name = name
                    .clone()
                    .unwrap_or_else(|| format!("CK_{}_{}", table_name, idx + 1));
                record_check_constraint(conn, object_id, 0, &ck_name, &format!("({ck_sql})"))?;
            }
            _ => {}
        }
    }

    // Auto-increment ROWVERSION / TIMESTAMP triggers
    for col in &stmt.columns {
        if matches!(col.sql_type, SqlType::RowVersion) {
            create_rowversion_triggers(conn, &phys, &col.name)?;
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
                    SqlError::syntax(
                        "Temporal table requires PERIOD FOR SYSTEM_TIME or GENERATED ALWAYS AS ROW START/END.",
                        1,
                    )
                })?;
            let e = stmt
                .columns
                .iter()
                .find(|c| c.is_row_end)
                .map(|c| c.name.clone())
                .ok_or_else(|| {
                    SqlError::syntax("Temporal table requires GENERATED ALWAYS AS ROW END.", 1)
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
                persisted: false,
                check_expr: None,
                is_row_start: false,
                is_row_end: false,
                masking_function: None,
                encrypted_with: None,
                fk_constraint_name: None,
                check_constraint_name: None,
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

    Ok(())
}

fn create_temporal_triggers(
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
                "tsql_getutcdate()".to_string()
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
            UPDATE {t_q} SET {start_q} = tsql_getutcdate() WHERE rowid = NEW.rowid;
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

pub fn build_temp_table_ddl(
    phys: &str,
    columns: &[ColumnDef],
    constraints: &[TableConstraint],
    conn: &Connection,
) -> Result<String, SqlError> {
    let mut table_pk_cols: Vec<String> = Vec::new();
    for c in constraints {
        if let TableConstraint::PrimaryKey { columns: pkc, .. } = c {
            table_pk_cols.extend(pkc.clone());
        }
    }
    for col in columns {
        if col.is_primary_key && !table_pk_cols.iter().any(|x| x.eq_ignore_ascii_case(&col.name)) {
            table_pk_cols.push(col.name.clone());
        }
    }
    let single_pk = table_pk_cols.len() == 1;
    let mut parts = Vec::with_capacity(columns.len() + 1);
    for col in columns {
        let is_pk_col = table_pk_cols
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&col.name));
        parts.push(build_column_sql(col, is_pk_col && single_pk, conn)?);
    }
    if table_pk_cols.len() > 1 {
        let cols: Vec<String> = table_pk_cols.iter().map(|c| sqlite_ident(c)).collect();
        parts.push(format!("PRIMARY KEY ({})", cols.join(", ")));
    }
    Ok(format!(
        "CREATE TEMP TABLE {} ({})",
        sqlite_ident(phys),
        parts.join(", ")
    ))
}

fn record_fk_metadata(
    conn: &Connection,
    parent_object_id: i64,
    table_name: &str,
    parent_cols_def: &[ColumnDef],
    fk_name_opt: Option<&str>,
    parent_cols: &[String],
    fk: &pockettsql_parser::ForeignKeyRef,
) -> Result<(), SqlError> {
    let ref_schema = fk.table.schema_name().unwrap_or("dbo");
    let ref_table = fk.table.table_name();
    let Some(ref_meta) = find_table(conn, ref_schema, ref_table)? else {
        return Ok(());
    };
    let ref_col_names: Vec<String> = if fk.columns.is_empty() {
        ref_meta
            .columns
            .iter()
            .filter(|c| c.is_primary_key)
            .map(|c| c.name.clone())
            .collect()
    } else {
        fk.columns.clone()
    };
    let fk_name = fk_name_opt.map(|s| s.to_string()).unwrap_or_else(|| {
        format!(
            "FK_{}_{}_{}",
            table_name,
            ref_table,
            parent_cols.first().map(|s| s.as_str()).unwrap_or("Id")
        )
    });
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
        let pcol_id = parent_cols_def
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(pcol))
            .map(|i| (i + 1) as i32)
            .unwrap_or(1);
        let rcol_id = ref_col_names
            .get(idx)
            .and_then(|rn| {
                ref_meta
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(rn))
                    .map(|c| c.column_id)
            })
            .unwrap_or(1);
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
    Ok(())
}

fn ref_action_code(act: ReferentialAction) -> i32 {
    match act {
        ReferentialAction::NoAction => 0,
        ReferentialAction::Cascade => 1,
        ReferentialAction::SetNull => 2,
        ReferentialAction::SetDefault => 3,
    }
}

fn create_rowversion_triggers(
    conn: &Connection,
    phys: &str,
    col_name: &str,
) -> Result<(), SqlError> {
    let t_quoted = sqlite_ident(phys);
    let c_quoted = sqlite_ident(col_name);
    let ins_trig = sqlite_ident(&format!("__rv_ins_{phys}_{col_name}"));
    let upd_trig = sqlite_ident(&format!("__rv_upd_{phys}_{col_name}"));
    conn.execute_batch(&format!(
        r#"
        DROP TRIGGER IF EXISTS {ins_trig};
        CREATE TRIGGER {ins_trig} AFTER INSERT ON {t_quoted}
        BEGIN
            UPDATE __sys_rowversion_seq SET val = val + 1 WHERE id = 1;
            UPDATE {t_quoted}
            SET {c_quoted} = tsql_rowversion_bytes((SELECT val FROM __sys_rowversion_seq WHERE id = 1))
            WHERE rowid = NEW.rowid;
        END;

        DROP TRIGGER IF EXISTS {upd_trig};
        CREATE TRIGGER {upd_trig} AFTER UPDATE ON {t_quoted}
        BEGIN
            UPDATE __sys_rowversion_seq SET val = val + 1 WHERE id = 1;
            UPDATE {t_quoted}
            SET {c_quoted} = tsql_rowversion_bytes((SELECT val FROM __sys_rowversion_seq WHERE id = 1))
            WHERE rowid = NEW.rowid;
        END;
        "#
    ))
    .map_err(|e| SqlError::internal(format!("Failed to create rowversion triggers: {e}")))?;
    Ok(())
}

fn build_column_sql(
    col: &ColumnDef,
    is_single_pk: bool,
    conn: &Connection,
) -> Result<String, SqlError> {
    build_column_sql_with_scope_named(col, is_single_pk, conn, &[], None).map(|(s, _, _)| s)
}

fn build_column_sql_with_scope_named(
    col: &ColumnDef,
    is_single_pk: bool,
    conn: &Connection,
    table_scope: &[ScopeColumn],
    table_name_opt: Option<&str>,
) -> Result<(String, SqlType, Option<bool>), SqlError> {
    if let Some(comp_expr) = &col.computed_expr {
        let vars = EmptySessionVars;
        let mut ctx = BindContext::new(conn, &vars);
        let be = lower_expr(comp_expr, &mut ctx, table_scope)?;
        let expr_sql = inline_ddl_params(&be.sql, &ctx.params);
        let sqlite_ty = sql_type_to_sqlite_affinity(&be.sql_type);
        let storage = if col.persisted { "STORED" } else { "VIRTUAL" };
        let col_sql = format!(
            "{} {sqlite_ty} GENERATED ALWAYS AS ({expr_sql}) {storage}",
            sqlite_ident(&col.name)
        );
        return Ok((col_sql, be.sql_type, col.nullable));
    }

    let (eff_ty, alias_nullable) = pockettsql_catalog::resolve_sql_type_alias(conn, &col.sql_type)?;
    let eff_nullable = col.nullable.or(alias_nullable);

    let mut parts = vec![sqlite_ident(&col.name)];

    let is_int_identity_pk =
        is_single_pk && col.identity.is_some() && eff_ty.is_integer();

    if is_int_identity_pk {
        parts.push("INTEGER PRIMARY KEY AUTOINCREMENT".into());
        return Ok((parts.join(" "), eff_ty, eff_nullable));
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

    if eff_nullable == Some(false) || is_single_pk {
        parts.push("NOT NULL".into());
    }
    if col.is_primary_key && is_single_pk {
        parts.push("PRIMARY KEY".into());
    } else if col.is_unique {
        parts.push("UNIQUE".into());
    }
    if let Some(def_expr) = &col.default {
        if let Some(def_sql) = lower_default_expr(def_expr, &eff_ty, conn)? {
            parts.push(format!("DEFAULT ({def_sql})"));
        }
    } else if col.is_row_start {
        parts.push("DEFAULT (tsql_getutcdate())".into());
    } else if col.is_row_end {
        parts.push("DEFAULT ('9999-12-31 23:59:59.999')".into());
    } else if matches!(eff_ty, SqlType::RowVersion) {
        parts.push("DEFAULT X'0000000000000000'".into());
    }
    if let Some(fk) = &col.references {
        let ref_schema = fk.table.schema_name().unwrap_or("dbo");
        let ref_table = fk.table.table_name();
        let ref_meta = find_table(conn, ref_schema, ref_table)?
            .ok_or_else(|| SqlError::invalid_object(&fk.table.display()))?;
        let ref_col = fk
            .columns
            .first()
            .cloned()
            .or_else(|| {
                ref_meta
                    .columns
                    .iter()
                    .find(|c| c.is_primary_key)
                    .map(|c| c.name.clone())
            })
            .unwrap_or_else(|| "Id".into());
        let mut fk_sql = format!(
            "REFERENCES {} ({})",
            sqlite_ident(&ref_meta.physical_name),
            sqlite_ident(&ref_col)
        );
        if let Some(act) = fk.on_delete {
            fk_sql.push_str(&format!(" ON DELETE {}", ref_action_sql(act)));
        }
        if let Some(act) = fk.on_update {
            fk_sql.push_str(&format!(" ON UPDATE {}", ref_action_sql(act)));
        }
        parts.push(fk_sql);
    }
    if let Some(ck) = &col.check_expr {
        let ck_sql = lower_ddl_expr(ck, conn, table_scope)?;
        if let Some(tname) = table_name_opt {
            let ckn = format!("CK_{tname}_{}", col.name);
            parts.push(format!("CONSTRAINT {} CHECK ({ck_sql})", sqlite_ident(&ckn)));
        } else {
            parts.push(format!("CHECK ({ck_sql})"));
        }
    }

    Ok((parts.join(" "), eff_ty, eff_nullable))
}

fn sql_type_to_sqlite_affinity(ty: &SqlType) -> &'static str {
    match ty {
        SqlType::Bit | SqlType::TinyInt | SqlType::SmallInt | SqlType::Int | SqlType::BigInt => {
            "INTEGER"
        }
        SqlType::Real | SqlType::Float => "REAL",
        SqlType::Decimal { .. } | SqlType::Money | SqlType::SmallMoney => "TEXT COLLATE TSQL_DECIMAL",
        SqlType::Char(_) | SqlType::VarChar(_) | SqlType::NChar(_) | SqlType::NVarChar(_) => {
            "TEXT COLLATE SQL_Latin1_General_CP1_CI_AS"
        }
        SqlType::Binary(_)
        | SqlType::VarBinary(_)
        | SqlType::UniqueIdentifier
        | SqlType::RowVersion => "BLOB",
        SqlType::Date
        | SqlType::Time(_)
        | SqlType::DateTime
        | SqlType::SmallDateTime
        | SqlType::DateTime2(_)
        | SqlType::DateTimeOffset(_)
        | SqlType::Xml
        | SqlType::HierarchyId
        | SqlType::SqlVariant
        | SqlType::Geometry
        | SqlType::Geography
        | SqlType::Json
        | SqlType::Vector(_)
        | SqlType::UserDefined(_) => "TEXT",
        SqlType::Null => "TEXT",
    }
}

fn build_ddl_col_scope(columns: &[ColumnDef]) -> Vec<ScopeColumn> {
    columns
        .iter()
        .filter(|c| c.computed_expr.is_none())
        .map(|c| ScopeColumn {
            qualifier: None,
            display_name: c.name.clone(),
            physical_name: c.name.clone(),
            sql_type: c.sql_type.clone(),
            nullable: c.nullable.unwrap_or(true),
            is_identity: c.identity.is_some(),
            computed_sql: None,
        })
        .collect()
}

fn lower_ddl_expr(expr: &Expr, conn: &Connection, scope: &[ScopeColumn]) -> Result<String, SqlError> {
    let vars = EmptySessionVars;
    let mut ctx = BindContext::new(conn, &vars);
    let be = lower_expr(expr, &mut ctx, scope)?;
    Ok(inline_ddl_params(&be.sql, &ctx.params))
}

fn inline_ddl_params(sql: &str, params: &[SqlValue]) -> String {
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

fn lower_default_expr(
    expr: &Expr,
    target_ty: &SqlType,
    conn: &Connection,
) -> Result<Option<String>, SqlError> {
    match expr {
        Expr::Int(s) => Ok(Some(if target_ty.is_decimal() {
            format!("'{s}'")
        } else {
            s.clone()
        })),
        Expr::Float(s) => Ok(Some(if target_ty.is_decimal() {
            format!("'{s}'")
        } else {
            s.clone()
        })),
        Expr::Bool(b) => Ok(Some(if *b { "1".into() } else { "0".into() })),
        Expr::String { value, .. } => {
            let esc = value.replace('\'', "''");
            Ok(Some(format!("'{esc}'")))
        }
        Expr::Null => Ok(Some("NULL".into())),
        Expr::Unary { op, expr: inner } => match (op, inner.as_ref()) {
            (UnaryOp::Minus, Expr::Int(s)) => Ok(Some(if target_ty.is_decimal() {
                format!("'-{s}'")
            } else {
                format!("-{s}")
            })),
            (UnaryOp::Minus, Expr::Float(s)) => Ok(Some(if target_ty.is_decimal() {
                format!("'-{s}'")
            } else {
                format!("-{s}")
            })),
            (UnaryOp::Plus, _) => lower_default_expr(inner, target_ty, conn),
            _ => Ok(None),
        },
        Expr::Cast {
            expr: inner,
            sql_type,
            is_try: false,
        }
        | Expr::Convert {
            expr: inner,
            sql_type,
            is_try: false,
            ..
        } => lower_default_expr(inner, sql_type, conn),
        Expr::FunctionCall { name, .. } => {
            let up = name.table_name().to_ascii_uppercase();
            match up.as_str() {
                "GETDATE" | "SYSDATETIME" => Ok(Some("tsql_getdate()".into())),
                "GETUTCDATE" | "SYSUTCDATETIME" => Ok(Some("tsql_getutcdate()".into())),
                "SYSDATETIMEOFFSET" => Ok(Some("tsql_sysdatetimeoffset()".into())),
                "NEWID" | "NEWSEQUENTIALID" => Ok(Some("tsql_newid()".into())),
                _ => {
                    let vars = EmptySessionVars;
                    let mut ctx = BindContext::new(conn, &vars);
                    if let Ok(be) = lower_expr(expr, &mut ctx, &[])
                        && ctx.params.is_empty()
                    {
                        return Ok(Some(be.sql));
                    }
                    Ok(None)
                }
            }
        }
        Expr::Ident(id)
            if id.eq_ignore_ascii_case("USER")
                || id.eq_ignore_ascii_case("CURRENT_USER")
                || id.eq_ignore_ascii_case("SESSION_USER") =>
        {
            Ok(Some("'dbo'".into()))
        }
        Expr::Ident(id) if id.eq_ignore_ascii_case("SYSTEM_USER") => {
            Ok(Some("tsql_suser_sname()".into()))
        }
        _ => {
            let vars = EmptySessionVars;
            let mut ctx = BindContext::new(conn, &vars);
            if let Ok(be) = lower_expr(expr, &mut ctx, &[])
                && ctx.params.is_empty()
            {
                return Ok(Some(be.sql));
            }
            Ok(None)
        }
    }
}

fn ref_action_sql(act: ReferentialAction) -> &'static str {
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

    conn.execute_batch(&format!("DROP TABLE IF EXISTS {}", sqlite_table_ref(&meta.physical_name)))
        .map_err(|e| SqlError::internal(e.to_string()))?;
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

pub fn execute_alter_table(conn: &Connection, stmt: &AlterTableStmt) -> Result<(), SqlError> {
    let schema = stmt.name.schema_name().unwrap_or("dbo");
    let table = stmt.name.table_name();
    let meta = find_table(conn, schema, table)?
        .ok_or_else(|| SqlError::invalid_object(&stmt.name.display()))?;
    let mut next_col_id = meta.columns.iter().map(|c| c.column_id).max().unwrap_or(0) + 1;

    let mut scope_cols: Vec<ScopeColumn> = meta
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

    for action in &stmt.actions {
        match action {
            AlterTableAction::AddColumn(col) => {
                let (col_sql, resolved_ty, resolved_nullable) = build_column_sql_with_scope_named(
                    col,
                    false,
                    conn,
                    &scope_cols,
                    Some(&meta.physical_name),
                )?;
                conn.execute_batch(&format!(
                    "ALTER TABLE {} ADD COLUMN {col_sql}",
                    sqlite_ident(&meta.physical_name)
                ))
                .map_err(|e| SqlError::internal(e.to_string()))?;
                let collation = if resolved_ty.is_string() {
                    Some(
                        col.collation
                            .as_deref()
                            .map(|c| canonical_collation_name(c).unwrap_or(c).to_string())
                            .unwrap_or_else(|| "SQL_Latin1_General_CP1_CI_AS".into()),
                    )
                } else {
                    None
                };
                let (prec, scale) = ddl_prec_scale(&resolved_ty);
                let default_str = match col.default.as_ref() {
                    Some(Expr::NextValueFor(obj)) => Some(format!(
                        "NEXT VALUE FOR {}.{}",
                        obj.schema_name().unwrap_or("dbo"),
                        obj.table_name()
                    )),
                    Some(e) => Some(format!("{e:?}")),
                    None => col.computed_expr.as_ref().map(|e| format!("{e:?}")),
                };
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
                        encryption_type, encryption_type_desc, encryption_algorithm_name, column_encryption_key_id
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 1, 1, 0, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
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
                        params![meta.object_id, next_col_id, dom_schema, dom_name],
                    )
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                }
                if matches!(col.sql_type, SqlType::RowVersion) {
                    create_rowversion_triggers(conn, &meta.physical_name, &col.name)?;
                }
                scope_cols.push(ScopeColumn {
                    qualifier: None,
                    display_name: col.name.clone(),
                    physical_name: col.name.clone(),
                    sql_type: resolved_ty,
                    nullable: col.nullable.unwrap_or(true),
                    is_identity: false,
                    computed_sql: None,
                });
                next_col_id += 1;
            }
            AlterTableAction::DropColumn(cname) => {
                if let Err(_e) = conn.execute_batch(&format!(
                    "ALTER TABLE {} DROP COLUMN {}",
                    sqlite_ident(&meta.physical_name),
                    sqlite_ident(cname)
                )) {
                    let cname_own = cname.clone();
                    rebuild_sqlite_table(conn, &meta.physical_name, Some(cname), |clause| {
                        !clause_defines_or_constrains_col(clause, &cname_own)
                    })?;
                }
                conn.execute(
                    "DELETE FROM __sys_index_columns WHERE object_id = ?1 AND column_id IN (SELECT column_id FROM __sys_columns WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                    params![meta.object_id, cname],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
                conn.execute(
                    "DELETE FROM __sys_fk_columns WHERE parent_object_id = ?1 AND parent_column_id IN (SELECT column_id FROM __sys_columns WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                    params![meta.object_id, cname],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
                conn.execute(
                    "DELETE FROM __sys_columns WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![meta.object_id, cname],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
            AlterTableAction::AlterColumn(col) => {
                let Some(existing) = meta
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&col.name))
                else {
                    return Err(SqlError::invalid_column(&col.name));
                };
                let (eff_ty, alias_nullable) =
                    pockettsql_catalog::resolve_sql_type_alias(conn, &col.sql_type)?;
                let eff_nullable = col.nullable.or(alias_nullable);
                if eff_nullable == Some(false) {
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
                        .unwrap_or(0);
                    if has_null != 0 {
                        return Err(SqlError::cannot_insert_null(&col.name, table));
                    }
                }
                validate_alter_column_existing_rows(conn, &meta.physical_name, &existing.name, &eff_ty)?;
                let (prec, scale) = ddl_prec_scale(&eff_ty);
                let is_nullable = match eff_nullable {
                    Some(b) => b,
                    None => existing.nullable,
                };
                conn.execute(
                    r#"
                    UPDATE __sys_columns
                    SET type_spec = ?1, system_type_id = ?2, max_length = ?3,
                        precision = ?4, scale = ?5, is_nullable = ?6
                    WHERE object_id = ?7 AND column_id = ?8
                    "#,
                    params![
                        eff_ty.serialize_spec(),
                        eff_ty.system_type_id() as i32,
                        eff_ty.max_length_bytes() as i32,
                        prec,
                        scale,
                        if is_nullable { 1 } else { 0 },
                        meta.object_id,
                        existing.column_id,
                    ],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
            AlterTableAction::AddConstraint(constraint) => {
                execute_add_constraint(conn, table, &meta, constraint, true)?;
            }
            AlterTableAction::AddConstraintWithCheck {
                constraint,
                with_check,
            } => {
                execute_add_constraint(conn, table, &meta, constraint, *with_check)?;
            }
            AlterTableAction::ToggleConstraint {
                with_check,
                enable,
                constraint,
            } => {
                if !*enable {
                    if let Some(cname) = constraint {
                        conn.execute(
                            "UPDATE __sys_check_constraints SET is_disabled = 1, is_not_trusted = 1 WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                            params![meta.object_id, cname],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                        conn.execute(
                            "UPDATE __sys_fks SET is_disabled = 1, is_not_trusted = 1 WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                            params![meta.object_id, cname],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    } else {
                        conn.execute(
                            "UPDATE __sys_check_constraints SET is_disabled = 1, is_not_trusted = 1 WHERE parent_object_id = ?1",
                            params![meta.object_id],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                        conn.execute(
                            "UPDATE __sys_fks SET is_disabled = 1, is_not_trusted = 1 WHERE parent_object_id = ?1",
                            params![meta.object_id],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    }
                } else {
                    let validate_existing = *with_check == Some(true);
                    if validate_existing {
                        validate_table_constraints_in_conn(
                            conn,
                            &meta,
                            constraint.as_deref(),
                            false,
                        )?;
                    }
                    let not_trusted_val = i32::from(!validate_existing);
                    if let Some(cname) = constraint {
                        conn.execute(
                            "UPDATE __sys_check_constraints SET is_disabled = 0, is_not_trusted = CASE WHEN ?3 = 0 THEN 0 ELSE 1 END WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                            params![meta.object_id, cname, not_trusted_val],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                        conn.execute(
                            "UPDATE __sys_fks SET is_disabled = 0, is_not_trusted = CASE WHEN ?3 = 0 THEN 0 ELSE 1 END WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                            params![meta.object_id, cname, not_trusted_val],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    } else {
                        conn.execute(
                            "UPDATE __sys_check_constraints SET is_disabled = 0, is_not_trusted = CASE WHEN ?2 = 0 THEN 0 ELSE 1 END WHERE parent_object_id = ?1",
                            params![meta.object_id, not_trusted_val],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                        conn.execute(
                            "UPDATE __sys_fks SET is_disabled = 0, is_not_trusted = CASE WHEN ?2 = 0 THEN 0 ELSE 1 END WHERE parent_object_id = ?1",
                            params![meta.object_id, not_trusted_val],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    }
                }
            }
            AlterTableAction::DropConstraint(cname) => {
                let idx_phys = format!("{}__{}", meta.physical_name, cname.to_ascii_lowercase());
                let _ = conn.execute_batch(&format!("DROP INDEX IF EXISTS {}", sqlite_ident(&idx_phys)));

                // Collect local column names for any matching FK constraint so we can strip
                // physical SQLite FOREIGN KEY (...) clauses even when unnamed in sqlite_master.
                let mut fk_cols: Vec<String> = Vec::new();
                if let Ok(mut fk_stmt) = conn.prepare(
                    "SELECT c.name
                     FROM __sys_fks f
                     JOIN __sys_fk_columns fc ON fc.constraint_object_id = f.object_id
                     JOIN __sys_columns c ON c.object_id = f.parent_object_id AND c.column_id = fc.parent_column_id
                     WHERE f.parent_object_id = ?1 AND f.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                     ORDER BY fc.constraint_column_id",
                ) && let Ok(rows) = fk_stmt.query_map(params![meta.object_id, cname], |r| r.get::<_, String>(0))
                {
                    for col in rows.flatten() {
                        fk_cols.push(col);
                    }
                }
                let _ = rebuild_sqlite_table_dropping_constraint(
                    conn,
                    &meta.physical_name,
                    cname,
                    &fk_cols,
                )?;

                // Clear matching default constraint metadata on columns (`DF_<table>_<col>`).
                for col in &meta.columns {
                    let auto_df = format!("DF_{}_{}", meta.table_name, col.name);
                    if cname.eq_ignore_ascii_case(&auto_df) {
                        conn.execute(
                            "UPDATE __sys_columns SET default_expr = NULL WHERE object_id = ?1 AND column_id = ?2",
                            params![meta.object_id, col.column_id],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    }
                }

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
                conn.execute(
                    "DELETE FROM __sys_check_constraints WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![meta.object_id, cname],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
            AlterTableAction::SetSystemVersioning {
                enabled,
                history_table: _,
            } => {
                set_temporal_enabled(conn, meta.object_id, *enabled)?;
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
                pockettsql_catalog::enable_table_change_tracking(
                    conn,
                    schema,
                    table,
                    *track_columns_updated,
                )?;
            }
            AlterTableAction::DisableChangeTracking => {
                pockettsql_catalog::disable_table_change_tracking(conn, schema, table)?;
            }
        }
    }
    Ok(())
}

fn execute_add_constraint(
    conn: &Connection,
    table: &str,
    meta: &TableMeta,
    constraint: &TableConstraint,
    with_check: bool,
) -> Result<(), SqlError> {
    match constraint {
        TableConstraint::Unique { name, columns } => {
            let idx_name = name
                .clone()
                .unwrap_or_else(|| format!("UQ_{}_{}", table, columns.join("_")));
            let idx_phys = format!("{}__{}", meta.physical_name, idx_name.to_ascii_lowercase());
            let cols_sql: Vec<String> = columns.iter().map(|c| sqlite_ident(c)).collect();
            conn.execute_batch(&format!(
                "CREATE UNIQUE INDEX {} ON {} ({})",
                sqlite_ident(&idx_phys),
                sqlite_ident(&meta.physical_name),
                cols_sql.join(", ")
            ))
            .map_err(|e| SqlError::internal(e.to_string()))?;
            let next_idx: i32 = conn
                .query_row(
                    "SELECT COALESCE(MAX(index_id), 1) + 1 FROM __sys_indexes WHERE object_id = ?1",
                    params![meta.object_id],
                    |r| r.get(0),
                )
                .unwrap_or(2);
            conn.execute(
                "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, columns_json) VALUES (?1, ?2, ?3, 1, 0, 1, ?4)",
                params![meta.object_id, next_idx, idx_name, columns.join(",")],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
            for (ord, uq_col) in columns.iter().enumerate() {
                if let Some(col_meta) = meta
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(uq_col))
                {
                    conn.execute(
                        "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key) VALUES (?1, ?2, ?3, ?4, ?3, 0)",
                        params![meta.object_id, next_idx, (ord + 1) as i32, col_meta.column_id],
                    )
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                }
            }
        }
        TableConstraint::ForeignKey {
            name,
            columns,
            references,
        } => {
            let fk_name = name.clone().unwrap_or_else(|| {
                format!(
                    "FK_{}_{}_{}",
                    table,
                    references.table.table_name(),
                    columns.first().map(|s| s.as_str()).unwrap_or("Id")
                )
            });
            record_fk_metadata(
                conn,
                meta.object_id,
                table,
                &[],
                Some(&fk_name),
                columns,
                references,
            )?;
            if with_check {
                if let Err(e) =
                    validate_table_constraints_in_conn(conn, meta, Some(&fk_name), false)
                {
                    let _ = conn.execute(
                        "DELETE FROM __sys_fk_columns WHERE constraint_object_id IN (SELECT object_id FROM __sys_fks WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                        params![meta.object_id, fk_name],
                    );
                    let _ = conn.execute(
                        "DELETE FROM __sys_fks WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                        params![meta.object_id, fk_name],
                    );
                    return Err(e);
                }
            } else {
                conn.execute(
                    "UPDATE __sys_fks SET is_not_trusted = 1 WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![meta.object_id, fk_name],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
        }
        TableConstraint::Check { name, expr } => {
            let col_scope: Vec<ScopeColumn> = meta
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
            let ck_sql = lower_ddl_expr(expr, conn, &col_scope)?;
            let ck_name = name.clone().unwrap_or_else(|| format!("CK_{table}"));
            record_check_constraint(conn, meta.object_id, 0, &ck_name, &format!("({ck_sql})"))?;
            if with_check {
                if let Err(e) =
                    validate_table_constraints_in_conn(conn, meta, Some(&ck_name), false)
                {
                    let _ = conn.execute(
                        "DELETE FROM __sys_check_constraints WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                        params![meta.object_id, ck_name],
                    );
                    return Err(e);
                }
            } else {
                conn.execute(
                    "UPDATE __sys_check_constraints SET is_not_trusted = 1 WHERE parent_object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![meta.object_id, ck_name],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
        }
        TableConstraint::PrimaryKey { .. } => {}
        TableConstraint::Default { column, expr, .. } => {
            let def_sql = lower_ddl_expr(expr, conn, &[])?;
            let tagged = format!("__SQL__:{def_sql}");
            conn.execute(
                "UPDATE __sys_columns SET default_expr = ?1 WHERE object_id = ?2 AND name = ?3 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![tagged, meta.object_id, column],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        }
    }
    Ok(())
}

pub fn validate_table_constraints_in_conn(
    conn: &Connection,
    meta: &TableMeta,
    target_constraint: Option<&str>,
    only_enabled: bool,
) -> Result<(), SqlError> {
    let phys = sqlite_ident(&meta.physical_name);
    let enabled_cond = if only_enabled { " AND is_disabled = 0" } else { "" };

    // 1. Validate CHECK constraints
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
            return Err(SqlError::new(
                547,
                16,
                0,
                format!(
                    "The statement conflicted with the CHECK constraint \"{ck_name}\". The conflict occurred in table \"{}.{}\".",
                    meta.schema_name, meta.table_name
                ),
            ));
        }
    }

    // 2. Validate FOREIGN KEY constraints
    let fk_enabled = if only_enabled { " AND f.is_disabled = 0" } else { "" };
    let fk_sql = if target_constraint.is_some() {
        format!(
            "SELECT f.name, f.parent_columns, f.referenced_columns, tr.physical_name, sr.name, tr.name \
             FROM __sys_fks f \
             JOIN __sys_tables tr ON tr.object_id = f.referenced_object_id \
             JOIN __sys_schemas sr ON sr.schema_id = tr.schema_id \
             WHERE f.parent_object_id = ?1 AND f.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS{fk_enabled}"
        )
    } else {
        format!(
            "SELECT f.name, f.parent_columns, f.referenced_columns, tr.physical_name, sr.name, tr.name \
             FROM __sys_fks f \
             JOIN __sys_tables tr ON tr.object_id = f.referenced_object_id \
             JOIN __sys_schemas sr ON sr.schema_id = tr.schema_id \
             WHERE f.parent_object_id = ?1{fk_enabled}"
        )
    };
    let mut fk_rows = Vec::new();
    {
        let mut st = conn.prepare(&fk_sql).map_err(|e| SqlError::internal(e.to_string()))?;
        if let Some(cname) = target_constraint {
            let mut it = st
                .query(params![meta.object_id, cname])
                .map_err(|e| SqlError::internal(e.to_string()))?;
            while let Some(r) = it.next().map_err(|e| SqlError::internal(e.to_string()))? {
                let err_m = |e: rusqlite::Error| SqlError::internal(e.to_string());
                fk_rows.push((
                    r.get::<_, String>(0).map_err(err_m)?,
                    r.get::<_, String>(1).map_err(err_m)?,
                    r.get::<_, String>(2).map_err(err_m)?,
                    r.get::<_, String>(3).map_err(err_m)?,
                    r.get::<_, String>(4).map_err(err_m)?,
                    r.get::<_, String>(5).map_err(err_m)?,
                ));
            }
        } else {
            let mut it = st
                .query(params![meta.object_id])
                .map_err(|e| SqlError::internal(e.to_string()))?;
            while let Some(r) = it.next().map_err(|e| SqlError::internal(e.to_string()))? {
                let err_m = |e: rusqlite::Error| SqlError::internal(e.to_string());
                fk_rows.push((
                    r.get::<_, String>(0).map_err(err_m)?,
                    r.get::<_, String>(1).map_err(err_m)?,
                    r.get::<_, String>(2).map_err(err_m)?,
                    r.get::<_, String>(3).map_err(err_m)?,
                    r.get::<_, String>(4).map_err(err_m)?,
                    r.get::<_, String>(5).map_err(err_m)?,
                ));
            }
        }
    }
    for (fk_name, pcols_csv, rcols_csv, ref_phys, _ref_schema, _ref_tbl) in fk_rows {
        let pcols: Vec<&str> = pcols_csv.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
        let rcols: Vec<&str> = rcols_csv.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
        if pcols.is_empty() || pcols.len() != rcols.len() {
            continue;
        }
        let non_null: Vec<String> = pcols
            .iter()
            .map(|c| format!("p.{} IS NOT NULL", sqlite_ident(c)))
            .collect();
        let joins: Vec<String> = pcols
            .iter()
            .zip(rcols.iter())
            .map(|(pc, rc)| format!("r.{} = p.{}", sqlite_ident(rc), sqlite_ident(pc)))
            .collect();
        let probe = format!(
            "SELECT COUNT(*) FROM {phys} p WHERE ({}) AND NOT EXISTS (SELECT 1 FROM {} r WHERE {})",
            non_null.join(" AND "),
            sqlite_ident(&ref_phys),
            joins.join(" AND ")
        );
        let bad: i64 = conn
            .query_row(&probe, [], |r| r.get(0))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if bad > 0 {
            return Err(SqlError::new(
                547,
                16,
                0,
                format!(
                    "The statement conflicted with the FOREIGN KEY constraint \"{fk_name}\". The conflict occurred in table \"{}.{}\".",
                    meta.schema_name, meta.table_name
                ),
            ));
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

    let mut cols = Vec::with_capacity(stmt.columns.len());
    let mut col_names = Vec::with_capacity(stmt.columns.len());
    for o in &stmt.columns {
        let name = match &o.expr {
            Expr::Ident(s) => s.clone(),
            Expr::CompoundIdent(p) => p.last().cloned().unwrap_or_default(),
            _ => return Err(SqlError::syntax("Invalid index column.", 1)),
        };
        let dir = if o.asc { "ASC" } else { "DESC" };
        cols.push(format!("{} {dir}", sqlite_ident(&name)));
        col_names.push(name);
    }

    let mut sqlite_cols = cols.clone();
    if !stmt.unique {
        for inc in &stmt.included_columns {
            if !col_names.iter().any(|k| k.eq_ignore_ascii_case(inc)) {
                sqlite_cols.push(format!("{} ASC", sqlite_ident(inc)));
            }
        }
    }

    let uniq = if stmt.unique { "UNIQUE " } else { "" };
    let idx_phys = format!("{}__{}", meta.physical_name, stmt.name.to_ascii_lowercase());
    let where_sql = if let Some(w) = &stmt.where_clause {
        let col_scope: Vec<ScopeColumn> = meta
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
    conn.execute_batch(&format!(
        "CREATE {uniq}INDEX {idx_qual} ON {tbl_bare} ({}){where_sql}",
        sqlite_cols.join(", ")
    ))
    .map_err(|e| SqlError::internal(e.to_string()))?;

    if !record_catalog {
        return Ok(());
    }

    let has_filter = if stmt.where_clause.is_some() { 1i32 } else { 0i32 };
    let filter_def = stmt
        .where_clause
        .as_ref()
        .map(|_| where_sql.trim_start_matches(" WHERE ").to_string());
    let next_idx: i32 = conn
        .query_row(
            "SELECT COALESCE(MAX(index_id), 1) + 1 FROM __sys_indexes WHERE object_id = ?1",
            params![meta.object_id],
            |r| r.get(0),
        )
        .unwrap_or(2);
    conn.execute(
        "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, has_filter, filter_definition, is_disabled, columns_json) VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?6, 0, ?7)",
        params![
            meta.object_id,
            next_idx,
            stmt.name,
            if stmt.unique { 1 } else { 0 },
            has_filter,
            filter_def,
            col_names.join(","),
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
            .find(|c| c.name.eq_ignore_ascii_case(cname))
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
            .find(|c| c.name.eq_ignore_ascii_case(inc))
        {
            conn.execute(
                "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key, is_included_column) VALUES (?1, ?2, ?3, ?4, 0, 0, 1)",
                params![meta.object_id, next_idx, next_ic_id, cmeta.column_id],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
            next_ic_id += 1;
        }
    }
    Ok(())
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
    let meta =
        find_table(conn, schema, tbl)?.ok_or_else(|| SqlError::invalid_object(&table.display()))?;

    let dup: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM __view_sys_stats WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![meta.object_id, name],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if dup > 0 {
        return Err(SqlError::object_already_exists(name));
    }

    let filter_def = if let Some(w) = where_clause {
        let col_scope: Vec<ScopeColumn> = meta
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
    targets: &[(ObjectName, String)],
) -> Result<(), SqlError> {
    for (table, stat_name) in targets {
        let schema = table.schema_name().unwrap_or("dbo");
        let tbl = table.table_name();
        let meta = find_table(conn, schema, tbl)?
            .ok_or_else(|| SqlError::invalid_object(&table.display()))?;
        let deleted = conn
            .execute(
                "DELETE FROM __sys_user_stats WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![meta.object_id, stat_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if deleted == 0 {
            return Err(SqlError::new(
                3701,
                11,
                5,
                format!(
                    "Cannot drop the statistics '{}.{}', because it does not exist or you do not have permission.",
                    table.display(),
                    stat_name
                ),
            ));
        }
    }
    Ok(())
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
            return execute_drop_index_on_meta(conn, &meta, name, true);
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
            "Cannot drop the index '{name}', because it does not exist or you do not have permission."
        ),
    ))
}

pub fn execute_drop_index_on_meta(
    conn: &Connection,
    meta: &TableMeta,
    name: &str,
    record_catalog: bool,
) -> Result<(), SqlError> {
    let idx_phys = format!("{}__{}", meta.physical_name, name.to_ascii_lowercase());
    let idx_drop = match meta.physical_name.split_once('.') {
        Some((schema_alias, _)) => {
            format!("{}.{}", sqlite_ident(schema_alias), sqlite_ident(&idx_phys))
        }
        None => sqlite_ident(&idx_phys),
    };
    conn.execute_batch(&format!("DROP INDEX IF EXISTS {idx_drop}"))
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if !record_catalog {
        return Ok(());
    }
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
    Ok(())
}

fn split_top_level_csv(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = body.as_bytes();
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_bracket = false;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 1;
                } else {
                    in_single = false;
                }
            }
        } else if in_double {
            if b == b'"' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                    i += 1;
                } else {
                    in_double = false;
                }
            }
        } else if in_bracket {
            if b == b']' {
                in_bracket = false;
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'[' => in_bracket = true,
                b'(' => depth += 1,
                b')' => depth = (depth - 1).max(0),
                b',' if depth == 0 => {
                    let piece = body[start..i].trim();
                    if !piece.is_empty() {
                        out.push(piece.to_string());
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    let tail = body[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

fn is_table_constraint_clause(clause: &str) -> bool {
    let up = clause.trim_start().to_ascii_uppercase();
    up.starts_with("CONSTRAINT ")
        || up.starts_with("PRIMARY KEY")
        || up.starts_with("UNIQUE")
        || up.starts_with("FOREIGN KEY")
        || up.starts_with("CHECK")
}

fn leading_unquoted_ident(clause: &str) -> Option<String> {
    let t = clause.trim_start();
    if let Some(rest) = t.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    out.push('"');
                } else {
                    return Some(out);
                }
            } else {
                out.push(c);
            }
        }
        None
    } else if let Some(rest) = t.strip_prefix('[') {
        rest.split(']').next().map(ToString::to_string)
    } else {
        t.split_whitespace().next().map(ToString::to_string)
    }
}

fn clause_references_quoted_col(clause: &str, col_name: &str) -> bool {
    let quoted_lower = format!("\"{}\"", col_name.replace('"', "\"\"").to_ascii_lowercase());
    clause.to_ascii_lowercase().contains(&quoted_lower)
}

fn clause_defines_or_constrains_col(clause: &str, col_name: &str) -> bool {
    if is_table_constraint_clause(clause) {
        return clause_references_quoted_col(clause, col_name);
    }
    leading_unquoted_ident(clause).is_some_and(|id| id.eq_ignore_ascii_case(col_name))
}

fn clause_matches_dropped_constraint(clause: &str, cname: &str, fk_cols: &[String]) -> bool {
    let up = clause.trim_start().to_ascii_uppercase();
    let cname_prefix = format!(
        "CONSTRAINT \"{}\"",
        cname.replace('"', "\"\"").to_ascii_uppercase()
    );
    if up.starts_with(&cname_prefix) {
        return true;
    }
    if !fk_cols.is_empty()
        && let Some(fk_pos) = up.find("FOREIGN KEY")
    {
        let after_fk = &clause.trim_start()[fk_pos + "FOREIGN KEY".len()..];
        let trimmed = after_fk.trim_start();
        if let Some(rest) = trimmed.strip_prefix('(')
            && let Some(end) = rest.find(')')
        {
            let cols: Vec<String> = rest[..end]
                .split(',')
                .map(|c| c.trim().trim_matches(['"', '[', ']']).to_string())
                .filter(|c| !c.is_empty())
                .collect();
            if cols.len() == fk_cols.len()
                && cols
                    .iter()
                    .zip(fk_cols.iter())
                    .all(|(a, b)| a.eq_ignore_ascii_case(b))
            {
                return true;
            }
        }
    }
    false
}

fn rebuild_sqlite_table_dropping_constraint(
    conn: &Connection,
    phys: &str,
    cname: &str,
    fk_cols: &[String],
) -> Result<bool, SqlError> {
    let cname_own = cname.to_string();
    let fk_cols_own = fk_cols.to_vec();
    rebuild_sqlite_table(conn, phys, None, move |clause| {
        !clause_matches_dropped_constraint(clause, &cname_own, &fk_cols_own)
    })
}

fn rebuild_sqlite_table(
    conn: &Connection,
    phys: &str,
    drop_col: Option<&str>,
    keep_clause: impl Fn(&str) -> bool,
) -> Result<bool, SqlError> {
    let (db_prefix, bare_phys) = match phys.split_once('.') {
        Some((s, b)) => (s, b),
        None => ("main", phys),
    };
    let db_master = format!("{}.sqlite_master", sqlite_ident(db_prefix));
    let create_sql_opt: Option<String> = conn
        .query_row(
            &format!("SELECT sql FROM {db_master} WHERE type = 'table' AND LOWER(name) = LOWER(?1)"),
            params![bare_phys],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    let Some(create_sql) = create_sql_opt else {
        return Ok(false);
    };
    let Some(open_p) = create_sql.find('(') else {
        return Ok(false);
    };
    let Some(close_p) = create_sql.rfind(')') else {
        return Ok(false);
    };
    let clauses = split_top_level_csv(&create_sql[open_p + 1..close_p]);
    let kept: Vec<String> = clauses
        .iter()
        .filter(|c| keep_clause(c))
        .cloned()
        .collect();
    if kept.len() == clauses.len() || kept.is_empty() {
        return Ok(false);
    }

    let mut saved_indexes = Vec::new();
    if let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT sql FROM {db_master} WHERE type = 'index' AND LOWER(tbl_name) = LOWER(?1) AND sql IS NOT NULL"
    )) && let Ok(rows) = stmt.query_map(params![bare_phys], |r| r.get::<_, String>(0))
    {
        for s in rows.flatten() {
            if drop_col.is_some_and(|dc| clause_references_quoted_col(&s, dc)) {
                continue;
            }
            saved_indexes.push(s);
        }
    }

    let mut saved_triggers = Vec::new();
    if let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT sql FROM {db_master} WHERE type = 'trigger' AND LOWER(tbl_name) = LOWER(?1) AND sql IS NOT NULL"
    )) && let Ok(rows) = stmt.query_map(params![bare_phys], |r| r.get::<_, String>(0))
    {
        for s in rows.flatten() {
            saved_triggers.push(s);
        }
    }

    let mut copy_cols = Vec::new();
    if let Ok(mut stmt) = conn.prepare(&format!(
        "PRAGMA {}.table_xinfo({})",
        sqlite_ident(db_prefix),
        sqlite_ident(bare_phys)
    )) && let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(5)?)))
    {
        for (col_name, hidden) in rows.flatten() {
            if hidden != 0 {
                continue;
            }
            if drop_col.is_some_and(|dc| dc.eq_ignore_ascii_case(&col_name)) {
                continue;
            }
            copy_cols.push(col_name);
        }
    }

    let tmp_bare = format!("{bare_phys}__pockettsql_rebuild");
    let tmp_phys = if phys.contains('.') {
        format!("{db_prefix}.{tmp_bare}")
    } else {
        tmp_bare.clone()
    };
    let tmp_ref = sqlite_ident(&tmp_phys);
    let orig_ref = sqlite_ident(phys);

    let _ = conn.execute_batch("PRAGMA defer_foreign_keys = ON; PRAGMA legacy_alter_table = ON;");
    let res = (|| -> Result<(), SqlError> {
        conn.execute_batch(&format!("DROP TABLE IF EXISTS {tmp_ref}"))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        conn.execute_batch(&format!("CREATE TABLE {tmp_ref} ({})", kept.join(", ")))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if !copy_cols.is_empty() {
            let cols_sql: Vec<String> = copy_cols.iter().map(|c| sqlite_ident(c)).collect();
            let col_list = cols_sql.join(", ");
            conn.execute_batch(&format!(
                "INSERT INTO {tmp_ref} ({col_list}) SELECT {col_list} FROM {orig_ref}"
            ))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        conn.execute_batch(&format!("DROP TABLE {orig_ref}"))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        conn.execute_batch(&format!(
            "ALTER TABLE {tmp_ref} RENAME TO {}",
            sqlite_ident(bare_phys)
        ))
        .map_err(|e| SqlError::internal(e.to_string()))?;
        for idx_sql in saved_indexes {
            conn.execute_batch(&idx_sql)
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        for trig_sql in saved_triggers {
            conn.execute_batch(&trig_sql)
                .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        Ok(())
    })();
    let _ = conn.execute_batch("PRAGMA legacy_alter_table = OFF;");
    res?;
    Ok(true)
}

/// Validate existing non-null column values before changing a column's type in `ALTER TABLE ... ALTER COLUMN`.
fn validate_alter_column_existing_rows(
    conn: &Connection,
    physical_table: &str,
    col_name: &str,
    target_ty: &SqlType,
) -> Result<(), SqlError> {
    let range: Option<(i64, i64, &'static str)> = match target_ty {
        SqlType::TinyInt => Some((0, 255, "tinyint")),
        SqlType::SmallInt => Some((i16::MIN as i64, i16::MAX as i64, "smallint")),
        SqlType::Int => Some((i32::MIN as i64, i32::MAX as i64, "int")),
        _ => None,
    };
    let is_dt_check = matches!(target_ty, SqlType::DateTime | SqlType::SmallDateTime);
    if range.is_none() && !is_dt_check {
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
        if let Some((lo, hi, tname)) = range {
            let num_opt: Option<i128> = match v {
                rusqlite::types::ValueRef::Integer(i) => Some(i as i128),
                rusqlite::types::ValueRef::Real(f) => {
                    if f.is_finite() {
                        Some(f.trunc() as i128)
                    } else {
                        None
                    }
                }
                rusqlite::types::ValueRef::Text(b) => {
                    let s = std::str::from_utf8(b).unwrap_or("").trim();
                    s.parse::<i128>().ok().or_else(|| {
                        s.parse::<f64>()
                            .ok()
                            .filter(|f| f.is_finite())
                            .map(|f| f.trunc() as i128)
                    })
                }
                _ => None,
            };
            if let Some(n) = num_opt
                && (n < lo as i128 || n > hi as i128)
            {
                return Err(SqlError::new(
                    220,
                    16,
                    1,
                    format!("Arithmetic overflow error for data type {tname}."),
                ));
            }
        } else if is_dt_check
            && let rusqlite::types::ValueRef::Text(b) = v
        {
            let s = std::str::from_utf8(b).unwrap_or("").trim();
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
