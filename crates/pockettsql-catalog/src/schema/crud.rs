use super::*;

/// Id, name, creation date, compatibility level and collation of a database.
pub type DatabaseRow = (i64, String, String, i32, String);

const DATABASE_COLLATION: &str = "__sys_database_collation";

/// The collation that a database file carries. The row in master has the same
/// value; a restored file brings its own.
pub fn stored_database_collation(conn: &Connection) -> Result<&'static str, SqlError> {
    let known: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)", [DATABASE_COLLATION], |r| r.get(0))
        .map_err(storage_error)?;
    if !known {
        return Ok(pockettsql_types::DEFAULT_COLLATION);
    }
    let name: String = conn.query_row(&format!("SELECT name FROM {DATABASE_COLLATION}"), [], |r| r.get(0)).map_err(storage_error)?;
    Ok(pockettsql_types::canonical_collation_name(&name).unwrap_or(pockettsql_types::DEFAULT_COLLATION))
}

pub fn store_database_collation(conn: &Connection, name: &str) -> Result<(), SqlError> {
    if name == stored_database_collation(conn)? {
        return Ok(());
    }
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {DATABASE_COLLATION} (id INTEGER PRIMARY KEY CHECK (id = 1), name TEXT NOT NULL)"
    )).map_err(storage_error)?;
    conn.execute(&format!("INSERT OR REPLACE INTO {DATABASE_COLLATION} VALUES (1, ?1)"), [name]).map_err(storage_error)?;
    Ok(())
}

pub fn sync_databases_cache(
    conn: &Connection,
    dbs: &[DatabaseRow],
) -> Result<(), SqlError> {
    if let Ok(mut stmt) = conn.prepare(
        "SELECT database_id, name, create_date, compatibility_level, collation_name FROM __sys_databases_cache ORDER BY database_id",
    ) && let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i32>(3)?,
            r.get::<_, String>(4)?,
        ))
    }) {
        let mut cur = Vec::with_capacity(dbs.len());
        let mut ok = true;
        for row in rows {
            match row {
                Ok(r) => cur.push(r),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut want = dbs.to_vec();
            cur.sort();
            want.sort();
            if cur == want {
                return Ok(());
            }
        }
    }

    let refresh = |conn: &Connection| {
        conn.execute("DELETE FROM __sys_databases_cache", [])
            .map_err(storage_error)?;
        for (id, name, created, compat, collation) in dbs {
            conn.execute(
                "INSERT INTO __sys_databases_cache (database_id, name, create_date, compatibility_level, collation_name) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, name, created, compat, collation],
            )
            .map_err(storage_error)?;
        }
        Ok(())
    };
    if conn.is_autocommit() {
        catalog_transaction(conn, refresh)
    } else {
        refresh(conn)
    }
}

pub fn sync_server_principals_cache(
    conn: &Connection,
    rows: &[(i64, String, i64, String, String)],
) -> Result<(), SqlError> {
    if let Ok(mut stmt) = conn.prepare(
        "SELECT principal_id, name, is_disabled, default_database_name, COALESCE(create_date, '') FROM __sys_server_principals_cache ORDER BY principal_id",
    ) && let Ok(existing) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
        ))
    }) {
        let mut cur = Vec::with_capacity(rows.len());
        let mut ok = true;
        for row in existing {
            match row {
                Ok(r) => cur.push(r),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut want = rows.to_vec();
            cur.sort();
            want.sort();
            if cur == want {
                return Ok(());
            }
        }
    }

    let refresh = |conn: &Connection| -> Result<(), SqlError> {
        conn.execute("DELETE FROM __sys_server_principals_cache", [])
            .map_err(storage_error)?;
        for (pid, name, is_disabled, default_db, create_date) in rows {
            conn.execute(
                "INSERT INTO __sys_server_principals_cache (principal_id, name, type, type_desc, is_disabled, create_date, modify_date, default_database_name, default_language_name, is_fixed_role) VALUES (?1, ?2, 'S', 'SQL_LOGIN', ?3, ?4, ?4, ?5, 'us_english', 0)",
                params![pid, name, is_disabled, create_date, default_db],
            )
            .map_err(storage_error)?;
        }
        Ok(())
    };
    if conn.is_autocommit() {
        catalog_transaction(conn, refresh)
    } else {
        refresh(conn)
    }
}

