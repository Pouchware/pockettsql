use super::*;

pub(super) fn create_catalog_tables(conn: &Connection) -> Result<(), SqlError> {
    conn.execute_batch(include_str!("tables.sql"))
        .map_err(|e| SqlError::internal(format!("Failed to initialize catalog tables: {e}")))?;
    const MIGRATIONS: &[&str] = &[
        "ALTER TABLE __sys_sequences ADD COLUMN start_value INTEGER NULL",
        "ALTER TABLE __sys_sequences ADD COLUMN is_cached INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE __sys_sequences ADD COLUMN cache_size INTEGER NULL",
        "ALTER TABLE __sys_sequences ADD COLUMN system_type_id INTEGER NOT NULL DEFAULT 127",
        "ALTER TABLE __sys_sequences ADD COLUMN precision INTEGER NOT NULL DEFAULT 19",
        "ALTER TABLE __sys_triggers ADD COLUMN is_instead_of INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_columns ADD COLUMN masking_function TEXT NULL",
        "ALTER TABLE __sys_service_queues ADD COLUMN activation_status INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_service_queues ADD COLUMN activation_procedure TEXT NULL",
        "ALTER TABLE __sys_service_queues ADD COLUMN max_queue_readers INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE __sys_databases_cache ADD COLUMN compatibility_level INTEGER NOT NULL DEFAULT 160",
        "ALTER TABLE __sys_databases_cache ADD COLUMN collation_name TEXT NOT NULL DEFAULT 'SQL_Latin1_General_CP1_CI_AS'",
        "ALTER TABLE __sys_indexes ADD COLUMN is_unique_constraint INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_indexes ADD COLUMN has_filter INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_indexes ADD COLUMN filter_definition TEXT NULL",
        "ALTER TABLE __sys_indexes ADD COLUMN is_disabled INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_index_columns ADD COLUMN is_included_column INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_tables ADD COLUMN filegroup TEXT NOT NULL DEFAULT 'PRIMARY'",
        "ALTER TABLE __sys_columns ADD COLUMN encryption_type INTEGER NULL",
        "ALTER TABLE __sys_columns ADD COLUMN encryption_type_desc TEXT NULL",
        "ALTER TABLE __sys_columns ADD COLUMN encryption_algorithm_name TEXT NULL",
        "ALTER TABLE __sys_columns ADD COLUMN column_encryption_key_id INTEGER NULL",
        "ALTER TABLE __sys_principals ADD COLUMN login_name TEXT NULL",
        "ALTER TABLE __sys_ct_state ADD COLUMN retention_minutes INTEGER NOT NULL DEFAULT 2880",
        "ALTER TABLE __sys_ct_state ADD COLUMN auto_cleanup INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE __sys_ct_state ADD COLUMN writer TEXT NULL",
        "ALTER TABLE __sys_ct_tables ADD COLUMN begin_version INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_ct_changes ADD COLUMN context BLOB NULL",
        "ALTER TABLE __sys_ct_changes ADD COLUMN created_at_utc_ms INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_cdc_state ADD COLUMN retention_minutes INTEGER NOT NULL DEFAULT 4320",
        "ALTER TABLE __sys_fks ADD COLUMN is_disabled INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_triggers ADD COLUMN is_disabled INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_triggers ADD COLUMN parent_class INTEGER NOT NULL DEFAULT 1",
        "ALTER TABLE __sys_triggers ADD COLUMN ddl_events TEXT NOT NULL DEFAULT ''",
        "ALTER TABLE __sys_modules ADD COLUMN execute_as INTEGER NULL",
        "ALTER TABLE __sys_fks ADD COLUMN is_not_trusted INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_check_constraints ADD COLUMN is_disabled INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_check_constraints ADD COLUMN is_not_trusted INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_check_constraints ADD COLUMN tsql_definition TEXT NULL",
        "ALTER TABLE __sys_indexes ADD COLUMN tsql_filter TEXT NULL",
        "ALTER TABLE __sys_indexes ADD COLUMN ignore_dup_key INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_parameters ADD COLUMN is_readonly INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_columns ADD COLUMN is_rowguidcol INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_columns ADD COLUMN is_sparse INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE __sys_columns ADD COLUMN user_type_id INTEGER NULL",
        "ALTER TABLE __sys_parameters ADD COLUMN user_type_id INTEGER NULL",
        "UPDATE __sys_columns SET user_type_id = (SELECT d.user_type_id FROM __sys_column_domains o
             JOIN __sys_schemas s ON s.name = o.domain_schema COLLATE SQL_Latin1_General_CP1_CI_AS
             JOIN __sys_alias_types d ON d.schema_id = s.schema_id AND d.name = o.domain_name COLLATE SQL_Latin1_General_CP1_CI_AS
             WHERE o.object_id = __sys_columns.object_id AND o.column_id = __sys_columns.column_id)
         WHERE user_type_id IS NULL",
        "DROP TABLE __sys_column_domains",
        "ALTER TABLE __sys_tables ADD COLUMN partition_scheme INTEGER NULL",
        "ALTER TABLE __sys_tables ADD COLUMN partition_column INTEGER NULL",
        "ALTER TABLE __sys_indexes ADD COLUMN partition_scheme INTEGER NULL",
        "ALTER TABLE __sys_indexes ADD COLUMN partition_column INTEGER NULL",
        "ALTER TABLE __sys_partition_functions ADD COLUMN type_spec TEXT NULL",
        "ALTER TABLE __sys_indexes ADD COLUMN kind INTEGER NULL",
        "ALTER TABLE __sys_indexes ADD COLUMN using_xml_index INTEGER NULL",
        "ALTER TABLE __sys_indexes ADD COLUMN xml_index_purpose TEXT NULL",
        "ALTER TABLE __sys_partition_functions ADD COLUMN expression TEXT NULL",
        "ALTER TABLE __sys_schemas ADD COLUMN principal_id INTEGER NULL",
        "ALTER TABLE __sys_sequences ADD COLUMN user_type_id INTEGER NULL",
    ];
    for ddl in MIGRATIONS {
        let _ = conn.execute(ddl, []);
    }
    // A missing source expression on old databases is unknown. Do not
    // present a Rust Debug dump or an SQLite expression as the original SQL.
    let storage = |e: rusqlite::Error| SqlError::internal(e.to_string());
    // Legacy catalogs discarded clustering clauses. Keep old ids and
    // references intact and use the previous PK convention for NULL.
    if !conn.column_exists(Some("main"), "__sys_indexes", "is_clustered").map_err(storage)? {
        conn.execute("ALTER TABLE __sys_indexes ADD COLUMN is_clustered INTEGER", []).map_err(storage)?;
    }
    for column in ["default_definition", "default_constraint_name"] {
        if !conn.column_exists(Some("main"), "__sys_columns", column).map_err(storage)? {
            conn.execute(&format!("ALTER TABLE __sys_columns ADD COLUMN {column} TEXT"), []).map_err(storage)?;
        }
    }
    if !conn.column_exists(Some("main"), "__sys_columns", "computed_definition").map_err(storage)? {
        conn.execute("ALTER TABLE __sys_columns ADD COLUMN computed_definition TEXT", [])
            .map_err(storage)?;
    }
    if !conn.column_exists(Some("main"), "__sys_columns", "generated_always_type").map_err(storage)? {
        // Earlier versions kept the period only for versioned tables and
        // did not keep HIDDEN.
        conn.execute_batch("ALTER TABLE __sys_columns ADD COLUMN generated_always_type INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE __sys_columns ADD COLUMN is_hidden INTEGER NOT NULL DEFAULT 0;
            UPDATE __sys_columns AS c SET generated_always_type = CASE WHEN c.name=t.start_col THEN 1 ELSE 2 END
                FROM __sys_temporal_tables t WHERE t.object_id=c.object_id AND c.name IN (t.start_col, t.end_col);
            DELETE FROM __sys_temporal_tables WHERE enabled=0;").map_err(storage)?;
    }
    let has_binding: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('__sys_fks') WHERE name='key_index_id')",
        [], |row| row.get(0),
    ).map_err(|e| SqlError::internal(e.to_string()))?;
    if !has_binding {
        conn.execute("ALTER TABLE __sys_fks ADD COLUMN key_index_id INTEGER", [])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        // Old databases did not store which index was selected. Only
        // reconstruct unambiguous relationships. Never guess a primary key.
        bind_foreign_key_index(conn, None)?;
    }
    Ok(())
}

