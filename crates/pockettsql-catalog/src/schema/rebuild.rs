//! Transactional physical table rebuild shared by schema upgrades and ALTER.
use pockettsql_types::{SqlError, split_top_level_csv, sqlite_ident};
use rusqlite::{Connection, params};

fn storage_error(e: rusqlite::Error) -> SqlError {
    let message = e.to_string();
    SqlError::from_storage_function(&message).unwrap_or_else(|| SqlError::internal(message))
}

// sqlite_master omits the schema on stored index and trigger definitions.
// SQLite resolves their target table from the schema of the object name.
pub(super) fn qualify_object(schema: &str, sql: &str) -> Result<String, SqlError> {
    if schema == "main" {
        return Ok(sql.to_owned());
    }
    for prefix in ["CREATE UNIQUE INDEX ", "CREATE INDEX ", "CREATE TRIGGER "] {
        if let Some(rest) = sql.strip_prefix(prefix) {
            return Ok(format!("{prefix}{}.{rest}", sqlite_ident(schema)));
        }
    }
    Err(SqlError::internal("Cannot qualify stored schema object."))
}

pub trait TableCopy {
    /// An added column may hide a physical rowid alias in the destination.
    fn added_column(&self) -> Option<&str> {
        None
    }

    fn copy_rows(
        &self,
        conn: &Connection,
        original: &str,
        staging: &str,
        columns: &[String],
        projection: &str,
    ) -> Result<(), SqlError>;
}

pub fn table_clauses(conn: &Connection, phys: &str) -> Result<Vec<String>, SqlError> {
    let (db_prefix, bare_phys) = match phys.split_once('.') {
        Some((s, b)) => (s, b),
        None => ("main", phys),
    };
    let db_master = format!("{}.sqlite_master", sqlite_ident(db_prefix));
    let create_sql: String = conn
        .query_row(
            &format!(
                "SELECT sql FROM {db_master} WHERE type = 'table' AND name = ?1 COLLATE NOCASE"
            ),
            [bare_phys],
            |r| r.get(0),
        )
        .map_err(storage_error)?;
    // A quoted table name may itself contain parentheses.
    let definition = create_sql
        .strip_prefix("CREATE TABLE ")
        .and_then(|s| s.trim_start().strip_prefix(&sqlite_ident(bare_phys)))
        .unwrap_or(create_sql.as_str());
    let create_sql = definition;
    let open_p = create_sql
        .find('(')
        .ok_or_else(|| SqlError::internal("Missing table definition."))?;
    let close_p = create_sql
        .rfind(')')
        .filter(|n| *n > open_p)
        .ok_or_else(|| SqlError::internal("Malformed table definition."))?;
    if !create_sql[close_p + 1..].trim().is_empty() {
        return Err(SqlError::internal(
            "Cannot safely rebuild a table with storage options.",
        ));
    }
    Ok(split_top_level_csv(&create_sql[open_p + 1..close_p])
        .into_iter()
        .map(str::to_owned)
        .collect())
}

/// Call inside the transaction that publishes the new catalog. Any error
/// requires rollback, including failures recreating indexes or triggers.
pub fn rebuild_table(
    conn: &Connection,
    phys: &str,
    kept: &[String],
    rewrite: Option<&dyn TableCopy>,
) -> Result<(), SqlError> {
    rebuild_inner(conn, phys, kept, rewrite, false)
}

// Only catalog initialization owns an isolated connection and checks all
// foreign keys before publishing the schema. ALTER must keep its guard.
pub(super) fn rebuild_for_upgrade(
    conn: &Connection,
    phys: &str,
    kept: &[String],
) -> Result<(), SqlError> {
    use rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY as FKEY;
    let enabled = conn.db_config(FKEY).map_err(storage_error)?;
    if enabled && conn.set_db_config(FKEY, false).map_err(storage_error)? {
        return Err(SqlError::internal(
            "Cannot suspend cascades during catalog upgrade.",
        ));
    }
    let result = rebuild_inner(conn, phys, kept, None, true);
    if enabled && !conn.set_db_config(FKEY, true).map_err(storage_error)? {
        return Err(SqlError::internal(
            "Cannot restore foreign key enforcement.",
        ));
    }
    result
}

