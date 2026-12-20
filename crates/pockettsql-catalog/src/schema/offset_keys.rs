//! Upgrade legacy wall-clock TEXT keys before opening the database for writes.
use pockettsql_types::{SqlError, SqlType, sqlite_ident};
use rusqlite::Connection;
use std::collections::BTreeMap;

fn storage(e: rusqlite::Error) -> SqlError {
    SqlError::internal(e.to_string())
}

pub(super) fn upgrade(conn: &Connection) -> Result<(), SqlError> {
    let mut tables = BTreeMap::<String, Vec<String>>::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT t.physical_name,c.name FROM __sys_tables t
            JOIN __sys_columns c ON c.object_id=t.object_id
            WHERE t.is_user_table=1 AND c.system_type_id=?1 AND c.encryption_type IS NULL
              AND instr(t.physical_name,'.')=0",
            )
            .map_err(storage)?;
        let mut rows = stmt
            .query([SqlType::DateTimeOffset(7).system_type_id()])
            .map_err(storage)?;
        while let Some(row) = rows.next().map_err(storage)? {
            tables
                .entry(row.get(0).map_err(storage)?)
                .or_default()
                .push(row.get(1).map_err(storage)?);
        }
    }
    let mut rebuilt = false;
    for (table, columns) in tables {
        rebuilt |= upgrade_table(conn, &table, columns).map_err(|e| {
            SqlError::internal(format!(
                "Cannot upgrade datetimeoffset keys on {table}: {}",
                e.message
            ))
        })?;
    }
    // Check after every table has its final collation, including cycles.
    if rebuilt {
        let mut check = conn
            .prepare("PRAGMA main.foreign_key_check")
            .map_err(storage)?;
        let mut rows = check.query([]).map_err(storage)?;
        if let Some(row) = rows.next().map_err(storage)? {
            let child: String = row.get(0).map_err(storage)?;
            let parent: String = row.get(2).map_err(storage)?;
            return Err(SqlError::internal(format!(
                "Foreign key violation after datetimeoffset upgrade from {child} to {parent}."
            )));
        }
    }
    Ok(())
}

fn upgrade_table(conn: &Connection, table: &str, columns: Vec<String>) -> Result<bool, SqlError> {
    let mut clauses = super::table_clauses(conn, table)?;
    let mut changed = false;
    for column in columns {
        let name = sqlite_ident(&column);
        let prefix = format!("{name} TEXT");
        let clause = clauses
            .iter_mut()
            .find(|c| {
                c.strip_prefix(&prefix)
                    .is_some_and(|s| s.is_empty() || s.starts_with(char::is_whitespace))
            })
            .ok_or_else(|| SqlError::internal(format!("Unexpected storage for {name}")))?;
        let mut tail = clause[prefix.len()..].split_whitespace();
        if tail
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("COLLATE"))
        {
            if tail
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case("DateTimeOffset_UTC"))
            {
                continue;
            }
            return Err(SqlError::internal(format!(
                "Unexpected collation for {name}"
            )));
        }
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {name} FROM {} WHERE {name} IS NOT NULL",
                sqlite_ident(table)
            ))
            .map_err(storage)?;
        let mut rows = stmt.query([]).map_err(storage)?;
        while let Some(row) = rows.next().map_err(storage)? {
            let raw: String = row.get(0).map_err(storage)?;
            if crate::tz::parse_datetimeoffset_any(&raw).is_none() {
                return Err(SqlError::internal(format!(
                    "Invalid datetimeoffset in {name}"
                )));
            }
        }
        clause.insert_str(prefix.len(), " COLLATE DateTimeOffset_UTC");
        changed = true;
    }
    if changed {
        super::rebuild::rebuild_for_upgrade(conn, table, &clauses)?;
    }
    Ok(changed)
}