pub fn sync_messages_cache(
    conn: &Connection,
    msgs: &[(i32, i32, i32, bool, String)],
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_messages_cache", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for (id, lang, sev, is_log, txt) in msgs {
        conn.execute(
            "INSERT INTO __sys_messages_cache (message_id, language_id, severity, is_event_logged, text) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, lang, sev, i32::from(*is_log), txt],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

/// Row tuple for `sys.configurations` (`configuration_id`, `name`, `value`,
/// `minimum`, `maximum`, `value_in_use`, `description`, `is_dynamic`, `is_advanced`).
pub type ConfigurationRow = (i32, String, i32, i32, i32, i32, String, bool, bool);

pub fn sync_configs_cache(
    conn: &Connection,
    cfgs: &[ConfigurationRow],
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_configs_cache", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for (id, name, val, mn, mx, vu, desc, dyn_f, adv_f) in cfgs {
        conn.execute(
            "INSERT INTO __sys_configs_cache (configuration_id, name, value, minimum, maximum, value_in_use, description, is_dynamic, is_advanced) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![id, name, val, mn, mx, vu, desc, i32::from(*dyn_f), i32::from(*adv_f)],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn sync_syslogins_cache(
    conn: &Connection,
    logins: &[(i32, String, String, String, Vec<u8>)],
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_syslogins_cache", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for (id, name, ddb, cd, sid) in logins {
        conn.execute(
            "INSERT INTO __sys_syslogins_cache (principal_id, name, dbname, create_date, sid) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, name, ddb, cd, sid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn sync_server_role_members_cache(
    conn: &Connection,
    members: &[(i32, i32, String, String)],
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_server_role_members_cache", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for (rid, mid, _, _) in members {
        conn.execute(
            "INSERT OR IGNORE INTO __sys_server_role_members_cache (role_principal_id, member_principal_id) VALUES (?1, ?2)",
            params![rid, mid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn sync_dm_hadr_replica_states_cache(
    conn: &Connection,
    db_ids: &[i64],
    is_primary: bool,
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_dm_hadr_replica_states_cache", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for db_id in db_ids {
        conn.execute(
            "INSERT INTO __sys_dm_hadr_replica_states_cache (database_id, is_local, synchronization_state, synchronization_state_desc, synchronization_health, synchronization_health_desc, is_primary_replica) VALUES (?1, 1, 2, 'SYNCHRONIZED', 2, 'HEALTHY', ?2)",
            params![db_id, i32::from(is_primary)],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub type ServerCacheRow = (i64, String, String, String, String, Option<String>, bool);

pub fn sync_servers_cache(conn: &Connection, servers: &[ServerCacheRow]) -> Result<(), SqlError> {
    if let Ok(mut stmt) = conn.prepare(
        "SELECT server_id, name, product, provider, data_source, catalog, is_linked FROM __sys_servers_cache ORDER BY server_id",
    ) && let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, Option<String>>(5)?,
            r.get::<_, i64>(6)? != 0,
        ))
    }) {
        let mut cur = Vec::with_capacity(servers.len());
        let mut ok = true;
        for row in rows {
            match row {
                Ok(r) => cur.push(r),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut want = servers.to_vec();
            cur.sort();
            want.sort();
            if cur == want {
                return Ok(());
            }
        }
    }

    catalog_transaction(conn, |conn| {
        conn.execute("DELETE FROM __sys_servers_cache", [])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        for (id, name, product, provider, data_source, catalog, is_linked) in servers {
            conn.execute(
                "INSERT INTO __sys_servers_cache (server_id, name, product, provider, data_source, catalog, is_linked, is_data_access_enabled) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)",
                params![id, name, product, provider, data_source, catalog, if *is_linked { 1i64 } else { 0i64 }],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        Ok(())
    })
}

pub fn sync_linked_logins_cache(
    conn: &Connection,
    rows: &[(i64, i64, bool, Option<String>)],
) -> Result<(), SqlError> {
    if let Ok(mut stmt) = conn.prepare(
        "SELECT server_id, local_principal_id, uses_self_credential, remote_name FROM __sys_linked_logins_cache ORDER BY server_id, local_principal_id",
    ) && let Ok(existing) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)? != 0,
            r.get::<_, Option<String>>(3)?,
        ))
    }) {
        let mut cur = Vec::with_capacity(rows.len());
        let mut ok = true;
        for row in existing {
            match row {
                Ok(r) => cur.push(r),
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            let mut want = rows.to_vec();
            cur.sort();
            want.sort();
            if cur == want {
                return Ok(());
            }
        }
    }

    catalog_transaction(conn, |conn| {
        conn.execute("DELETE FROM __sys_linked_logins_cache", [])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        for (server_id, local_pid, uses_self, rmt_name) in rows {
            conn.execute(
                "INSERT INTO __sys_linked_logins_cache (server_id, local_principal_id, uses_self_credential, remote_name, modify_date) VALUES (?1, ?2, ?3, ?4, datetime('now'))",
                params![server_id, local_pid, if *uses_self { 1i64 } else { 0i64 }, rmt_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        }
        Ok(())
    })
}

pub fn ensure_schema(conn: &Connection, schema_name: &str) -> Result<i64, SqlError> {
    if let Some(id) = conn
        .query_row(
            "SELECT schema_id FROM __sys_schemas WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![schema_name],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?
    {
        return Ok(id);
    }
    let next_id: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(schema_id), 4) + 1 FROM __sys_schemas",
            [],
            |r| r.get(0),
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "INSERT INTO __sys_schemas (schema_id, name) VALUES (?1, ?2)",
        params![next_id, schema_name],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(next_id)
}

// Catalog statements are static on the local path. Only the SQLite database
// identifier changes for attached databases. Always qualify to avoid temp shadowing.
fn catalog_sql(alias: &str, sql: &'static str) -> std::borrow::Cow<'static, str> {
    if alias == "main" {
        std::borrow::Cow::Borrowed(sql)
    } else {
        std::borrow::Cow::Owned(sql.replace("main.", &format!("{}.", pockettsql_types::sqlite_ident(alias))))
    }
}

pub fn find_table(
    conn: &Connection,
    schema_name: &str,
    table_name: &str,
) -> Result<Option<TableMeta>, SqlError> {
    find_table_in_catalog(conn, "main", schema_name, table_name)
}

pub fn find_table_in_catalog(
    conn: &Connection,
    alias: &str,
    schema_name: &str,
    table_name: &str,
) -> Result<Option<TableMeta>, SqlError> {
    let row: Option<(i64, i64, String, String, String, String)> = {
        let mut stmt = conn
            .prepare_cached(&catalog_sql(alias,
                r#"
            SELECT t.object_id, t.schema_id, s.name, t.name, t.physical_name, COALESCE(t.filegroup, 'PRIMARY')
            FROM main.__sys_tables t
            JOIN main.__sys_schemas s ON s.schema_id = t.schema_id
            WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
              AND t.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
            "#,
            ))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        stmt.query_row(params![schema_name, table_name], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?
    };

    let row = row.filter(|(_, _, _, stored, ..)| pockettsql_types::collation::database_accepts(stored, table_name));
    let Some((object_id, schema_id, schema_name, table_name, physical_name, filegroup)) = row else {
        return Ok(None);
    };

    let columns = load_catalog_columns(conn, alias, object_id)?;
    // A key that was added later does not hand the counter over to SQLite.
    let counts_identity = columns.iter().any(|c| c.is_identity) && conn
        .prepare_cached(&catalog_sql(alias, "SELECT EXISTS(SELECT 1 FROM main.__sys_identity_state WHERE object_id=?1)"))
        .and_then(|mut stmt| stmt.query_row([object_id], |r| r.get(0)))
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let versioning = conn
        .prepare_cached(&catalog_sql(alias, "SELECT object_id=?1 FROM main.__sys_temporal_tables
            WHERE (object_id=?1 OR history_object_id=?1) AND enabled=1"))
        .and_then(|mut stmt| stmt.query_row([object_id], |r| r.get::<_, bool>(0)).optional())
        .map_err(|e| SqlError::internal(e.to_string()))?
        .map_or(Versioning::Off, |current| if current { Versioning::Current } else { Versioning::History });
    Ok(Some(TableMeta {
        object_id,
        schema_id,
        schema_name,
        table_name,
        physical_name,
        filegroup,
        columns,
        counts_identity,
        versioning,
    }))
}

pub fn load_columns(conn: &Connection, object_id: i64) -> Result<Vec<ColumnCatalogMeta>, SqlError> {
    load_catalog_columns(conn, "main", object_id)
}

fn load_catalog_columns(conn: &Connection, alias: &str, object_id: i64) -> Result<Vec<ColumnCatalogMeta>, SqlError> {
    let mut stmt = conn
        .prepare_cached(&catalog_sql(alias,
            r#"
            SELECT column_id, name, type_spec, is_nullable, is_identity,
                   identity_seed, identity_increment, is_primary_key,
                   is_computed, default_expr, collation_name, masking_function,
                   generated_always_type, is_hidden, is_rowguidcol, user_type_id
            FROM main.__sys_columns
            WHERE object_id = ?1
            ORDER BY column_id ASC
            "#,
        ))
        .map_err(|e| SqlError::internal(e.to_string()))?;

    let rows = stmt
        .query_map(params![object_id], |r| {
            let type_spec: String = r.get(2)?;
            let sql_type = SqlType::deserialize_spec(&type_spec).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text,
                    format!("Invalid column type in catalog: {type_spec}").into())
            })?;
            Ok(ColumnCatalogMeta {
                column_id: r.get(0)?,
                name: r.get(1)?,
                sql_type,
                nullable: r.get::<_, i64>(3)? != 0,
                is_identity: r.get::<_, i64>(4)? != 0,
                identity_seed: r.get(5)?,
                identity_increment: r.get(6)?,
                is_primary_key: r.get::<_, i64>(7)? != 0,
                is_computed: r.get::<_, i64>(8)? != 0,
                default_expr: r.get(9)?,
                collation_name: r.get(10)?,
                masking_function: r.get(11)?,
                period: match r.get::<_, i64>(12)? {
                    1 => Some(PeriodEnd::RowStart),
                    2 => Some(PeriodEnd::RowEnd),
                    _ => None,
                },
                hidden: r.get(13)?,
                rowguid: r.get(14)?,
                user_type: r.get(15)?,
            })
        })
        .map_err(|e| SqlError::internal(e.to_string()))?;

    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| SqlError::internal(e.to_string()))?);
    }
    Ok(out)
}

/// Never remove a referenced key. An unresolved legacy binding cannot safely
/// distinguish duplicate candidate indexes, so protect all unique keys there.
pub fn require_unreferenced_key(
    conn: &Connection,
    object_id: i64,
    index_name: &str,
) -> Result<(), SqlError> {
    let dependent: Option<(String, String)> = conn.query_row(
        "SELECT f.name, COALESCE(t.name,'') FROM __sys_indexes i JOIN __sys_fks f
         ON f.referenced_object_id=i.object_id
         AND (f.key_index_id=i.index_id OR f.key_index_id IS NULL)
         LEFT JOIN __sys_tables t ON t.object_id=f.parent_object_id
         WHERE i.object_id=?1 AND i.name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS
           AND i.is_unique=1 ORDER BY f.object_id LIMIT 1",
        params![object_id, index_name], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional().map_err(|e| SqlError::internal(e.to_string()))?;
    if let Some((fk, table)) = dependent {
        return Err(SqlError::new(3725, 16, 0, format!(
            "The constraint '{index_name}' is being referenced by table '{table}', foreign key constraint '{fk}'."
        )));
    }
    Ok(())
}

pub fn load_table_indexes(conn: &Connection, object_id: i64) -> Result<Vec<IndexMeta>, SqlError> {
    let mut stmt = conn
        .prepare_cached(
            r#"
            SELECT index_id, name, is_unique, is_primary_key, columns_json
            FROM __sys_indexes
            WHERE object_id = ?1
            ORDER BY index_id ASC
            "#,
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;

    let rows = stmt
        .query_map(params![object_id], |r| {
            let cols_raw: String = r.get(4)?;
            let trimmed = cols_raw.trim();
            let cols: Vec<String> = if trimmed.starts_with('[') {
                serde_json::from_str(trimmed).unwrap_or_default()
            } else {
                trimmed
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            };
            Ok(IndexMeta {
                object_id,
                index_id: r.get(0)?,
                name: r.get(1)?,
                is_unique: r.get::<_, i64>(2)? != 0,
                is_primary_key: r.get::<_, i64>(3)? != 0,
                columns: cols,
            })
        })
        .map_err(|e| SqlError::internal(e.to_string()))?;

    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| SqlError::internal(e.to_string()))?);
    }
    Ok(out)
}

pub fn upsert_module(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    object_type: &str,
    definition: &str,
    or_alter: bool,
) -> Result<i64, SqlError> {
    let definition = pockettsql_parser::definition::created_definition(definition);
    let schema_id = ensure_schema(conn, schema_name)?;
    let existing: Option<(i64, String)> = conn
        .query_row(
            "SELECT object_id, object_type FROM __sys_modules WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![schema_id, name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;

    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    if let Some((oid, existing_ty)) = existing {
        if or_alter && existing_ty != object_type {
            return Err(SqlError::new(2010, 16, 1, format!(
                "Cannot perform alter on '{schema_name}.{name}' because it is an incompatible object type.")));
        }
        if !or_alter {
            return Err(SqlError::object_already_exists(&format!("{schema_name}.{name}")));
        }
        conn.execute(
            "UPDATE __sys_modules SET definition = ?1, modify_date = ?2 WHERE object_id = ?3",
            params![definition, now, oid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        return Ok(oid);
    }

    // Check table collision
    if find_table(conn, schema_name, name)?.is_some() {
        return Err(SqlError::object_already_exists(&format!("{schema_name}.{name}")));
    }

    conn.execute(
        "INSERT INTO __sys_modules (schema_id, name, object_type, definition, create_date, modify_date) VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![schema_id, name, object_type, definition, now],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(conn.last_insert_rowid())
}

pub fn find_module(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    expected_type: Option<&str>,
) -> Result<Option<ModuleMeta>, SqlError> {
    find_module_in_catalog(conn, "main", schema_name, name, expected_type)
}

pub fn find_module_in_catalog(
    conn: &Connection,
    alias: &str,
    schema_name: &str,
    name: &str,
    expected_type: Option<&str>,
) -> Result<Option<ModuleMeta>, SqlError> {
    let row: Option<(i64, i64, String, String, String, String)> = {
        let mut stmt = conn
            .prepare_cached(&catalog_sql(alias,
                r#"
            SELECT m.object_id, m.schema_id, s.name, m.name, m.object_type, m.definition
            FROM main.__sys_modules m
            JOIN main.__sys_schemas s ON s.schema_id = m.schema_id
            WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
              AND m.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
            "#,
            ))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        stmt.query_row(params![schema_name, name], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?
    };

    let Some((object_id, schema_id, sname, mname, object_type, definition)) = row else {
        return Ok(None);
    };
    if let Some(exp) = expected_type
        && !object_type.eq_ignore_ascii_case(exp)
    {
        return Ok(None);
    }
    Ok(Some(ModuleMeta {
        object_id,
        schema_id,
        schema_name: sname,
        name: mname,
        object_type,
        definition,
    }))
}

/// Keep the columns that a view or a table function has when it is created or refreshed. A later
/// change of its tables does not change them.
pub fn save_module_columns(conn: &Connection, object_id: i64, columns: &[pockettsql_types::ColumnMeta]) -> Result<(), SqlError> {
    let failed = |e: rusqlite::Error| SqlError::internal(e.to_string());
    conn.execute("DELETE FROM __sys_columns WHERE object_id = ?1", params![object_id]).map_err(failed)?;
    let mut insert = conn.prepare_cached(
        "INSERT INTO __sys_columns (object_id, column_id, name, type_spec, system_type_id, max_length, precision, scale,
                                    is_nullable, is_identity, collation_name, user_type_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)").map_err(failed)?;
    for (at, column) in (1i64..).zip(columns) {
        let ty = &column.sql_type;
        let (precision, scale) = ty.catalog_precision_scale();
        insert.execute(params![
            object_id, at, column.name, ty.serialize_spec(), i64::from(ty.system_type_id()), i64::from(ty.max_length_bytes()),
            precision, scale, column.nullable, column.is_identity,
            ty.is_string().then_some("SQL_Latin1_General_CP1_CI_AS"), column.user_type.or(user_type(conn, ty)?),
        ]).map_err(failed)?;
    }
    Ok(())
}

pub fn drop_module(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    expected_type: &str,
    if_exists: bool,
) -> Result<(), SqlError> {
    if let Some(m) = find_module(conn, schema_name, name, Some(expected_type))? {
        for sql in ["DELETE FROM __sys_modules WHERE object_id = ?1", "DELETE FROM __sys_columns WHERE object_id = ?1",
            "DELETE FROM __sys_module_dependencies WHERE object_id = ?1", "DELETE FROM __sys_indexes WHERE object_id = ?1",
            "DELETE FROM __sys_index_columns WHERE object_id = ?1"] {
            conn.execute(sql, params![m.object_id]).map_err(|e| SqlError::internal(e.to_string()))?;
        }
        return Ok(());
    }
    if if_exists {
        return Ok(());
    }
    let kind_word = match expected_type {
        "P" => "procedure",
        "FN" | "IF" | "TF" => "function",
        "V" => "view",
        "TR" => "trigger",
        _ => "object",
    };
    let display = if schema_name.eq_ignore_ascii_case("dbo") {
        name.to_string()
    } else {
        format!("{schema_name}.{name}")
    };
    Err(SqlError::new(
        3701,
        11,
        5,
        format!("Cannot drop the {kind_word} '{display}', because it does not exist or you do not have permission."),
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_trigger(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    parent_object_id: i64,
    on_insert: bool,
    on_update: bool,
    on_delete: bool,
    is_instead_of: bool,
    definition: &str,
    or_alter: bool,
) -> Result<i64, SqlError> {
    upsert_trigger_with_scope(
        conn,
        schema_name,
        name,
        parent_object_id,
        1,
        &[],
        on_insert,
        on_update,
        on_delete,
        is_instead_of,
        definition,
        or_alter,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_trigger_with_scope(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    parent_object_id: i64,
    parent_class: i32,
    ddl_events: &[String],
    on_insert: bool,
    on_update: bool,
    on_delete: bool,
    is_instead_of: bool,
    definition: &str,
    or_alter: bool,
) -> Result<i64, SqlError> {
    let oid = upsert_module(conn, schema_name, name, "TR", definition, or_alter)?;
    let ddl_joined = ddl_events.join(",");
    conn.execute(
        r#"
        INSERT INTO __sys_triggers (object_id, parent_object_id, on_insert, on_update, on_delete, is_instead_of, is_disabled, parent_class, ddl_events)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8)
        ON CONFLICT(object_id) DO UPDATE SET
            parent_object_id = excluded.parent_object_id,
            on_insert = excluded.on_insert,
            on_update = excluded.on_update,
            on_delete = excluded.on_delete,
            is_instead_of = excluded.is_instead_of,
            parent_class = excluded.parent_class,
            ddl_events = excluded.ddl_events
        "#,
        params![
            oid,
            parent_object_id,
            if on_insert { 1 } else { 0 },
            if on_update { 1 } else { 0 },
            if on_delete { 1 } else { 0 },
            if is_instead_of { 1 } else { 0 },
            parent_class,
            ddl_joined,
        ],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(oid)
}

pub fn set_trigger_disabled(
    conn: &Connection,
    schema_name: &str,
    name: Option<&str>,
    parent_object_id: Option<i64>,
    parent_class: i32,
    disabled: bool,
) -> Result<usize, SqlError> {
    let val = if disabled { 1i32 } else { 0i32 };
    if let Some(trig_name) = name {
        let changed = conn
            .execute(
                r#"
                UPDATE __sys_triggers
                SET is_disabled = ?1
                WHERE parent_class = ?2
                  AND (?3 IS NULL OR parent_object_id = ?3)
                  AND object_id IN (
                      SELECT m.object_id FROM __sys_modules m
                      JOIN __sys_schemas s ON s.schema_id = m.schema_id
                      WHERE m.object_type = 'TR'
                        AND s.name = ?4 COLLATE SQL_Latin1_General_CP1_CI_AS
                        AND m.name = ?5 COLLATE SQL_Latin1_General_CP1_CI_AS
                  )
                "#,
                params![val, parent_class, parent_object_id, schema_name, trig_name],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        return Ok(changed);
    }
    let changed = conn
        .execute(
            r#"
            UPDATE __sys_triggers
            SET is_disabled = ?1
            WHERE parent_class = ?2
              AND (?3 IS NULL OR parent_object_id = ?3)
            "#,
            params![val, parent_class, parent_object_id],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(changed)
}

pub fn drop_trigger(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    if_exists: bool,
) -> Result<(), SqlError> {
    if let Some(m) = find_module(conn, schema_name, name, Some("TR"))? {
        conn.execute("DELETE FROM __sys_triggers WHERE object_id = ?1", params![m.object_id])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        conn.execute("DELETE FROM __sys_modules WHERE object_id = ?1", params![m.object_id])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        return Ok(());
    }
    if if_exists {
        return Ok(());
    }
    Err(SqlError::invalid_object(&format!("{schema_name}.{name}")))
}

fn map_trigger_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TriggerMeta> {
    let ddl_raw: String = r.get(11)?;
    let ddl_events = ddl_raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    Ok(TriggerMeta {
        object_id: r.get(0)?,
        schema_name: r.get(1)?,
        name: r.get(2)?,
        parent_object_id: r.get(3)?,
        on_insert: r.get::<_, i64>(4)? != 0,
        on_update: r.get::<_, i64>(5)? != 0,
        on_delete: r.get::<_, i64>(6)? != 0,
        is_instead_of: r.get::<_, i64>(7)? != 0,
        definition: r.get(8)?,
        is_disabled: r.get::<_, i64>(9)? != 0,
        parent_class: r.get::<_, i64>(10)? as i32,
        ddl_events,
    })
}

pub fn find_triggers_for_table(
    conn: &Connection,
    parent_object_id: i64,
) -> Result<Vec<TriggerMeta>, SqlError> {
    let mut stmt = conn
        .prepare_cached(
            r#"
            SELECT m.object_id, s.name, m.name, t.parent_object_id,
                   t.on_insert, t.on_update, t.on_delete, t.is_instead_of, m.definition,
                   t.is_disabled, t.parent_class, t.ddl_events
            FROM __sys_triggers t
            JOIN __sys_modules m ON m.object_id = t.object_id
            JOIN __sys_schemas s ON s.schema_id = m.schema_id
            WHERE t.parent_object_id = ?1 AND t.parent_class = 1
            ORDER BY m.object_id ASC
            "#,
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let rows = stmt
        .query_map(params![parent_object_id], map_trigger_row)
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| SqlError::internal(e.to_string()))?);
    }
    Ok(out)
}

pub fn find_ddl_triggers(
    conn: &Connection,
    parent_class: i32,
) -> Result<Vec<TriggerMeta>, SqlError> {
    let mut stmt = conn
        .prepare_cached(
            r#"
            SELECT m.object_id, s.name, m.name, t.parent_object_id,
                   t.on_insert, t.on_update, t.on_delete, t.is_instead_of, m.definition,
                   t.is_disabled, t.parent_class, t.ddl_events
            FROM __sys_triggers t
            JOIN __sys_modules m ON m.object_id = t.object_id
            JOIN __sys_schemas s ON s.schema_id = m.schema_id
            WHERE t.parent_class = ?1 AND t.is_disabled = 0
            ORDER BY m.object_id ASC
            "#,
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let rows = stmt
        .query_map(params![parent_class], map_trigger_row)
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let mut out = Vec::new();
    for item in rows {
        out.push(item.map_err(|e| SqlError::internal(e.to_string()))?);
    }
    Ok(out)
}

pub fn record_check_constraint(
    conn: &Connection,
    parent_object_id: i64,
    parent_column_id: i32,
    name: &str,
    definition: &str,
    tsql: Option<&str>,
) -> Result<(), SqlError> {
    conn.execute(
        "INSERT INTO __sys_check_constraints (parent_object_id, parent_column_id, name, definition, tsql_definition) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![parent_object_id, parent_column_id, name, definition, tsql],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn upsert_module_parameters(
    conn: &Connection,
    object_id: i64,
    params_meta: &[ParamCatalogMeta],
) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_parameters WHERE object_id = ?1", params![object_id])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    for p in params_meta {
        conn.execute(
            r#"
            INSERT INTO __sys_parameters (
                object_id, parameter_id, name, system_type_id, max_length, precision, scale, is_output, is_readonly, has_default_value,
                user_type_id
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            "#,
            params![
                object_id,
                p.parameter_id,
                p.name,
                p.system_type_id,
                p.max_length,
                p.precision as i32,
                p.scale as i32,
                if p.is_output { 1 } else { 0 },
                if p.is_readonly { 1 } else { 0 },
                if p.has_default_value { 1 } else { 0 },
                p.user_type,
            ],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn create_table_type(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    columns_json: &str,
) -> Result<i64, SqlError> {
    let schema_id = ensure_schema(conn, schema_name)?;
    let exists: Option<i64> = conn
        .query_row(
            "SELECT type_table_object_id FROM __sys_table_types WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![schema_id, name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if exists.is_some() {
        return Err(SqlError::new(219, 16, 1, format!(
            "The type '{schema_name}.{name}' already exists, or you do not have permission to create it.")));
    }
    conn.execute(
        "INSERT INTO __sys_table_types (schema_id, name, columns_json) VALUES (?1, ?2, ?3)",
        params![schema_id, name, columns_json],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(conn.last_insert_rowid())
}

pub fn find_table_type(
    conn: &Connection,
    schema_name: &str,
    name: &str,
) -> Result<Option<(i64, String)>, SqlError> {
    conn.query_row(
        r#"
        SELECT tt.type_table_object_id, tt.columns_json
        FROM __sys_table_types tt
        JOIN __sys_schemas s ON s.schema_id = tt.schema_id
        WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
          AND tt.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
        "#,
        params![schema_name, name],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(|e| SqlError::internal(e.to_string()))
}

pub fn drop_table_type(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    if_exists: bool,
) -> Result<(), SqlError> {
    if let Some((oid, _)) = find_table_type(conn, schema_name, name)? {
        conn.execute(
            "DELETE FROM __sys_table_types WHERE type_table_object_id = ?1",
            params![oid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        return Ok(());
    }
    if if_exists {
        return Ok(());
    }
    Err(SqlError::invalid_object(&format!("{schema_name}.{name}")))
}

#[derive(Debug, Clone)]
pub struct AliasTypeMeta {
    pub user_type_id: i64,
    pub schema_id: i64,
    pub schema_name: String,
    pub name: String,
    pub base_type: SqlType,
    pub nullable: bool,
}

pub fn create_alias_type(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    base_type: &SqlType,
    nullable: bool,
) -> Result<i64, SqlError> {
    let (resolved_base, _) = resolve_sql_type_alias(conn, base_type)?;
    let schema_id = ensure_schema(conn, schema_name)?;
    let exists_alias: Option<i64> = conn
        .query_row(
            "SELECT user_type_id FROM __sys_alias_types WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![schema_id, name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let exists_table = find_table_type(conn, schema_name, name)?.is_some();
    if exists_alias.is_some() || exists_table {
        return Err(SqlError::new(219, 16, 1, format!(
            "The type '{schema_name}.{name}' already exists, or you do not have permission to create it.")));
    }
    let sys_id = resolved_base.system_type_id() as i64;
    let max_len = resolved_base.max_length_bytes() as i64;
    let (prec, scale) = resolved_base.precision_and_scale();
    let base_spec = resolved_base.serialize_spec();
    conn.execute(
        "INSERT INTO __sys_alias_types (schema_id, name, system_type_id, base_type, max_length, precision, scale, is_nullable) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![schema_id, name, sys_id, base_spec, max_len, prec, scale, if nullable { 1i64 } else { 0i64 }],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(conn.last_insert_rowid())
}

pub fn find_alias_type(
    conn: &Connection,
    schema_name: &str,
    name: &str,
) -> Result<Option<AliasTypeMeta>, SqlError> {
    let row = conn
        .query_row(
            r#"
            SELECT at.user_type_id, at.schema_id, s.name, at.name, at.base_type, at.is_nullable
            FROM __sys_alias_types at
            JOIN __sys_schemas s ON s.schema_id = at.schema_id
            WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
              AND at.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
            "#,
            params![schema_name, name],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            },
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let Some((user_type_id, schema_id, sname, tname, spec, is_null)) = row else {
        return Ok(None);
    };
    let base_type = SqlType::deserialize_spec(&spec).unwrap_or(SqlType::NVarChar(None));
    Ok(Some(AliasTypeMeta {
        user_type_id,
        schema_id,
        schema_name: sname,
        name: tname,
        base_type,
        nullable: is_null != 0,
    }))
}

pub fn drop_alias_type(
    conn: &Connection,
    schema_name: &str,
    name: &str,
) -> Result<bool, SqlError> {
    if let Some(meta) = find_alias_type(conn, schema_name, name)? {
        conn.execute(
            "DELETE FROM __sys_alias_types WHERE user_type_id = ?1",
            params![meta.user_type_id],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        return Ok(true);
    }
    Ok(false)
}

/// The user_type_id of a type that has another number than its system type.
pub fn user_type(conn: &Connection, ty: &SqlType) -> Result<Option<i32>, SqlError> {
    Ok(match ty {
        SqlType::HierarchyId => Some(128),
        SqlType::Geometry => Some(129),
        SqlType::Geography => Some(130),
        SqlType::UserDefined(name) if is_sysname(name) => Some(SYSNAME),
        SqlType::UserDefined(name) => {
            let (schema, name) = name.split_once('.').unwrap_or(("dbo", name));
            find_alias_type(conn, schema.trim(), name.trim())?.map(|meta| meta.user_type_id as i32)
        }
        _ => None,
    })
}

/// The schema and the name of an alias type or of `sysname`.
pub fn user_type_name(conn: &Connection, id: i32) -> Option<(String, String)> {
    if id == SYSNAME {
        return Some(("sys".into(), "sysname".into()));
    }
    conn.query_row(
        "SELECT s.name, t.name FROM __sys_alias_types t JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE t.user_type_id = ?1",
        [id], |row| Ok((row.get(0)?, row.get(1)?))).ok()
}

/// The user_type_id of `sysname`.
const SYSNAME: i32 = 256;

fn is_sysname(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case("sysname")
}

pub fn resolve_sql_type_alias(
    conn: &Connection,
    ty: &SqlType,
) -> Result<(SqlType, Option<bool>), SqlError> {
    let SqlType::UserDefined(raw_name) = ty else {
        return Ok((ty.clone(), None));
    };
    if is_sysname(raw_name) {
        return Ok((SqlType::NVarChar(Some(128)), None));
    }
    let written = pockettsql_types::without_size(raw_name);
    let (schema, tname) = if let Some((s, t)) = written.split_once('.') {
        (s.trim(), t.trim())
    } else {
        ("dbo", written.trim())
    };
    if let Some(meta) = find_alias_type(conn, schema, tname)? {
        if written.len() < raw_name.len() {
            return Err(SqlError::new(2716, 16, 3, format!(
                "Column, parameter, or variable: Cannot specify a column width on data type {written}.")));
        }
        return Ok((meta.base_type, Some(meta.nullable)));
    }
    Err(SqlError::new(
        2715,
        16,
        6,
        format!("Column, parameter, or variable: Cannot find data type {written}."),
    ))
}

pub fn create_synonym(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    base_object_name: &str,
) -> Result<(), SqlError> {
    let schema_id = ensure_schema(conn, schema_name)?;
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    let exists: Option<i64> = conn
        .query_row(
            "SELECT object_id FROM __sys_synonyms WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![schema_id, name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if exists.is_some() {
        return Err(SqlError::object_already_exists(&format!("{schema_name}.{name}")));
    }
    conn.execute(
        "INSERT INTO __sys_synonyms (schema_id, name, base_object_name, create_date, modify_date) VALUES (?1, ?2, ?3, ?4, ?4)",
        params![schema_id, name, base_object_name, now],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn find_synonym(
    conn: &Connection,
    schema_name: &str,
    name: &str,
) -> Result<Option<String>, SqlError> {
    find_synonym_in_catalog(conn, "main", schema_name, name)
}

pub fn find_synonym_in_catalog(
    conn: &Connection,
    alias: &str,
    schema_name: &str,
    name: &str,
) -> Result<Option<String>, SqlError> {
    let mut stmt = conn
        .prepare_cached(&catalog_sql(alias,
            r#"
        SELECT sy.base_object_name
        FROM main.__sys_synonyms sy
        JOIN main.__sys_schemas s ON s.schema_id = sy.schema_id
        WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
          AND sy.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
        "#,
        ))
        .map_err(|e| SqlError::internal(e.to_string()))?;
    stmt.query_row(params![schema_name, name], |r| r.get(0))
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))
}

pub fn drop_synonym(
    conn: &Connection,
    schema_name: &str,
    name: &str,
    if_exists: bool,
) -> Result<(), SqlError> {
    let schema_id = ensure_schema(conn, schema_name)?;
    let n = conn
        .execute(
            "DELETE FROM __sys_synonyms WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![schema_id, name],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if n == 0 && !if_exists {
        return Err(SqlError::invalid_object(&format!("{schema_name}.{name}")));
    }
    Ok(())
}

pub fn upsert_extended_property(
    conn: &Connection,
    class: i32,
    class_desc: &str,
    major_id: i64,
    minor_id: i64,
    name: &str,
    value: Option<&str>,
) -> Result<(), SqlError> {
    conn.execute(
        r#"
        INSERT INTO __sys_extended_properties (class, class_desc, major_id, minor_id, name, value)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        ON CONFLICT(class, major_id, minor_id, name) DO UPDATE SET
            value = excluded.value,
            class_desc = excluded.class_desc
        "#,
        params![class, class_desc, major_id, minor_id, name, value],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn drop_extended_property(
    conn: &Connection,
    class: i32,
    major_id: i64,
    minor_id: i64,
    name: &str,
) -> Result<(), SqlError> {
    conn.execute(
        "DELETE FROM __sys_extended_properties WHERE class = ?1 AND major_id = ?2 AND minor_id = ?3 AND name = ?4 COLLATE SQL_Latin1_General_CP1_CI_AS",
        params![class, major_id, minor_id, name],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn create_fulltext_catalog(
    conn: &Connection,
    name: &str,
    is_default: bool,
) -> Result<i64, SqlError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT fulltext_catalog_id FROM __sys_fulltext_catalogs WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if exists.is_some() {
        return Err(SqlError::object_already_exists(name));
    }
    if is_default {
        conn.execute("UPDATE __sys_fulltext_catalogs SET is_default = 0", [])
            .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    conn.execute(
        "INSERT INTO __sys_fulltext_catalogs (name, is_default) VALUES (?1, ?2)",
        params![name, if is_default { 1 } else { 0 }],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(conn.last_insert_rowid())
}

pub fn drop_fulltext_catalog(conn: &Connection, name: &str) -> Result<(), SqlError> {
    let n = conn
        .execute(
            "DELETE FROM __sys_fulltext_catalogs WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![name],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if n == 0 {
        return Err(SqlError::invalid_object(name));
    }
    Ok(())
}

pub fn create_fulltext_index_meta(
    conn: &Connection,
    object_id: i64,
    unique_index_id: i32,
    catalog_name: Option<&str>,
    columns: &[String],
    fts_table_name: &str,
) -> Result<(), SqlError> {
    let cat_id: i64 = if let Some(cn) = catalog_name {
        conn.query_row(
            "SELECT fulltext_catalog_id FROM __sys_fulltext_catalogs WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![cn],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?
        .ok_or_else(|| SqlError::invalid_object(cn))?
    } else {
        conn.query_row(
            "SELECT fulltext_catalog_id FROM __sys_fulltext_catalogs ORDER BY is_default DESC, fulltext_catalog_id ASC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?
        .unwrap_or(1)
    };
    let cols_json = serde_json::to_string(columns).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "INSERT OR REPLACE INTO __sys_fulltext_indexes (object_id, unique_index_id, fulltext_catalog_id, columns_json, fts_table_name, is_enabled) VALUES (?1, ?2, ?3, ?4, ?5, 1)",
        params![object_id, unique_index_id, cat_id, cols_json, fts_table_name],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn find_fulltext_index(
    conn: &Connection,
    object_id: i64,
) -> Result<Option<FullTextIndexMeta>, SqlError> {
    let row: Option<(i32, i64, String, String)> = {
        let mut stmt = conn
            .prepare_cached(
                "SELECT unique_index_id, fulltext_catalog_id, columns_json, fts_table_name FROM __sys_fulltext_indexes WHERE object_id = ?1",
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        stmt.query_row(params![object_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?
    };
    let Some((unique_index_id, fulltext_catalog_id, cols_json, fts_table_name)) = row else {
        return Ok(None);
    };
    let columns: Vec<String> = serde_json::from_str(&cols_json).unwrap_or_default();
    Ok(Some(FullTextIndexMeta {
        object_id,
        unique_index_id,
        fulltext_catalog_id,
        columns,
        fts_table_name,
    }))
}

pub fn drop_fulltext_index_meta(conn: &Connection, object_id: i64) -> Result<(), SqlError> {
    conn.execute(
        "DELETE FROM __sys_fulltext_indexes WHERE object_id = ?1",
        params![object_id],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct TemporalMeta {
    pub object_id: i64,
    pub start_col: String,
    pub end_col: String,
    pub history_object_id: i64,
    pub history_physical_name: String,
    pub enabled: bool,
}

pub fn upsert_temporal_meta(
    conn: &Connection,
    object_id: i64,
    start_col: &str,
    end_col: &str,
    history_object_id: i64,
    history_physical_name: &str,
    enabled: bool,
) -> Result<(), SqlError> {
    conn.execute(
        "INSERT OR REPLACE INTO __sys_temporal_tables (object_id, start_col, end_col, history_object_id, history_physical_name, enabled) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            object_id,
            start_col,
            end_col,
            history_object_id,
            history_physical_name,
            if enabled { 1 } else { 0 }
        ],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn find_temporal_meta(conn: &Connection, object_id: i64) -> Result<Option<TemporalMeta>, SqlError> {
    find_temporal_meta_in_catalog(conn, "main", object_id)
}

pub fn find_temporal_meta_in_catalog(conn: &Connection, alias: &str, object_id: i64) -> Result<Option<TemporalMeta>, SqlError> {
    // Session-local objects have negative IDs and no persistent catalog rows.
    if object_id < 0 {
        return Ok(None);
    }
    let mut stmt = conn
        // The names can change after versioning starts.
        .prepare_cached(&catalog_sql(alias,
            "SELECT COALESCE((SELECT c.name FROM main.__sys_columns c WHERE c.object_id=t.object_id AND c.generated_always_type=1), start_col),
                    COALESCE((SELECT c.name FROM main.__sys_columns c WHERE c.object_id=t.object_id AND c.generated_always_type=2), end_col),
                    history_object_id,
                    COALESCE((SELECT h.physical_name FROM main.__sys_tables h WHERE h.object_id=history_object_id), history_physical_name),
                    enabled
             FROM main.__sys_temporal_tables t WHERE object_id = ?1",
        ))
        .map_err(|e| SqlError::internal(e.to_string()))?;
    stmt.query_row(params![object_id], |r| {
        Ok(TemporalMeta {
            object_id,
            start_col: r.get(0)?,
            end_col: r.get(1)?,
            history_object_id: r.get(2)?,
            history_physical_name: r.get(3)?,
            enabled: r.get::<_, i64>(4)? != 0,
        })
    })
    .optional()
    .map_err(|e| SqlError::internal(e.to_string()))
}

#[derive(Debug, Clone)]
pub struct SecurityPolicyMeta {
    pub object_id: i64,
    pub schema_id: i64,
    pub name: String,
    pub predicate_func: String,
    pub predicate_arg_col: String,
    pub target_object_id: i64,
}

pub fn find_active_rls_policies(
    conn: &Connection,
    target_object_id: i64,
) -> Result<Vec<SecurityPolicyMeta>, SqlError> {
    // CREATE SECURITY POLICY resolves its target in the persistent table
    // catalog. Session-local IDs never belong to that namespace.
    if target_object_id < 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare_cached(
            "SELECT object_id, schema_id, name, predicate_func, predicate_arg_col, target_object_id FROM __sys_security_policies WHERE target_object_id = ?1 AND is_enabled = 1",
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let rows = stmt
        .query_map(params![target_object_id], |r| {
            Ok(SecurityPolicyMeta {
                object_id: r.get(0)?,
                schema_id: r.get(1)?,
                name: r.get(2)?,
                predicate_func: r.get(3)?,
                predicate_arg_col: r.get(4)?,
                target_object_id: r.get(5)?,
            })
        })
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| SqlError::internal(e.to_string()))?);
    }
    Ok(out)
}


#[test]
fn busy_cache_commit_releases_writer_and_preserves_previous_snapshot() {
    let dir = std::env::temp_dir().join(format!("pql_busy_cache_{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("cache.db");
    {
        let writer = Connection::open(&path).unwrap();
        writer.busy_timeout(std::time::Duration::ZERO).unwrap();
        writer.execute_batch("PRAGMA journal_mode=DELETE;
            CREATE TABLE __sys_databases_cache(database_id INTEGER, name TEXT, create_date TEXT, compatibility_level INTEGER, collation_name TEXT);
            INSERT INTO __sys_databases_cache VALUES(1,'old','2020',150,'Greek_CI_AS');").unwrap();
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN; SELECT * FROM __sys_databases_cache;").unwrap();
        let replacement = [(2, "new".to_owned(), "2026".to_owned(), 160, "Turkish_CI_AS".to_owned())];
        let err = sync_databases_cache(&writer, &replacement).unwrap_err();
        assert_eq!(err.origin, pockettsql_types::error::ErrorOrigin::StorageLock, "{err:?}");
        assert!(writer.is_autocommit());
        let name = || writer.query_row("SELECT name FROM __sys_databases_cache", [], |r| r.get::<_, String>(0)).unwrap();
        assert_eq!(name(), "old");
        reader.execute_batch("COMMIT; BEGIN IMMEDIATE; ROLLBACK;").unwrap();
        sync_databases_cache(&writer, &replacement).unwrap();
        assert_eq!(name(), "new");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// A table whose rows change with those of another table.
#[derive(Debug, Clone)]
pub struct CascadeMeta {
    pub object_id: i64,
    pub schema_name: String,
    pub table_name: String,
    /// The rows go away. Otherwise the columns of the key change.
    pub deletes: bool,
    pub columns: Vec<String>,
}

/// Follow the CASCADE, SET NULL and SET DEFAULT actions of the foreign keys
/// that reference a table, depth first, in the order of the keys.
pub fn find_cascades(conn: &Connection, table: i64, delete: bool) -> Result<Vec<CascadeMeta>, SqlError> {
    fn follow(conn: &Connection, table: i64, delete: bool, depth: usize, found: &mut Vec<CascadeMeta>) -> rusqlite::Result<()> {
        // The server refuses cycles. A damaged file must not loop.
        if depth == 32 {
            return Ok(());
        }
        let steps: Vec<(i64, CascadeMeta)> = conn.prepare_cached(
            "SELECT f.object_id, f.parent_object_id, s.name, t.name,
                    CASE WHEN ?2 THEN f.delete_referential_action ELSE f.update_referential_action END
             FROM __sys_fks f JOIN __sys_tables t ON t.object_id = f.parent_object_id JOIN __sys_schemas s ON s.schema_id = t.schema_id
             WHERE f.referenced_object_id = ?1 AND f.is_disabled = 0
               AND CASE WHEN ?2 THEN f.delete_referential_action ELSE f.update_referential_action END <> 0
             ORDER BY f.object_id",
        )?.query_map(params![table, delete], |r| Ok((r.get(0)?, CascadeMeta {
            object_id: r.get(1)?, schema_name: r.get(2)?, table_name: r.get(3)?,
            deletes: delete && r.get::<_, i64>(4)? == 1, columns: Vec::new(),
        })))?.collect::<rusqlite::Result<_>>()?;
        for (key, mut step) in steps {
            if !step.deletes {
                step.columns = conn.prepare_cached(
                    "SELECT c.name FROM __sys_fk_columns k JOIN __sys_columns c ON c.object_id = k.parent_object_id AND c.column_id = k.parent_column_id
                     WHERE k.constraint_object_id = ?1 ORDER BY k.constraint_column_id",
                )?.query_map([key], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            }
            let (child, deletes) = (step.object_id, step.deletes);
            found.push(step);
            follow(conn, child, deletes, depth + 1, found)?;
        }
        Ok(())
    }
    let mut found = Vec::new();
    follow(conn, table, delete, 0, &mut found).map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(found)
}
