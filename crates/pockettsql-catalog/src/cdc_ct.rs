use rusqlite::{Connection, OptionalExtension, params, types::Value};

use crate::schema::{ensure_schema, find_table};
use pockettsql_types::{SqlError, SqlType};

fn sqlite_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Encode a monotonic sequence number as a 10-byte SQL Server style LSN (`[0, 0, seq_be_u64]`).
pub fn encode_lsn(seq: i64) -> Vec<u8> {
    let mut buf = [0u8; 10];
    let v = (seq.max(0)) as u64;
    buf[2..10].copy_from_slice(&v.to_be_bytes());
    buf.to_vec()
}

/// Format a SQLite trigger `json_object(...)` expression for primary key columns (or `rowid` fallback).
fn pk_json_expr(pk_cols: &[String], row_ref: &str) -> String {
    if pk_cols.is_empty() {
        return format!("json_object('_rowid_', {row_ref}.rowid)");
    }
    let parts: Vec<String> = pk_cols
        .iter()
        .map(|c| {
            let escaped_key = c.replace('\'', "''");
            format!("'{escaped_key}', tsql_json_safe({row_ref}.{})", sqlite_ident(c))
        })
        .collect();
    format!("json_object({})", parts.join(", "))
}

pub fn set_database_change_tracking(conn: &Connection, enabled: bool) -> Result<(), SqlError> {
    set_database_change_tracking_options(conn, enabled, None, None)
}

