//! Change tracking. Triggers of the storage write each changed row to
//! `__sys_ct_changes`. All changes of one transaction have one version, and
//! nobody sees the changes of a transaction that is still open.
use rusqlite::{Connection, OptionalExtension, params};
use std::sync::OnceLock;

use crate::schema::{ColumnCatalogMeta, TableMeta, find_table};
use pockettsql_types::collation::Name;
use pockettsql_types::{SqlError, sqlite_ident};

fn storage_error(e: rusqlite::Error) -> SqlError {
    SqlError::internal(e.to_string())
}

/// Names a transaction. The number alone starts again with each process.
pub fn transaction_name(id: i64) -> String {
    static PROCESS: OnceLock<String> = OnceLock::new();
    format!("{}:{id}", PROCESS.get_or_init(|| uuid::Uuid::new_v4().simple().to_string()))
}

/// The last version that a statement of this transaction sees.
pub const VISIBLE_VERSION: &str =
    "(SELECT current_version - (writer IS tsql_ct_writer() AND tsql_ct_open()) FROM __sys_ct_state WHERE id = 1 AND enabled = 1)";

pub fn set_database_change_tracking_options(
    conn: &Connection,
    database: &str,
    enabled: Option<bool>,
    retention_minutes: Option<i64>,
    auto_cleanup: Option<bool>,
) -> Result<(), SqlError> {
    let failed = |number, state, message| Err(SqlError::new(number, 16, state, message)
        .followed_by(SqlError::new(5069, 16, 1, "ALTER DATABASE statement failed.")));
    let (active, tables): (bool, bool) = conn.query_row(
        "SELECT COALESCE((SELECT enabled FROM __sys_ct_state WHERE id = 1), 0), EXISTS(SELECT 1 FROM __sys_ct_tables)",
        [], |r| Ok((r.get(0)?, r.get(1)?))).map_err(storage_error)?;
    match enabled {
        Some(true) if active => return failed(5088, 1, format!("Change tracking is already enabled for database '{database}'.")),
        Some(false) | None if !active => return failed(5089, if enabled.is_none() { 2 } else { 1 }, format!(
            "Change tracking is disabled for database '{database}'. Change tracking must be enabled on a database to modify change tracking settings.")),
        Some(false) if tables => return failed(22115, 1, format!(
            "Change tracking is enabled for one or more tables in database '{database}'. Disable change tracking on each table before disabling it for the database. Use the sys.change_tracking_tables catalog view to obtain a list of tables for which change tracking is enabled.")),
        _ => {}
    }
    let val = i64::from(enabled.unwrap_or(true));
    conn.execute(
        "INSERT OR IGNORE INTO __sys_ct_state (id, enabled, current_version, min_valid_version) VALUES (1, 0, 0, 0)",
        [],
    )
    .map_err(storage_error)?;
    conn.execute(
        "UPDATE __sys_ct_state SET enabled = ?1 WHERE id = 1",
        params![val],
    )
    .map_err(storage_error)?;
    if let Some(mins) = retention_minutes {
        conn.execute(
            "UPDATE __sys_ct_state SET retention_minutes = ?1, retention_hours = ?2 WHERE id = 1",
            params![mins.max(0), (mins.max(0) + 59) / 60],
        )
        .map_err(storage_error)?;
    }
    if let Some(ac) = auto_cleanup {
        conn.execute(
            "UPDATE __sys_ct_state SET auto_cleanup = ?1 WHERE id = 1",
            params![if ac { 1i64 } else { 0i64 }],
        )
        .map_err(storage_error)?;
    }
    Ok(())
}

/// The columns of the primary key in the order of its index.
pub fn key_columns<'a>(conn: &Connection, meta: &'a TableMeta) -> Result<Vec<&'a ColumnCatalogMeta>, SqlError> {
    let names: Option<String> = conn.query_row(
        "SELECT columns_json FROM __sys_indexes WHERE object_id = ?1 AND is_primary_key = 1",
        [meta.object_id], |r| r.get(0)).optional().map_err(storage_error)?;
    Ok(names.iter().flat_map(|names| names.split(','))
        .filter_map(|name| meta.columns.iter().find(|c| c.name.same_name(name))).collect())
}

fn on_table(number: i32, text: &str, table: &str) -> SqlError {
    SqlError::new(number, 16, 1, text.replace('%', table))
}

