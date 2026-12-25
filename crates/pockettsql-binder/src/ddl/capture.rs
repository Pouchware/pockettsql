//! What DDL means for the capture instances of a table.
use pockettsql_catalog::change_capture::{self, Capture};
use pockettsql_types::collation::Name;

use super::*;

fn failed(e: rusqlite::Error) -> SqlError {
    SqlError::internal(e.to_string())
}

fn metadata(conn: &Connection, name: &str) -> Result<Option<String>, SqlError> {
    Ok(find_table(conn, "cdc", name)?.map(|table| sqlite_table_ref(&table.physical_name)))
}

/// Removes a capture instance with its table, functions and metadata.
pub fn drop_capture(conn: &Connection, capture: &Capture) -> Result<(), SqlError> {
    change_capture::forget_capture(conn, capture)?;
    for kind in ["all", "net"] {
        pockettsql_catalog::schema::drop_module(conn, "cdc", &format!("fn_cdc_get_{kind}_changes_{}", capture.instance), "IF", true)?;
    }
    execute_drop_table(conn, &ObjectName::from(vec!["cdc".into(), format!("{}_CT", capture.instance)]), true)?;
    for name in ["change_tables", "captured_columns", "index_columns", "ddl_history"] {
        if let Some(table) = metadata(conn, name)? {
            conn.execute(&format!("DELETE FROM {table} WHERE object_id = ?1"), [capture.object_id]).map_err(failed)?;
        }
    }
    conn.execute("DELETE FROM main.__sys_shipped WHERE object_id = ?1", [capture.object_id]).map(drop).map_err(failed)
}

/// DROP TABLE of a source table or of a change table.
pub(super) fn before_drop(conn: &Connection, meta: &TableMeta, shown: &str) -> Result<(), SqlError> {
    if change_capture::is_change_table(conn, meta.object_id)? {
        return Err(SqlError::new(3764, 16, 1, format!(
            "Cannot drop the table '{shown}' because it is being used for Change Data Capture.")));
    }
    for capture in change_capture::captures(conn, Some(meta.object_id))? {
        drop_capture(conn, &capture)?;
    }
    Ok(())
}

/// The error for an index that a capture instance needs. It comes from a trigger, which ends the transaction.
pub(super) fn require_free_index(conn: &Connection, meta: &TableMeta, index: &str, constraint: bool) -> Result<(), SqlError> {
    let used = change_capture::captures(conn, Some(meta.object_id))?.into_iter()
        .any(|capture| capture.index.is_some_and(|name| name.same_name(index)));
    if !used {
        return Ok(());
    }
    let table = format!("[{}].[{}]", meta.schema_name, meta.table_name);
    let mut error = if constraint {
        SqlError::new(22979, 16, 1, format!(
            "The unique index '{index}' on table '{table}' is used by Change Data Capture. The constraint using this index cannot be dropped or disabled."))
    } else {
        SqlError::new(22983, 16, 1, format!(
            "The unique index '{index}' on source table '{table}' is used by Change Data Capture. To alter or drop the index, you must first disable Change Data Capture on the table."))
    }.followed_by(SqlError::new(3609, 16, 2, "The transaction ended in the trigger. The batch has been aborted."));
    error.aborts_batch = true;
    Err(error)
}

/// ALTER TABLE has changed a captured table.
pub(super) fn after_alter(conn: &Connection, stmt: &AlterTableStmt, meta: &TableMeta, database: &str, compatibility: i32) -> Result<(), SqlError> {
    let captures = change_capture::captures(conn, Some(meta.object_id))?;
    if captures.is_empty() {
        return Ok(());
    }
    let columns = stmt.actions.iter().any(|action| matches!(action,
        AlterTableAction::AddColumn(_) | AlterTableAction::AlterColumn(_) | AlterTableAction::DropColumn { .. }));
    if columns {
        let lsn = change_capture::encode_lsn(change_capture::next_lsn(conn, 1)?);
        for capture in &captures {
            let mut required = false;
            for action in &stmt.actions {
                let AlterTableAction::AlterColumn(column) = action else { continue };
                if !capture.columns.iter().any(|c| c.source.is_some() && c.name.same_name(&column.name)) {
                    continue;
                }
                required = true;
                let mut column = column.clone();
                column.nullable = Some(true);
                if column.sql_type == SqlType::RowVersion {
                    column.sql_type = SqlType::Binary(8);
                }
                let change = AlterTableStmt {
                    name: ObjectName::from(vec!["cdc".into(), format!("{}_CT", capture.instance)]),
                    actions: vec![AlterTableAction::AlterColumn(column)], text: String::new(),
                };
                alter_index::alter_table_inner(conn, &change, database, compatibility, true)?;
            }
            if let Some(history) = metadata(conn, "ddl_history")? {
                conn.execute(&format!(
                    "INSERT INTO {history}(source_object_id, object_id, required_column_update, ddl_command, ddl_lsn, ddl_time)
                     VALUES (?1, ?2, ?3, ?4, ?5, tsql_getdate())"),
                    params![meta.object_id, capture.object_id, required, stmt.text, lsn]).map_err(failed)?;
            }
        }
    }
    change_capture::refresh(conn, meta)
}