pub fn set_database_change_tracking_options(
    conn: &Connection,
    enabled: bool,
    retention_minutes: Option<i64>,
    auto_cleanup: Option<bool>,
) -> Result<(), SqlError> {
    let val = if enabled { 1i64 } else { 0i64 };
    conn.execute(
        "INSERT OR IGNORE INTO __sys_ct_state (id, enabled, current_version, min_valid_version) VALUES (1, 0, 0, 0)",
        [],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "UPDATE __sys_ct_state SET enabled = ?1 WHERE id = 1",
        params![val],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    if let Some(mins) = retention_minutes {
        conn.execute(
            "UPDATE __sys_ct_state SET retention_minutes = ?1, retention_hours = ?2 WHERE id = 1",
            params![mins.max(0), (mins.max(0) + 59) / 60],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    if let Some(ac) = auto_cleanup {
        conn.execute(
            "UPDATE __sys_ct_state SET auto_cleanup = ?1 WHERE id = 1",
            params![if ac { 1i64 } else { 0i64 }],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn enable_table_change_tracking(
    conn: &Connection,
    schema: &str,
    table: &str,
    track_columns_updated: bool,
) -> Result<(), SqlError> {
    let enabled: i64 = conn
        .query_row(
            "SELECT COALESCE((SELECT enabled FROM __sys_ct_state WHERE id = 1), 0)",
            [],
            |r| r.get(0),
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if enabled == 0 {
        return Err(SqlError::new(
            22105,
            16,
            1,
            "Change tracking is not enabled on the database.",
        ));
    }
    let meta = find_table(conn, schema, table)?
        .ok_or_else(|| SqlError::invalid_object(&format!("{schema}.{table}")))?;
    let oid = meta.object_id;
    let phys = sqlite_ident(&meta.physical_name);

    let pk_cols: Vec<String> = meta
        .columns
        .iter()
        .filter(|c| c.is_primary_key)
        .map(|c| c.name.clone())
        .collect();
    let new_pk = pk_json_expr(&pk_cols, "NEW");
    let old_pk = pk_json_expr(&pk_cols, "OLD");

    let cur_ver: i64 = conn
        .query_row(
            "SELECT current_version FROM __sys_ct_state WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;

    conn.execute(
        "INSERT OR REPLACE INTO __sys_ct_tables (object_id, schema_name, table_name, track_columns_updated, min_valid_version) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![oid, meta.schema_name, meta.table_name, if track_columns_updated { 1i64 } else { 0i64 }, cur_ver],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;

    let changed_cols_expr = if track_columns_updated && !meta.columns.is_empty() {
        let items: Vec<String> = meta
            .columns
            .iter()
            .map(|c| {
                let id_col = sqlite_ident(&c.name);
                let esc = c.name.replace('\'', "''");
                format!("CASE WHEN OLD.{id_col} IS NOT NEW.{id_col} THEN '{esc},' ELSE '' END")
            })
            .collect();
        format!("NULLIF(rtrim({}, ','), '')", items.join(" || "))
    } else {
        "NULL".to_string()
    };

    let sql = format!(
        "
        DROP TRIGGER IF EXISTS __ct_tr_ai_{oid};
        CREATE TRIGGER __ct_tr_ai_{oid} AFTER INSERT ON {phys}
        BEGIN
            UPDATE __sys_ct_state SET current_version = current_version + 1 WHERE id = 1;
            INSERT INTO __sys_ct_changes (change_version, object_id, operation, pk_json, changed_cols, creation_version, created_at_utc_ms)
            VALUES (
                (SELECT current_version FROM __sys_ct_state WHERE id = 1),
                {oid},
                'I',
                {new_pk},
                NULL,
                (SELECT current_version FROM __sys_ct_state WHERE id = 1),
                CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
            );
        END;

        DROP TRIGGER IF EXISTS __ct_tr_au_{oid};
        CREATE TRIGGER __ct_tr_au_{oid} AFTER UPDATE ON {phys}
        BEGIN
            UPDATE __sys_ct_state SET current_version = current_version + 1 WHERE id = 1;
            INSERT INTO __sys_ct_changes (change_version, object_id, operation, pk_json, changed_cols, creation_version, created_at_utc_ms)
            VALUES (
                (SELECT current_version FROM __sys_ct_state WHERE id = 1),
                {oid},
                'U',
                {new_pk},
                {changed_cols_expr},
                COALESCE(
                    (SELECT MIN(creation_version) FROM __sys_ct_changes WHERE object_id = {oid} AND pk_json = {new_pk} AND operation = 'I'),
                    (SELECT min_valid_version FROM __sys_ct_tables WHERE object_id = {oid})
                ),
                CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
            );
        END;

        DROP TRIGGER IF EXISTS __ct_tr_ad_{oid};
        CREATE TRIGGER __ct_tr_ad_{oid} AFTER DELETE ON {phys}
        BEGIN
            UPDATE __sys_ct_state SET current_version = current_version + 1 WHERE id = 1;
            INSERT INTO __sys_ct_changes (change_version, object_id, operation, pk_json, changed_cols, creation_version, created_at_utc_ms)
            VALUES (
                (SELECT current_version FROM __sys_ct_state WHERE id = 1),
                {oid},
                'D',
                {old_pk},
                NULL,
                NULL,
                CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
            );
        END;
        "
    );
    conn.execute_batch(&sql)
        .map_err(|e| SqlError::internal(format!("Enable change tracking failed: {e}")))?;
    Ok(())
}

pub fn disable_table_change_tracking(
    conn: &Connection,
    schema: &str,
    table: &str,
) -> Result<(), SqlError> {
    let meta = find_table(conn, schema, table)?
        .ok_or_else(|| SqlError::invalid_object(&format!("{schema}.{table}")))?;
    let oid = meta.object_id;
    conn.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS __ct_tr_ai_{oid}; DROP TRIGGER IF EXISTS __ct_tr_au_{oid}; DROP TRIGGER IF EXISTS __ct_tr_ad_{oid};"
    ))
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "DELETE FROM __sys_ct_tables WHERE object_id = ?1",
        params![oid],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn cdc_enable_db(conn: &Connection) -> Result<(), SqlError> {
    ensure_schema(conn, "cdc")?;
    conn.execute(
        "INSERT OR IGNORE INTO __sys_cdc_state (id, enabled, lsn_seq) VALUES (1, 0, 0)",
        [],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute("UPDATE __sys_cdc_state SET enabled = 1 WHERE id = 1", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn cdc_disable_db(conn: &Connection) -> Result<(), SqlError> {
    let instances: Vec<(String, String, String)> = {
        let mut stmt = conn
            .prepare("SELECT source_schema, source_table, capture_instance FROM __sys_cdc_tables")
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(|e| SqlError::internal(e.to_string()))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqlError::internal(e.to_string()))?
    };
    for (s, t, ci) in instances {
        let _ = cdc_disable_table(conn, &s, &t, &ci);
    }
    conn.execute("UPDATE __sys_cdc_state SET enabled = 0 WHERE id = 1", [])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub fn cdc_enable_table(
    conn: &Connection,
    schema: &str,
    table: &str,
    role_name: &str,
    capture_instance_opt: Option<&str>,
    supports_net_changes: bool,
) -> Result<(), SqlError> {
    let db_enabled: i64 = conn
        .query_row(
            "SELECT COALESCE((SELECT enabled FROM __sys_cdc_state WHERE id = 1), 0)",
            [],
            |r| r.get(0),
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if db_enabled == 0 {
        return Err(SqlError::new(
            22901,
            16,
            1,
            "The database is not enabled for Change Data Capture.",
        ));
    }
    let meta = find_table(conn, schema, table)?
        .ok_or_else(|| SqlError::invalid_object(&format!("{schema}.{table}")))?;
    let oid = meta.object_id;
    let phys = sqlite_ident(&meta.physical_name);
    let capture_instance = capture_instance_opt
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{}_{}", meta.schema_name, meta.table_name));
    let ct_table_name = format!("{capture_instance}_CT");
    let ct_phys = format!("cdc__{capture_instance}_CT");

    let cdc_schema_id = ensure_schema(conn, "cdc")?;

    // Bump lsn_seq by 1 for initial capture instance start LSN.
    conn.execute(
        "UPDATE __sys_cdc_state SET lsn_seq = lsn_seq + 1 WHERE id = 1",
        [],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    let cur_seq: i64 = conn
        .query_row(
            "SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let start_lsn = encode_lsn(cur_seq);

    // Create physical _CT table in SQLite and register in __sys_tables / __sys_columns.
    let mut col_defs = vec![
        "\"__$start_lsn\" BLOB NOT NULL".to_string(),
        "\"__$end_lsn\" BLOB NULL".to_string(),
        "\"__$seqval\" BLOB NOT NULL".to_string(),
        "\"__$operation\" INTEGER NOT NULL".to_string(),
        "\"__$update_mask\" BLOB NULL".to_string(),
    ];
    for c in &meta.columns {
        col_defs.push(format!("{} NULL", sqlite_ident(&c.name)));
    }
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {} ({});",
        sqlite_ident(&ct_phys),
        col_defs.join(", ")
    ))
    .map_err(|e| SqlError::internal(format!("Create CDC table failed: {e}")))?;

    let existing_ct: Option<i64> = conn
        .query_row(
            "SELECT object_id FROM __sys_tables WHERE schema_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![cdc_schema_id, ct_table_name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let ct_oid = if let Some(id) = existing_ct {
        id
    } else {
        let now = chrono::Utc::now()
            .naive_utc()
            .format("%Y-%m-%d %H:%M:%S%.3f")
            .to_string();
        conn.execute(
            "INSERT INTO __sys_tables (schema_id, name, physical_name, create_date, modify_date, filegroup) VALUES (?1, ?2, ?3, ?4, ?4, 'PRIMARY')",
            params![cdc_schema_id, ct_table_name, ct_phys, now],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        conn.last_insert_rowid()
    };

    conn.execute("DELETE FROM __sys_columns WHERE object_id = ?1", params![ct_oid])
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let mut ct_cols: Vec<(&str, SqlType, bool)> = vec![
        ("__$start_lsn", SqlType::Binary(10), false),
        ("__$end_lsn", SqlType::Binary(10), true),
        ("__$seqval", SqlType::Binary(10), false),
        ("__$operation", SqlType::Int, false),
        ("__$update_mask", SqlType::VarBinary(Some(128)), true),
    ];
    for c in &meta.columns {
        ct_cols.push((&c.name, c.sql_type.clone(), true));
    }
    for (idx, (cname, ty, nullable)) in ct_cols.iter().enumerate() {
        conn.execute(
            "INSERT INTO __sys_columns (object_id, column_id, name, type_spec, system_type_id, max_length, precision, scale, is_nullable, is_identity, identity_seed, identity_increment, is_primary_key) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, ?7, 0, 1, 1, 0)",
            params![
                ct_oid,
                (idx + 1) as i32,
                cname,
                ty.serialize_spec(),
                ty.system_type_id() as i32,
                ty.max_length_bytes() as i32,
                if *nullable { 1i32 } else { 0i32 },
            ],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }

    conn.execute(
        "INSERT OR REPLACE INTO __sys_cdc_tables (capture_instance, source_object_id, source_schema, source_table, role_name, ct_table_phys, ct_object_id, start_lsn, supports_net_changes) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            capture_instance,
            oid,
            meta.schema_name,
            meta.table_name,
            role_name,
            ct_phys,
            ct_oid,
            start_lsn,
            if supports_net_changes { 1i64 } else { 0i64 },
        ],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;

    // Install triggers for CDC (2=Insert, 3=Update Before, 4=Update After, 1=Delete).
    let ct_phys_id = sqlite_ident(&ct_phys);
    let user_col_names: Vec<String> = meta.columns.iter().map(|c| sqlite_ident(&c.name)).collect();
    let user_cols_list = if user_col_names.is_empty() {
        String::new()
    } else {
        format!(", {}", user_col_names.join(", "))
    };
    let new_vals = if user_col_names.is_empty() {
        String::new()
    } else {
        format!(
            ", {}",
            user_col_names
                .iter()
                .map(|c| format!("NEW.{c}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let old_vals = if user_col_names.is_empty() {
        String::new()
    } else {
        format!(
            ", {}",
            user_col_names
                .iter()
                .map(|c| format!("OLD.{c}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };

    let trig_sql = format!(
        "
        DROP TRIGGER IF EXISTS __cdc_tr_ai_{oid};
        CREATE TRIGGER __cdc_tr_ai_{oid} AFTER INSERT ON {phys}
        BEGIN
            UPDATE __sys_cdc_state SET lsn_seq = lsn_seq + 1 WHERE id = 1;
            INSERT OR REPLACE INTO __sys_cdc_lsn_time_mapping (lsn, created_at_utc_ms)
            VALUES (
                tsql_cdc_lsn((SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1)),
                CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
            );
            INSERT INTO {ct_phys_id} (\"__$start_lsn\", \"__$end_lsn\", \"__$seqval\", \"__$operation\", \"__$update_mask\"{user_cols_list})
            VALUES (
                tsql_cdc_lsn((SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1)),
                NULL,
                tsql_cdc_lsn((SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1)),
                2,
                NULL
                {new_vals}
            );
        END;

        DROP TRIGGER IF EXISTS __cdc_tr_au_{oid};
        CREATE TRIGGER __cdc_tr_au_{oid} AFTER UPDATE ON {phys}
        BEGIN
            UPDATE __sys_cdc_state SET lsn_seq = lsn_seq + 1 WHERE id = 1;
            INSERT OR REPLACE INTO __sys_cdc_lsn_time_mapping (lsn, created_at_utc_ms)
            VALUES (
                tsql_cdc_lsn((SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1)),
                CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
            );
            INSERT INTO {ct_phys_id} (\"__$start_lsn\", \"__$end_lsn\", \"__$seqval\", \"__$operation\", \"__$update_mask\"{user_cols_list})
            VALUES (
                tsql_cdc_lsn((SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1)),
                NULL,
                tsql_cdc_lsn((SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1)),
                3,
                NULL
                {old_vals}
            );
            INSERT INTO {ct_phys_id} (\"__$start_lsn\", \"__$end_lsn\", \"__$seqval\", \"__$operation\", \"__$update_mask\"{user_cols_list})
            VALUES (
                tsql_cdc_lsn((SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1)),
                NULL,
                tsql_cdc_lsn((SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1)),
                4,
                X'FF'
                {new_vals}
            );
        END;

        DROP TRIGGER IF EXISTS __cdc_tr_ad_{oid};
        CREATE TRIGGER __cdc_tr_ad_{oid} AFTER DELETE ON {phys}
        BEGIN
            UPDATE __sys_cdc_state SET lsn_seq = lsn_seq + 1 WHERE id = 1;
            INSERT OR REPLACE INTO __sys_cdc_lsn_time_mapping (lsn, created_at_utc_ms)
            VALUES (
                tsql_cdc_lsn((SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1)),
                CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
            );
            INSERT INTO {ct_phys_id} (\"__$start_lsn\", \"__$end_lsn\", \"__$seqval\", \"__$operation\", \"__$update_mask\"{user_cols_list})
            VALUES (
                tsql_cdc_lsn((SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1)),
                NULL,
                tsql_cdc_lsn((SELECT lsn_seq FROM __sys_cdc_state WHERE id = 1)),
                1,
                NULL
                {old_vals}
            );
        END;
        "
    );
    conn.execute_batch(&trig_sql)
        .map_err(|e| SqlError::internal(format!("Enable CDC failed: {e}")))?;
    Ok(())
}

pub fn cdc_disable_table(
    conn: &Connection,
    schema: &str,
    table: &str,
    capture_instance: &str,
) -> Result<(), SqlError> {
    if let Some(meta) = find_table(conn, schema, table)? {
        let oid = meta.object_id;
        let _ = conn.execute_batch(&format!(
            "DROP TRIGGER IF EXISTS __cdc_tr_ai_{oid}; DROP TRIGGER IF EXISTS __cdc_tr_au_{oid}; DROP TRIGGER IF EXISTS __cdc_tr_ad_{oid};"
        ));
    }
    let ci_row: Option<(String, i64)> = conn
        .query_row(
            "SELECT ct_table_phys, ct_object_id FROM __sys_cdc_tables WHERE capture_instance = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![capture_instance],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if let Some((ct_phys, ct_oid)) = ci_row {
        let _ = conn.execute_batch(&format!("DROP TABLE IF EXISTS {};", sqlite_ident(&ct_phys)));
        let _ = conn.execute("DELETE FROM __sys_columns WHERE object_id = ?1", params![ct_oid]);
        let _ = conn.execute("DELETE FROM __sys_tables WHERE object_id = ?1", params![ct_oid]);
        conn.execute(
            "DELETE FROM __sys_cdc_tables WHERE capture_instance = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![capture_instance],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub fn lookup_cdc_capture_instance(
    conn: &Connection,
    capture_instance: &str,
) -> Result<Option<(String, i64)>, SqlError> {
    conn.query_row(
        "SELECT ct_table_phys, ct_object_id FROM __sys_cdc_tables WHERE capture_instance = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
        params![capture_instance],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(|e| SqlError::internal(e.to_string()))
}

pub fn register_ct_cdc_functions(conn: &Connection) -> rusqlite::Result<()> {
    use rusqlite::functions::FunctionFlags;

    conn.create_scalar_function(
        "tsql_cdc_lsn",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let seq: i64 = ctx.get(0)?;
            Ok(Value::Blob(encode_lsn(seq)))
        },
    )?;

    // Connection-aware scalar functions querying __sys_ct_state / __sys_cdc_state.
    // Note: rusqlite scalar functions don't directly receive &Connection inside the closure,
    // so CT/CDC version functions are lowered cleanly to inline SQLite scalar subqueries in pockettsql-binder,
    // while `tsql_cdc_lsn(seq)` converts trigger integer sequence numbers into 10-byte BINARY(10) LSNs.
    Ok(())
}

pub fn cdc_set_retention_minutes(conn: &Connection, retention_minutes: i64) -> Result<(), SqlError> {
    conn.execute(
        "UPDATE __sys_cdc_state SET retention_minutes = ?1 WHERE id = 1",
        params![retention_minutes.max(0)],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

/// Prune expired Change Tracking and CDC rows according to retention policies.
/// Returns `(ct_rows_deleted, cdc_rows_deleted)`.
pub fn prune_expired_retention(
    conn: &Connection,
    now_utc_ms: i64,
) -> Result<(usize, usize), SqlError> {
    let mut ct_deleted = 0usize;
    let mut cdc_deleted = 0usize;

    let ct_cfg: Option<(i64, i64, i64, i64)> = conn
        .query_row(
            "SELECT enabled, COALESCE(retention_minutes, COALESCE(retention_hours, 48) * 60), COALESCE(auto_cleanup, 1), current_version FROM __sys_ct_state WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if let Some((enabled, ret_mins, auto_cleanup, cur_ver)) = ct_cfg
        && enabled != 0
        && auto_cleanup != 0
    {
        let cutoff_ms = now_utc_ms - ret_mins.saturating_mul(60_000);
        let max_pruned_ver: Option<i64> = conn
            .query_row(
                "SELECT MAX(change_version) FROM __sys_ct_changes WHERE created_at_utc_ms > 0 AND created_at_utc_ms < ?1",
                params![cutoff_ms],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        ct_deleted = conn
            .execute(
                "DELETE FROM __sys_ct_changes WHERE created_at_utc_ms > 0 AND created_at_utc_ms < ?1",
                params![cutoff_ms],
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if let Some(pruned_ver) = max_pruned_ver {
            let new_min = (pruned_ver + 1).min(cur_ver);
            let _ = conn.execute(
                "UPDATE __sys_ct_state SET min_valid_version = MAX(min_valid_version, ?1) WHERE id = 1",
                params![new_min],
            );
            let _ = conn.execute(
                "UPDATE __sys_ct_tables SET min_valid_version = MAX(min_valid_version, ?1)",
                params![new_min],
            );
        }
    }

    let cdc_cfg: Option<(i64, i64)> = conn
        .query_row(
            "SELECT enabled, COALESCE(retention_minutes, 4320) FROM __sys_cdc_state WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if let Some((enabled, ret_mins)) = cdc_cfg
        && enabled != 0
    {
        let cutoff_ms = now_utc_ms - ret_mins.saturating_mul(60_000);
        let mut expired_lsns = Vec::new();
        if let Ok(mut st) = conn.prepare(
            "SELECT lsn FROM __sys_cdc_lsn_time_mapping WHERE created_at_utc_ms > 0 AND created_at_utc_ms < ?1",
        ) && let Ok(mut rows) = st.query(params![cutoff_ms])
        {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(lsn) = r.get::<_, Vec<u8>>(0) {
                    expired_lsns.push(lsn);
                }
            }
        }
        if !expired_lsns.is_empty() {
            let mut ct_tables = Vec::new();
            if let Ok(mut st) = conn.prepare("SELECT ct_table_phys FROM __sys_cdc_tables")
                && let Ok(mut rows) = st.query([])
            {
                while let Ok(Some(r)) = rows.next() {
                    if let Ok(p) = r.get::<_, String>(0) {
                        ct_tables.push(p);
                    }
                }
            }
            for phys in ct_tables {
                for lsn in &expired_lsns {
                    let q = format!(
                        "DELETE FROM {} WHERE \"__$start_lsn\" = ?1",
                        sqlite_ident(&phys)
                    );
                    cdc_deleted += conn.execute(&q, params![lsn]).unwrap_or(0);
                }
            }
            for lsn in &expired_lsns {
                let _ = conn.execute(
                    "DELETE FROM __sys_cdc_lsn_time_mapping WHERE lsn = ?1",
                    params![lsn],
                );
            }
        }
    }

    Ok((ct_deleted, cdc_deleted))
}