/// Match the ordered key, excluding INCLUDE columns, filtered indexes and
/// disabled indexes. Bind once so later DDL cannot silently reassign the FK.
pub fn bind_foreign_key_index(conn: &Connection, id: Option<i64>) -> Result<(), SqlError> {
    let changed = conn.execute(
        "UPDATE __sys_fks AS f SET key_index_id = (
            SELECT CASE WHEN ?1 IS NOT NULL OR COUNT(*)=1 THEN MIN(i.index_id) END
            FROM __sys_indexes i
            WHERE i.object_id=f.referenced_object_id AND i.is_unique=1
              AND i.is_disabled=0 AND i.has_filter=0 AND i.filter_definition IS NULL
              AND EXISTS(SELECT 1 FROM __sys_fk_columns c WHERE c.constraint_object_id=f.object_id)
              AND (SELECT COUNT(*) FROM __sys_index_columns k
                   WHERE k.object_id=i.object_id AND k.index_id=i.index_id AND k.is_included_column=0)
                = (SELECT COUNT(*) FROM __sys_fk_columns c WHERE c.constraint_object_id=f.object_id)
              AND NOT EXISTS(
                  SELECT 1 FROM __sys_fk_columns c
                  WHERE c.constraint_object_id=f.object_id AND NOT EXISTS(
                      SELECT 1 FROM __sys_index_columns k
                      WHERE k.object_id=i.object_id AND k.index_id=i.index_id
                        AND k.is_included_column=0 AND k.key_ordinal=c.constraint_column_id
                        AND k.column_id=c.referenced_column_id))
        ) WHERE (?1 IS NULL OR f.object_id=?1) AND f.key_index_id IS NULL",
        [id],
    ).map_err(|e| SqlError::internal(e.to_string()))?;
    if let Some(id) = id {
        let bound: bool = conn.query_row(
            "SELECT key_index_id IS NOT NULL FROM __sys_fks WHERE object_id=?1",
            [id], |r| r.get(0)
        ).map_err(|e| SqlError::internal(e.to_string()))?;
        if changed != 1 || !bound {
            return Err(SqlError::new(1776, 16, 1,
                "No primary or candidate key matches the referenced column list."));
        }
    }
    Ok(())
}

