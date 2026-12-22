//! Earlier versions stored a datetime2 literal with the digits of its scale and
//! a parameter without trailing zeros, so equal values did not compare equal.
use pockettsql_types::{SqlError, SqlType, sqlite_ident};
use rusqlite::Connection;
use rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER as TRIGGERS;

/// `PRAGMA user_version` of a database that has one text form per timestamp.
const ONE_FORM: i64 = 1;
/// The version whose indexes have the measured order of characters.
const MEASURED_ORDER: i64 = 2;
const VERSION: i64 = MEASURED_ORDER;

fn version(conn: &Connection) -> Result<i64, SqlError> {
    conn.query_row("PRAGMA main.user_version", [], |r| r.get(0)).map_err(storage)
}

/// Earlier versions sorted text by code points. Build its indexes again before
/// any other step reads them.
pub(super) fn rebuild_indexes(conn: &Connection) -> Result<(), SqlError> {
    if version(conn)? >= MEASURED_ORDER {
        return Ok(());
    }
    conn.execute_batch("REINDEX").map_err(storage)
}

fn storage(e: rusqlite::Error) -> SqlError {
    SqlError::internal(e.to_string())
}

pub(super) fn upgrade(conn: &Connection) -> Result<(), SqlError> {
    let version = version(conn)?;
    if version >= VERSION {
        return Ok(());
    }
    if version < ONE_FORM {
        normalize_all(conn)?;
    }
    conn.execute_batch(&format!("PRAGMA main.user_version={VERSION}")).map_err(storage)
}

fn normalize_all(conn: &Connection) -> Result<(), SqlError> {
    let columns = conn
        .prepare(
            "SELECT t.physical_name,c.name FROM __sys_tables t
             JOIN __sys_columns c ON c.object_id=t.object_id
             JOIN main.sqlite_master m ON m.type='table' AND m.name=t.physical_name
             WHERE t.is_user_table=1 AND c.is_computed=0 AND c.encryption_type IS NULL
               AND c.system_type_id IN (?1,?2)",
        )
        .and_then(|mut stmt| {
            stmt.query_map(
                [SqlType::DateTime2(7).system_type_id(), SqlType::SmallDateTime.system_type_id()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(storage)?;
    // The values stay equal, so no trigger may see a change.
    let enabled = conn.db_config(TRIGGERS).map_err(storage)?;
    conn.set_db_config(TRIGGERS, false).map_err(storage)?;
    let result = columns.iter().try_for_each(|(table, column)| normalize(conn, table, column));
    conn.set_db_config(TRIGGERS, enabled).map_err(storage)?;
    result
}

fn normalize(conn: &Connection, table: &str, column: &str) -> Result<(), SqlError> {
    let (table, c) = (sqlite_ident(table), sqlite_ident(column));
    // Keep at least three digits and no other trailing zero. Two spellings of
    // one unique key cannot both change, so the second one stays as it is.
    conn.execute(
        &format!(
            "UPDATE OR IGNORE main.{table} SET {c} = CASE
                WHEN length({c}) = 19 THEN {c} || '.000'
                WHEN length({c}) < 23 THEN substr({c} || '00', 1, 23)
                ELSE substr({c}, 1, 23) || rtrim(substr({c}, 24), '0') END
             WHERE typeof({c}) = 'text' AND (length({c}) IN (19, 21, 22)
                OR (length({c}) BETWEEN 24 AND 27 AND {c} LIKE '%0'))"
        ),
        [],
    )
    .map(|_| ())
    .map_err(storage)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_timestamp_gets_one_text() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, d TEXT, n INTEGER DEFAULT 0);
             CREATE TRIGGER tr AFTER UPDATE ON t BEGIN UPDATE t SET n=n+1 WHERE id=NEW.id; END;
             INSERT INTO t(d) VALUES('2024-01-01 10:00:01'),('2024-01-01 10:00:01.5'),
                ('2024-01-01 10:00:01.12'),('2024-01-01 10:00:01.120'),('2024-01-01 10:00:01.1234000'),
                ('2024-01-01 10:00:01.1200000'),('2024-01-01 10:00:01.1234567'),(NULL);",
        )
        .unwrap();
        normalize(&conn, "t", "d").unwrap();
        let texts = conn
            .prepare("SELECT substr(d, 21) FROM t WHERE d IS NOT NULL ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(texts, ["000", "500", "120", "120", "1234", "120", "1234567"]);
    }
}