fn rebuild_inner(
    conn: &Connection,
    phys: &str,
    kept: &[String],
    rewrite: Option<&dyn TableCopy>,
    upgrade: bool,
) -> Result<(), SqlError> {
    if conn.is_autocommit() {
        return Err(SqlError::internal(
            "Table rebuild requires a schema transaction.",
        ));
    }
    let (db_prefix, bare_phys) = phys.split_once('.').unwrap_or(("main", phys));
    let db_master = format!("{}.sqlite_master", sqlite_ident(db_prefix));
    // SQLite DROP TABLE can fire cascading deletes even with deferred FKs.
    // Do not rebuild a referenced table until that operation is safe.
    let referenced = !upgrade && conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM {db_master} t JOIN pragma_foreign_key_list(t.name, ?1) fk
                  WHERE t.type = 'table' AND fk.\"table\" = ?2 COLLATE NOCASE)"),
        params![db_prefix, bare_phys], |r| r.get(0)
    ).map_err(storage_error)?;
    if referenced || (!upgrade && db_prefix != "main") {
        return Err(SqlError::internal(
            "Cannot safely rebuild a referenced or attached table.",
        ));
    }
    let mut objects = conn.prepare(&format!(
        "SELECT sql FROM {db_master} WHERE type IN ('index','trigger') AND tbl_name = ?1 COLLATE NOCASE AND sql IS NOT NULL ORDER BY rowid"
    )).map_err(storage_error)?;
    let definitions = objects
        .query_map([bare_phys], |r| r.get::<_, String>(0))
        .map_err(storage_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage_error)?;
    // table_xinfo column five is PK ordinal. Only the hidden flag excludes
    // generated columns from the INSERT projection.
    let mut info = conn
        .prepare("SELECT name,hidden FROM pragma_table_xinfo(?1, ?2) ORDER BY cid")
        .map_err(storage_error)?;
    let all = info
        .query_map(params![bare_phys, db_prefix], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i32>(1)?))
        })
        .map_err(storage_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage_error)?;
    let rowid = super::storage_rowid(
        all.iter().map(|(n, _)| n.as_str()).chain(rewrite.and_then(TableCopy::added_column)),
    )?;
    let mut columns = all
        .into_iter()
        .filter_map(|(n, h)| (h == 0).then_some(n))
        .collect::<Vec<_>>();
    if columns.is_empty() {
        return Err(SqlError::internal("No writable columns for table rebuild."));
    }
    columns.push(rowid.to_owned());
    let projection = columns
        .iter()
        .map(|c| sqlite_ident(c))
        .collect::<Vec<_>>()
        .join(", ");
    let db = sqlite_ident(db_prefix);
    let high_water: Option<i64> = if conn
        .query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {db_master} WHERE name='sqlite_sequence')"),
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(storage_error)?
    {
        conn.query_row(
            &format!("SELECT MAX(seq) FROM {db}.sqlite_sequence WHERE name=?1"),
            [bare_phys],
            |r| r.get(0),
        )
        .map_err(storage_error)?
    } else {
        None
    };
    let nonce: String = conn
        .query_row("SELECT hex(randomblob(16))", [], |r| r.get(0))
        .map_err(storage_error)?;
    let staging = format!("{db}.{}", sqlite_ident(&format!("__pql_rebuild_{nonce}")));
    let original = format!("{db}.{}", sqlite_ident(bare_phys));
    let legacy: bool = conn
        .query_row("PRAGMA legacy_alter_table", [], |r| r.get(0))
        .map_err(storage_error)?;
    conn.execute_batch("PRAGMA legacy_alter_table = ON")
        .map_err(storage_error)?;
    let result = (|| {
        conn.execute(&format!("CREATE TABLE {staging} ({})", kept.join(", ")), [])
            .map_err(storage_error)?;
        if let Some(edit) = rewrite {
            edit.copy_rows(conn, &original, &staging, &columns, &projection)?;
        } else {
            conn.execute_batch(&format!(
                "INSERT INTO {staging} ({projection}) SELECT {projection} FROM {original}"
            ))
            .map_err(storage_error)?;
        }
        conn.execute_batch(&format!(
            "DROP TABLE {original}; ALTER TABLE {staging} RENAME TO {};",
            sqlite_ident(bare_phys)
        ))
        .map_err(storage_error)?;
        if let Some(seq) = high_water {
            let changed = conn
                .execute(
                    &format!("UPDATE {db}.sqlite_sequence SET seq=max(seq,?1) WHERE name=?2"),
                    params![seq, bare_phys],
                )
                .map_err(storage_error)?;
            if changed == 0 {
                conn.execute(
                    &format!("INSERT INTO {db}.sqlite_sequence(name,seq) VALUES(?1,?2)"),
                    params![bare_phys, seq],
                )
                .map_err(storage_error)?;
            }
        }
        for sql in definitions {
            let sql = qualify_object(db_prefix, &sql)?;
            conn.execute(&sql, []).map_err(storage_error)?;
        }
        Ok(())
    })();
    conn.pragma_update(None, "legacy_alter_table", legacy)
        .map_err(storage_error)?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY as FKEY;

    #[test]
    fn catalog_copy_restores_foreign_keys_even_after_unique_failure() {
        for enabled in [false, true] {
            for duplicate in [false, true] {
                let mut db = Connection::open_in_memory().unwrap();
                db.set_db_config(FKEY, enabled).unwrap();
                db.execute_batch(
                    "CREATE TABLE parent(id INTEGER PRIMARY KEY AUTOINCREMENT, n INTEGER);
                    CREATE TABLE child(pid INTEGER REFERENCES parent(id) ON DELETE CASCADE);
                    INSERT INTO parent(n) VALUES (7),(7);
                    INSERT INTO child VALUES(1);",
                )
                .unwrap();
                let tx = db.transaction().unwrap();
                let mut clauses = table_clauses(&tx, "parent").unwrap();
                if duplicate {
                    clauses.push("UNIQUE(n)".to_owned());
                }
                assert_eq!(
                    rebuild_for_upgrade(&tx, "parent", &clauses).is_err(),
                    duplicate
                );
                assert_eq!(tx.db_config(FKEY).unwrap(), enabled);
                if duplicate {
                    tx.rollback().unwrap();
                } else {
                    tx.commit().unwrap();
                }
                let pid: i64 = db
                    .query_row("SELECT pid FROM child", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(pid, 1);
                assert_eq!(
                    db.execute("INSERT INTO child VALUES(999)", []).is_err(),
                    enabled
                );
                db.execute("DELETE FROM parent WHERE id=1", []).unwrap();
                let count: i64 = db
                    .query_row("SELECT COUNT(*) FROM child WHERE pid=1", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(count, i64::from(!enabled));
            }
        }
    }
}