pub fn enable_table_change_tracking(
    conn: &Connection, database: &str, meta: &TableMeta, track_columns_updated: bool,
) -> Result<(), SqlError> {
    let enabled: bool = conn.query_row("SELECT COALESCE((SELECT enabled FROM __sys_ct_state WHERE id = 1), 0)", [], |r| r.get(0))
        .map_err(storage_error)?;
    if !enabled {
        return Err(on_table(1718, &format!(
            "Change tracking must be enabled on database '{database}' before it can be enabled on table '%'."), &meta.table_name));
    }
    if is_tracked(conn, meta.object_id)? {
        return Err(on_table(4996, "Change tracking is already enabled for table '%'.", &meta.table_name));
    }
    if key_columns(conn, meta)?.is_empty() {
        return Err(on_table(4997, concat!("Cannot enable change tracking on table '%'. ",
            "Change tracking requires a primary key on the table. ",
            "Create a primary key on the table before enabling change tracking."), &meta.table_name));
    }
    conn.execute(
        "INSERT INTO __sys_ct_tables (object_id, schema_name, table_name, track_columns_updated) VALUES (?1, ?2, ?3, ?4)",
        params![meta.object_id, meta.schema_name, meta.table_name, track_columns_updated]).map_err(storage_error)?;
    restart_table_change_tracking(conn, meta.object_id)?;
    install_triggers(conn, meta)
}

pub fn is_tracked(conn: &Connection, object_id: i64) -> Result<bool, SqlError> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM __sys_ct_tables WHERE object_id = ?1)", [object_id], |r| r.get(0)).map_err(storage_error)
}

/// Forget the changes of a table, like TRUNCATE TABLE does.
pub fn restart_table_change_tracking(conn: &Connection, object_id: i64) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_ct_changes WHERE object_id = ?1", [object_id]).map_err(storage_error)?;
    conn.execute(&format!(
        "UPDATE __sys_ct_tables SET min_valid_version = {VISIBLE_VERSION}, begin_version = {VISIBLE_VERSION} WHERE object_id = ?1"),
        [object_id]).map(drop).map_err(storage_error)
}

pub fn last_change(conn: &Connection) -> Result<i64, SqlError> {
    conn.query_row("SELECT COALESCE(MAX(change_seq), 0) FROM __sys_ct_changes", [], |r| r.get(0)).map_err(storage_error)
}

/// An UPDATE that swaps keys gives a row another key for a moment. Take the
/// records of these keys after the change `since`.
pub fn take_new_keys(conn: &Connection, object_id: i64, since: i64) -> Result<Vec<String>, SqlError> {
    conn.prepare("DELETE FROM __sys_ct_changes WHERE object_id = ?1 AND change_seq > ?2 AND operation = 'I' RETURNING pk_json")
        .and_then(|mut stmt| stmt.query_map([object_id, since], |r| r.get(0))?.collect()).map_err(storage_error)
}

pub fn forget_keys(conn: &Connection, object_id: i64, since: i64, keys: &[String]) -> Result<(), SqlError> {
    for key in keys {
        conn.execute("DELETE FROM __sys_ct_changes WHERE object_id = ?1 AND change_seq > ?2 AND operation = 'D' AND pk_json = ?3",
            params![object_id, since, key]).map_err(storage_error)?;
    }
    Ok(())
}

