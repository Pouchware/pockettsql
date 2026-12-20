//! Storage triggers assign stamps before logical T-SQL triggers observe a row.
use super::{SqlError, SqlType, find_table};
use rusqlite::{Connection, OptionalExtension};

fn storage(e: rusqlite::Error) -> SqlError {
    SqlError::internal(format!("ROWVERSION storage: {e}"))
}

fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

// Only remove triggers owned by this table. Trigger names are schema-wide.
pub fn remove_rowversion(conn: &Connection, phys: &str, column: &str) -> Result<(), SqlError> {
    for suffix in ["ins", "upd"] {
        let name = format!("__rv_{suffix}_{phys}_{column}");
        let owned: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='trigger' AND name=?1 AND tbl_name=?2)",
            [&name, phys], |r| r.get(0),
        ).map_err(storage)?;
        if owned {
            conn.execute_batch(&format!("DROP TRIGGER main.{}", ident(&name)))
                .map_err(storage)?;
        }
    }
    Ok(())
}

/// A copied token may be ahead of this database (particularly tempdb).
/// Do not let an UPDATE allocate the value it is replacing.
pub fn advance_rowversion(conn: &Connection, temporary: bool, floor: i64) -> Result<(), SqlError> {
    let counter = if temporary {
        "temp.__pql_temp_stamps"
    } else {
        "main.__sys_rowversion_seq"
    };
    let affected = conn
        .execute(
            &format!("UPDATE {counter} SET val=max(val,?1) WHERE id=1"),
            [floor],
        )
        .map_err(storage)?;
    if affected != 1 {
        return Err(SqlError::internal(
            "ROWVERSION counter missing during copy.",
        ));
    }
    Ok(())
}

pub fn install_rowversion(
    conn: &Connection,
    phys: &str,
    column: &str,
    key: &str,
    temporary: bool,
) -> Result<(), SqlError> {
    let table = ident(phys);
    let field = ident(column);
    let (schema, counter) = if temporary {
        conn.execute_batch("CREATE TEMP TABLE IF NOT EXISTS __pql_temp_stamps(id INTEGER PRIMARY KEY, val INTEGER NOT NULL);
            INSERT OR IGNORE INTO temp.__pql_temp_stamps VALUES(1,0);").map_err(storage)?;
        ("temp", "__pql_temp_stamps")
    } else {
        ("main", "__sys_rowversion_seq")
    };
    let next = if temporary {
        "val+1"
    } else {
        "tsql_next_stamp(val,(SELECT domain FROM __sys_rowversion_domain WHERE id=1))"
    };
    // The UPDATE which stores the stamp must not allocate another one.
    for (suffix, event, guard) in [
        ("ins", "INSERT", String::new()),
        ("upd", "UPDATE", format!(" WHEN OLD.{field} IS NEW.{field}")),
    ] {
        let name = format!("__rv_{suffix}_{phys}_{column}");
        let trigger = ident(&name);
        let body = format!("AFTER {event} ON {table}{guard}
            BEGIN
                UPDATE {counter} SET val={next} WHERE id=1 AND val<9223372036854775807;
                SELECT CASE WHEN changes()<>1 THEN RAISE(ABORT,'ROWVERSION counter unavailable or exhausted') END;
                UPDATE {table} SET {field}=tsql_rowversion_bytes((SELECT val FROM {counter} WHERE id=1))
                WHERE {key}=NEW.{key};
            END");
        let existing: Option<String> = conn.query_row(
            &format!("SELECT sql FROM {schema}.sqlite_master WHERE type='trigger' AND name=?1 AND tbl_name=?2"),
            [&name, phys], |row| row.get(0),
        ).optional().map_err(storage)?;
        if let Some(sql) = existing {
            if sql == format!("CREATE TRIGGER {trigger} {body}") {
                continue;
            }
            conn.execute_batch(&format!("DROP TRIGGER {schema}.{trigger}"))
                .map_err(storage)?;
        }
        conn.execute_batch(&format!("CREATE TRIGGER {schema}.{trigger} {body};"))
            .map_err(storage)?;
    }
    Ok(())
}

// Reconcile stored trigger definitions on upgrade. Never renumber existing
// tokens: a client may already be using them as concurrency predicates.
pub(super) fn upgrade(conn: &Connection) -> Result<(), SqlError> {
    let mut stmt = conn
        .prepare(
            "SELECT s.name,t.name,c.name FROM __sys_tables t
        JOIN __sys_schemas s ON s.schema_id=t.schema_id
        JOIN __sys_columns c ON c.object_id=t.object_id
        WHERE t.is_user_table=1 AND c.system_type_id=?1 AND instr(t.physical_name,'.')=0",
        )
        .map_err(storage)?;
    let tables = stmt
        .query_map([SqlType::RowVersion.system_type_id()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(storage)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage)?;
    drop(stmt);
    for (schema, name, column) in tables {
        let meta =
            find_table(conn, &schema, &name)?.ok_or_else(|| SqlError::invalid_object(&name))?;
        install_rowversion(
            conn,
            &meta.physical_name,
            &column,
            meta.storage_rowid()?,
            false,
        )?;
    }
    Ok(())
}