pub(super) fn seed_sys_types(conn: &Connection) -> Result<(), SqlError> {
    let types: &[(&str, i32, i32, i16, u8, u8)] = &[
        ("bit", 104, 104, 1, 1, 0),
        ("tinyint", 48, 48, 1, 3, 0),
        ("smallint", 52, 52, 2, 5, 0),
        ("int", 56, 56, 4, 10, 0),
        ("bigint", 127, 127, 8, 19, 0),
        ("real", 59, 59, 4, 24, 0),
        ("float", 62, 62, 8, 53, 0),
        ("decimal", 106, 106, 17, 38, 0),
        ("numeric", 108, 108, 17, 38, 0),
        ("money", 60, 60, 8, 19, 4),
        ("smallmoney", 122, 122, 4, 10, 4),
        ("char", 175, 175, 8000, 0, 0),
        ("varchar", 167, 167, 8000, 0, 0),
        ("text", 35, 35, 16, 0, 0),
        ("nchar", 239, 239, 8000, 0, 0),
        ("nvarchar", 231, 231, 8000, 0, 0),
        ("ntext", 99, 99, 16, 0, 0),
        ("sysname", 231, 256, 256, 0, 0),
        ("binary", 173, 173, 8000, 0, 0),
        ("varbinary", 165, 165, 8000, 0, 0),
        ("image", 34, 34, 16, 0, 0),
        ("uniqueidentifier", 36, 36, 16, 0, 0),
        ("date", 40, 40, 3, 10, 0),
        ("time", 41, 41, 5, 16, 7),
        ("smalldatetime", 58, 58, 4, 16, 0),
        ("datetime", 61, 61, 8, 23, 3),
        ("datetime2", 42, 42, 8, 27, 7),
        ("datetimeoffset", 43, 43, 10, 34, 7),
        ("timestamp", 189, 189, 8, 0, 0),
        ("xml", 241, 241, -1, 0, 0),
        ("sql_variant", 98, 98, 8016, 0, 0),
        ("hierarchyid", 240, 128, 892, 0, 0),
        ("geometry", 240, 129, -1, 0, 0),
        ("geography", 240, 130, -1, 0, 0),
    ];
    for (name, sys_id, user_id, len, prec, scale) in types {
        conn.execute(
            "INSERT OR IGNORE INTO __sys_types (name, system_type_id, user_type_id, max_length, precision, scale) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![name, sys_id, user_id, len, prec, scale],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub(super) fn seed_time_zones(conn: &Connection) -> Result<(), SqlError> {
    for tz in crate::tz::WINDOWS_TIME_ZONES {
        conn.execute(
            "INSERT OR IGNORE INTO __sys_time_zone_info (name, current_utc_offset, is_currently_dst) VALUES (?1, ?2, 0)",
            params![tz.name, tz.current_utc_offset],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub(super) fn seed_principals(conn: &Connection) -> Result<(), SqlError> {
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    type DefaultPrincipal = (i64, &'static str, &'static str, &'static str, Option<&'static str>, i64);
    let defaults: &[DefaultPrincipal] = &[
        (0, "public", "R", "DATABASE_ROLE", Some("dbo"), 1),
        (1, "dbo", "S", "SQL_USER", Some("dbo"), 0),
        (2, "guest", "S", "SQL_USER", Some("guest"), 0),
        (3, "INFORMATION_SCHEMA", "S", "SQL_USER", None, 0),
        (4, "sys", "S", "SQL_USER", None, 0),
        (16384, "db_owner", "R", "DATABASE_ROLE", Some("dbo"), 1),
        (16385, "db_accessadmin", "R", "DATABASE_ROLE", Some("dbo"), 1),
        (16386, "db_securityadmin", "R", "DATABASE_ROLE", Some("dbo"), 1),
        (16387, "db_ddladmin", "R", "DATABASE_ROLE", Some("dbo"), 1),
        (16389, "db_backupoperator", "R", "DATABASE_ROLE", Some("dbo"), 1),
        (16390, "db_datareader", "R", "DATABASE_ROLE", Some("dbo"), 1),
        (16391, "db_datawriter", "R", "DATABASE_ROLE", Some("dbo"), 1),
        (16392, "db_denydatareader", "R", "DATABASE_ROLE", Some("dbo"), 1),
        (16393, "db_denydatawriter", "R", "DATABASE_ROLE", Some("dbo"), 1),
    ];
    for (pid, name, ty, desc, def_sch, fixed) in defaults {
        conn.execute(
            "INSERT OR IGNORE INTO __sys_principals (principal_id, name, type, type_desc, default_schema_name, create_date, is_fixed_role) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![pid, name, ty, desc, def_sch, now, fixed],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn initialize_msdb_agent_tables(conn: &Connection) -> Result<(), SqlError> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS "dbo__sysjobs" (
            "job_id" BLOB PRIMARY KEY,
            "name" TEXT NOT NULL UNIQUE COLLATE SQL_Latin1_General_CP1_CI_AS,
            "enabled" INTEGER NOT NULL DEFAULT 1,
            "description" TEXT NULL,
            "date_created" TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS "dbo__sysjobsteps" (
            "job_id" BLOB NOT NULL,
            "step_id" INTEGER NOT NULL,
            "step_name" TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            "subsystem" TEXT NOT NULL DEFAULT 'TSQL',
            "command" TEXT NOT NULL DEFAULT '',
            "database_name" TEXT NOT NULL DEFAULT 'master',
            PRIMARY KEY ("job_id", "step_id")
        );
        CREATE TABLE IF NOT EXISTS "dbo__sysschedules" (
            "schedule_id" INTEGER PRIMARY KEY AUTOINCREMENT,
            "name" TEXT NOT NULL COLLATE SQL_Latin1_General_CP1_CI_AS,
            "enabled" INTEGER NOT NULL DEFAULT 1,
            "freq_type" INTEGER NOT NULL DEFAULT 4,
            "freq_interval" INTEGER NOT NULL DEFAULT 1
        );
        CREATE TABLE IF NOT EXISTS "dbo__sysjobschedules" (
            "schedule_id" INTEGER NOT NULL,
            "job_id" BLOB NOT NULL,
            PRIMARY KEY ("schedule_id", "job_id")
        );
        CREATE TABLE IF NOT EXISTS "dbo__sysjobhistory" (
            "instance_id" INTEGER PRIMARY KEY AUTOINCREMENT,
            "job_id" BLOB NOT NULL,
            "step_id" INTEGER NOT NULL,
            "step_name" TEXT NOT NULL,
            "run_status" INTEGER NOT NULL,
            "message" TEXT NOT NULL,
            "run_date" INTEGER NOT NULL,
            "run_time" INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS "dbo__syspolicy_configuration" (
            "name" TEXT PRIMARY KEY COLLATE SQL_Latin1_General_CP1_CI_AS,
            "current_value" INTEGER NULL
        );
        INSERT OR IGNORE INTO "dbo__syspolicy_configuration" ("name", "current_value")
        VALUES ('Enabled', 0), ('HistoryRetentionInDays', 0), ('LogOnSuccess', 0);
        CREATE TABLE IF NOT EXISTS "dbo__syspolicy_system_health_state" (
            "health_state_id" INTEGER NOT NULL,
            "policy_id" INTEGER NOT NULL,
            "last_run_date" TEXT NOT NULL,
            "target_query_expression_with_id" TEXT NOT NULL,
            "target_query_expression" TEXT NOT NULL,
            "result" INTEGER NOT NULL
        );
        "#,
    )
    .map_err(|e| SqlError::internal(format!("Failed to initialize msdb agent tables: {e}")))?;

    let dbo_id = ensure_schema(conn, "dbo")?;
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();

    type ColDef<'a> = (&'a str, &'a str, i32, i16, bool, bool);
    let defs: &[(&str, &str, &[ColDef<'_>])] = &[
        (
            "sysjobs",
            "dbo__sysjobs",
            &[
                ("job_id", "UNIQUEIDENTIFIER", 36, 16, false, true),
                ("name", "NVARCHAR(128)", 231, 256, false, false),
                ("enabled", "TINYINT", 48, 1, false, false),
                ("description", "NVARCHAR(512)", 231, 1024, true, false),
                ("date_created", "DATETIME", 61, 8, false, false),
            ],
        ),
        (
            "sysjobsteps",
            "dbo__sysjobsteps",
            &[
                ("job_id", "UNIQUEIDENTIFIER", 36, 16, false, true),
                ("step_id", "INT", 56, 4, false, true),
                ("step_name", "NVARCHAR(128)", 231, 256, false, false),
                ("subsystem", "NVARCHAR(40)", 231, 80, false, false),
                ("command", "NVARCHAR(MAX)", 231, -1, false, false),
                ("database_name", "NVARCHAR(128)", 231, 256, false, false),
            ],
        ),
        (
            "sysschedules",
            "dbo__sysschedules",
            &[
                ("schedule_id", "INT", 56, 4, false, true),
                ("name", "NVARCHAR(128)", 231, 256, false, false),
                ("enabled", "INT", 56, 4, false, false),
                ("freq_type", "INT", 56, 4, false, false),
                ("freq_interval", "INT", 56, 4, false, false),
            ],
        ),
        (
            "sysjobschedules",
            "dbo__sysjobschedules",
            &[
                ("schedule_id", "INT", 56, 4, false, true),
                ("job_id", "UNIQUEIDENTIFIER", 36, 16, false, true),
            ],
        ),
        (
            "sysjobhistory",
            "dbo__sysjobhistory",
            &[
                ("instance_id", "INT", 56, 4, false, true),
                ("job_id", "UNIQUEIDENTIFIER", 36, 16, false, false),
                ("step_id", "INT", 56, 4, false, false),
                ("step_name", "NVARCHAR(128)", 231, 256, false, false),
                ("run_status", "INT", 56, 4, false, false),
                ("message", "NVARCHAR(MAX)", 231, -1, false, false),
                ("run_date", "INT", 56, 4, false, false),
                ("run_time", "INT", 56, 4, false, false),
            ],
        ),
        (
            "syspolicy_configuration",
            "dbo__syspolicy_configuration",
            &[
                ("name", "VARCHAR(128)", 167, 128, false, true),
                ("current_value", "SQL_VARIANT", 98, 8016, true, false),
            ],
        ),
        (
            "syspolicy_system_health_state",
            "dbo__syspolicy_system_health_state",
            &[
                ("health_state_id", "BIGINT", 127, 8, false, false),
                ("policy_id", "INT", 56, 4, false, false),
                ("last_run_date", "DATETIME", 61, 8, false, false),
                ("target_query_expression_with_id", "NVARCHAR(4000)", 231, 8000, false, false),
                ("target_query_expression", "NVARCHAR(4000)", 231, 8000, false, false),
                ("result", "BIT", 104, 1, false, false),
            ],
        ),
    ];

    for (tbl_name, phys_name, cols) in defs {
        if find_table(conn, "dbo", tbl_name)?.is_some() {
            continue;
        }
        conn.execute(
            "INSERT INTO __sys_tables (schema_id, name, physical_name, create_date, modify_date, is_user_table) VALUES (?1, ?2, ?3, ?4, ?4, 1)",
            params![dbo_id, tbl_name, phys_name, now],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        let oid = conn.last_insert_rowid();
        for (idx, (cname, spec, sys_id, max_len, is_null, is_pk)) in cols.iter().enumerate() {
            conn.execute(
                r#"
                INSERT INTO __sys_columns (
                    object_id, column_id, name, type_spec, system_type_id, max_length,
                    precision, scale, is_nullable, is_identity, is_primary_key
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, ?7, 0, ?8)
                "#,
                params![
                    oid,
                    (idx + 1) as i32,
                    cname,
                    spec,
                    sys_id,
                    max_len,
                    if *is_null { 1 } else { 0 },
                    if *is_pk { 1 } else { 0 },
                ],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        }
    }
    Ok(())
}


#[cfg(test)]
mod key_upgrade_tests {
    use super::*;
    use crate::functions::{SessionRuntimeInfo, register_sqlite_extensions};
    use parking_lot::RwLock;
    use std::sync::Arc;

    #[test]
    fn legacy_binding_upgrade_never_guesses_between_candidates() {
        let db = Connection::open_in_memory().unwrap();
        let runtime = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        register_sqlite_extensions(&db, runtime).unwrap();
        db.execute_batch(&include_str!("tables.sql").replace("    key_index_id INTEGER,", "")).unwrap();
        db.execute_batch(
            "INSERT INTO __sys_indexes(object_id,index_id,name,is_unique,columns_json)
             VALUES (1,2,'one',1,'a'),(1,3,'two',1,'b'),(1,4,'three',1,'b');
             INSERT INTO __sys_index_columns(object_id,index_id,index_column_id,column_id,key_ordinal)
             VALUES (1,2,1,9,1),(1,3,1,11,1),(1,4,1,11,1);
             INSERT INTO __sys_fks(object_id,name,parent_object_id,referenced_object_id,parent_columns,referenced_columns)
             VALUES (10,'known',2,1,'x','a'),(11,'ambiguous',2,1,'y','b'),(12,'missing',2,1,'z','c');
             INSERT INTO __sys_fk_columns VALUES (10,1,2,1,1,9),(11,1,2,2,1,11),(12,1,2,3,1,13);"
        ).unwrap();
        for _ in 0..2 {
            create_catalog_tables(&db).unwrap();
            let mut stmt = db.prepare("SELECT key_index_id FROM __sys_fks ORDER BY object_id").unwrap();
            let ids = stmt.query_map([], |r| r.get::<_, Option<i64>>(0)).unwrap()
                .collect::<Result<Vec<_>, _>>().unwrap();
            assert_eq!(ids, [Some(2), None, None]);
            assert!(require_unreferenced_key(&db, 1, "three").is_err());
        }
    }
}