fn drop_triggers(conn: &Connection, object_id: i64) -> Result<(), SqlError> {
    let names = conn.prepare("SELECT name FROM main.sqlite_master WHERE type = 'trigger' AND (name GLOB ?1 OR name GLOB ?2)")
        .and_then(|mut stmt| stmt.query_map(
            [format!("__pql_ct_{object_id}_*"), format!("__ct_tr_a[iud]_{object_id}")], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>())
        .map_err(storage_error)?;
    for name in names {
        conn.execute_batch(&format!("DROP TRIGGER main.{}", sqlite_ident(&name))).map_err(storage_error)?;
    }
    Ok(())
}

fn install_triggers(conn: &Connection, meta: &TableMeta) -> Result<(), SqlError> {
    let oid = meta.object_id;
    let tracks_columns: bool = conn.query_row(
        "SELECT track_columns_updated FROM __sys_ct_tables WHERE object_id = ?1", [oid], |r| r.get(0)).map_err(storage_error)?;
    let table = sqlite_ident(&meta.physical_name);
    let keys = key_columns(conn, meta)?;
    let key = |row: &str| format!("json_array({})", keys.iter()
        .map(|c| format!("tsql_apply_pack({row}.{})", sqlite_ident(&c.name))).collect::<Vec<_>>().join(", "));
    let ids = keys.iter().map(|c| c.column_id.to_string()).collect::<Vec<_>>().join(", ");
    let next = "UPDATE __sys_ct_state SET current_version = current_version + 1, writer = tsql_ct_writer()
                WHERE id = 1 AND writer IS NOT tsql_ct_writer();";
    let log = |operation: char, row: &str, columns: &str, condition: &str| format!(
        "INSERT INTO __sys_ct_changes(change_version, object_id, operation, pk_json, changed_cols, context, created_at_utc_ms)
         SELECT current_version, {oid}, '{operation}', {}, {columns}, tsql_ct_context(),
                CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)
         FROM __sys_ct_state WHERE id = 1{condition};", key(row));
    let written = format!("SELECT column_id FROM __sys_ct_written WHERE object_id = {oid}");
    let moved = format!("EXISTS({written} AND column_id IN ({ids}))");
    // An UPDATE of all columns behaves like one that does not know its columns.
    let columns = if tracks_columns {
        format!("(SELECT CASE WHEN COUNT(*) < {} THEN group_concat(column_id) END FROM ({written} ORDER BY column_id))",
            meta.columns.len() - keys.len())
    } else {
        "NULL".to_owned()
    };
    let mut sql = format!(
        "CREATE TRIGGER main.\"__pql_ct_{oid}_i\" AFTER INSERT ON {table} BEGIN {next} {} END;
         CREATE TRIGGER main.\"__pql_ct_{oid}_d\" AFTER DELETE ON {table} BEGIN {next} {} END;
         CREATE TRIGGER main.\"__pql_ct_{oid}_u\" AFTER UPDATE ON {table} BEGIN {next} {} {} {}
             DELETE FROM __sys_ct_written WHERE object_id = {oid}; END;",
        log('I', "NEW", "NULL", ""), log('D', "OLD", "NULL", ""),
        log('U', "NEW", &columns, &format!(" AND NOT {moved}")),
        log('D', "OLD", "NULL", &format!(" AND {moved}")), log('I', "NEW", "NULL", &format!(" AND {moved}")));
    for column in meta.columns.iter().filter(|c| !c.is_computed && (tracks_columns || keys.iter().any(|k| k.column_id == c.column_id))) {
        sql.push_str(&format!(
            "CREATE TRIGGER main.\"__pql_ct_{oid}_c{0}\" BEFORE UPDATE OF {1} ON {table} BEGIN
             INSERT OR IGNORE INTO __sys_ct_written VALUES({oid}, {0}); END;", column.column_id, sqlite_ident(&column.name)));
    }
    conn.execute_batch(&sql).map_err(storage_error)
}

/// The triggers name the columns, so a new definition needs new ones.
pub fn refresh_table_change_tracking(conn: &Connection, meta: &TableMeta) -> Result<(), SqlError> {
    if is_tracked(conn, meta.object_id)? {
        drop_triggers(conn, meta.object_id)?;
        install_triggers(conn, meta)?;
    }
    Ok(())
}

pub fn disable_table_change_tracking(conn: &Connection, meta: &TableMeta) -> Result<(), SqlError> {
    if !is_tracked(conn, meta.object_id)? {
        return Err(on_table(4998, "Change tracking is not enabled on table '%'.", &meta.table_name));
    }
    forget_table_change_tracking(conn, meta.object_id)
}

pub fn forget_table_change_tracking(conn: &Connection, object_id: i64) -> Result<(), SqlError> {
    drop_triggers(conn, object_id)?;
    for table in ["__sys_ct_changes", "__sys_ct_tables"] {
        conn.execute(&format!("DELETE FROM {table} WHERE object_id = ?1"), [object_id]).map_err(storage_error)?;
    }
    Ok(())
}

/// Deletes the changes that are older than the retention of the database.
pub(crate) fn delete_expired(conn: &Connection, now_utc_ms: i64) -> Result<usize, SqlError> {
    let mut ct_deleted = 0usize;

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
    Ok(ct_deleted)
}

/// Older versions gave each row its own version. Such a table starts again,
/// and its clients see from the minimum version that they need all rows.
pub(crate) fn upgrade(conn: &Connection) -> Result<(), SqlError> {
    let tables = conn.prepare(
        "SELECT schema_name, table_name, object_id FROM __sys_ct_tables t
         WHERE EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'trigger' AND name = '__ct_tr_ai_' || t.object_id)")
        .and_then(|mut stmt| stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?
            .collect::<Result<Vec<_>, _>>()).map_err(storage_error)?;
    for (schema, table, object_id) in tables {
        drop_triggers(conn, object_id)?;
        let Some(meta) = find_table(conn, &schema, &table)?.filter(|meta| meta.object_id == object_id) else { continue };
        if key_columns(conn, &meta)?.is_empty() {
            forget_table_change_tracking(conn, object_id)?;
            continue;
        }
        conn.execute("DELETE FROM __sys_ct_changes WHERE object_id = ?1", [object_id]).map_err(storage_error)?;
        conn.execute("UPDATE __sys_ct_tables SET min_valid_version = (SELECT current_version FROM __sys_ct_state WHERE id = 1),
                      begin_version = (SELECT current_version FROM __sys_ct_state WHERE id = 1) WHERE object_id = ?1", [object_id]).map_err(storage_error)?;
        install_triggers(conn, &meta)?;
    }
    Ok(())
}
