//! Upgrade legacy typed TEXT keys before opening the database for writes.
use pockettsql_types::{SqlError, SqlType, sqlite_ident};
use rusqlite::Connection;
use std::collections::BTreeMap;

fn storage(e: rusqlite::Error) -> SqlError {
    SqlError::internal(e.to_string())
}

/// Fast read-only probe used on `user_version >= CATALOG_SCHEMA_VERSION` fast
/// reopens so databases without `DATETIMEOFFSET`, `SQL_VARIANT`, or guarded
/// decimal user tables skip opening a write transaction.
pub(super) fn has_candidate_tables(conn: &Connection) -> Result<bool, SqlError> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM __sys_tables t
            JOIN __sys_columns c ON c.object_id=t.object_id
            WHERE t.is_user_table=1 AND c.encryption_type IS NULL
              AND (c.system_type_id IN (?1,?2) OR
                   (c.system_type_id IN (?3,?4,?5) AND (instr(t.physical_name,'.')>0 OR t.physical_name IN
                      (SELECT tbl_name FROM main.sqlite_master WHERE type='index'
                       AND (name GLOB '__ix_null_*' OR name GLOB '__uq_null_*')))))
        )",
        [
            SqlType::DateTimeOffset(7).system_type_id(),
            SqlType::SqlVariant.system_type_id(),
            SqlType::Decimal {
                precision: 18,
                scale: 0,
            }
            .system_type_id(),
            SqlType::Money.system_type_id(),
            SqlType::SmallMoney.system_type_id(),
        ],
        |r| r.get(0),
    )
    .map_err(storage)
}

pub(super) fn upgrade(conn: &Connection) -> Result<(), SqlError> {
    let mut tables = BTreeMap::<String, Vec<(String, SqlType)>>::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT t.physical_name,c.name,c.type_spec FROM __sys_tables t
            JOIN __sys_columns c ON c.object_id=t.object_id
            WHERE t.is_user_table=1 AND c.encryption_type IS NULL
              AND (c.system_type_id IN (?1,?2) OR
                   (c.system_type_id IN (?3,?4,?5) AND (instr(t.physical_name,'.')>0 OR t.physical_name IN
                      (SELECT tbl_name FROM main.sqlite_master WHERE type='index'
                       AND (name GLOB '__ix_null_*' OR name GLOB '__uq_null_*')))))",
            )
            .map_err(storage)?;
        let mut rows = stmt
            .query([
                SqlType::DateTimeOffset(7).system_type_id(),
                SqlType::SqlVariant.system_type_id(),
                SqlType::Decimal {
                    precision: 18,
                    scale: 0,
                }
                .system_type_id(),
                SqlType::Money.system_type_id(),
                SqlType::SmallMoney.system_type_id(),
            ])
            .map_err(storage)?;
        while let Some(row) = rows.next().map_err(storage)? {
            tables
                .entry(row.get(0).map_err(storage)?)
                .or_default()
                .push((
                    row.get(1).map_err(storage)?,
                    SqlType::deserialize_spec(&row.get::<_, String>(2).map_err(storage)?)
                        .ok_or_else(|| SqlError::internal("Invalid typed key descriptor"))?,
                ));
        }
    }
    let mut rebuilt = std::collections::BTreeSet::new();
    for (table, columns) in tables {
        if upgrade_table(conn, &table, columns).map_err(|e| {
            SqlError::internal(format!(
                "Cannot upgrade typed keys on {table}: {}",
                e.message
            ))
        })? {
            rebuilt.insert(
                table
                    .split_once('.')
                    .map_or("main", |(db, _)| db)
                    .to_owned(),
            );
        }
    }
    // Check after every table has its final collation, including cycles.
    for schema in rebuilt {
        let mut check = conn
            .prepare(&format!(
                "PRAGMA {}.foreign_key_check",
                sqlite_ident(&schema)
            ))
            .map_err(storage)?;
        let mut rows = check.query([]).map_err(storage)?;
        if let Some(row) = rows.next().map_err(storage)? {
            let child: String = row.get(0).map_err(storage)?;
            let parent: String = row.get(2).map_err(storage)?;
            return Err(SqlError::internal(format!(
                "Foreign key violation after typed key upgrade from {child} to {parent}."
            )));
        }
    }
    Ok(())
}

fn upgrade_table(
    conn: &Connection,
    table: &str,
    columns: Vec<(String, SqlType)>,
) -> Result<bool, SqlError> {
    // Decimal declarations already carry the typed collation. Only
    // IFNULL expressions in old guards need to be rebuilt for these.
    if columns.iter().all(|(_, ty)| ty.is_decimal()) {
        upgrade_null_guards(conn, table, &columns)?;
        return Ok(false);
    }
    let (schema, bare) = table.split_once('.').unwrap_or(("main", table));
    let mut clauses = super::table_clauses(conn, table)?;
    let mut changed = false;
    for (column, ty) in &columns {
        if ty.is_decimal() {
            continue;
        }
        let collation = ty
            .storage_key_collation()
            .ok_or_else(|| SqlError::internal("Missing key collation"))?;
        let name = sqlite_ident(column);
        // Some system catalogs expose an INTEGER backing column as
        // sql_variant. It has no serialized TEXT keys to recollate.
        if *ty == SqlType::SqlVariant
            && clauses.iter().any(|c| {
                c.strip_prefix(&format!("{name} INTEGER"))
                    .is_some_and(|s| s.is_empty() || s.starts_with(char::is_whitespace))
            })
        {
            continue;
        }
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
                .is_some_and(|s| s.eq_ignore_ascii_case(collation))
            {
                continue;
            }
            return Err(SqlError::internal(format!(
                "Unexpected collation for {name}"
            )));
        }
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {name} FROM {}.{} WHERE {name} IS NOT NULL",
                sqlite_ident(schema),
                sqlite_ident(bare)
            ))
            .map_err(storage)?;
        let mut rows = stmt.query([]).map_err(storage)?;
        while let Some(row) = rows.next().map_err(storage)? {
            let raw: String = row.get(0).map_err(storage)?;
            let valid = match ty {
                SqlType::SqlVariant => pockettsql_types::variant::is_valid_key(&raw),
                SqlType::DateTimeOffset(_) => crate::tz::parse_datetimeoffset_any(&raw).is_some(),
                _ => false,
            };
            if !valid {
                return Err(SqlError::internal(format!("Invalid {ty} in {name}")));
            }
        }
        clause.insert_str(prefix.len(), &format!(" COLLATE {collation}"));
        changed = true;
    }
    if changed {
        super::rebuild::rebuild_for_upgrade(conn, table, &clauses)?;
    }
    upgrade_null_guards(conn, table, &columns)?;
    Ok(changed)
}

// Guard indexes are generated by nullable_keys. Rebuild only their key list,
// leaving the original partial-index predicate (including user filters) intact.
fn upgrade_null_guards(
    conn: &Connection,
    table: &str,
    columns: &[(String, SqlType)],
) -> Result<(), SqlError> {
    let (schema, table) = table.split_once('.').unwrap_or(("main", table));
    let db = sqlite_ident(schema);
    let guards = conn
        .prepare(&format!(
            "SELECT name,sql FROM {db}.sqlite_master WHERE type='index'
        AND tbl_name=?1 AND (name GLOB '__ix_null_*' OR name GLOB '__uq_null_*')"
        ))
        .map_err(storage)?
        .query_map([table], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(storage)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(storage)?;
    for (name, sql) in guards {
        let prefix = format!(
            "CREATE UNIQUE INDEX {} ON {} (",
            sqlite_ident(&name),
            sqlite_ident(table)
        );
        let invalid = || SqlError::internal(format!("Unexpected NULL guard definition for {name}"));
        let body = sql.strip_prefix(&prefix).ok_or_else(invalid)?;
        let mut quoted = false;
        let mut depth = 0usize;
        let mut close = None;
        for (i, b) in body.bytes().enumerate() {
            match b {
                b'"' => quoted = !quoted,
                b'(' if !quoted => depth += 1,
                b')' if !quoted && depth == 0 => {
                    close = Some(i);
                    break;
                }
                b')' if !quoted => depth -= 1,
                _ => {}
            }
        }
        let (terms, suffix) = body.split_at(close.ok_or_else(invalid)?);
        let mut keys = pockettsql_types::split_top_level_csv(terms)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let mut changed = false;
        for (column, ty) in columns {
            let legacy = format!("IFNULL({}, 0)", sqlite_ident(column));
            if let Some(key) = keys.iter_mut().find(|k| **k == legacy) {
                let collation = ty.storage_key_collation().ok_or_else(invalid)?;
                key.push_str(&format!(" COLLATE {}", sqlite_ident(collation)));
                changed = true;
            }
        }
        if changed {
            conn.execute(&format!("DROP INDEX {db}.{}", sqlite_ident(&name)), [])
                .map_err(storage)?;
            let sql = super::rebuild::qualify_object(
                schema,
                &format!("{prefix}{}{suffix}", keys.join(", ")),
            )?;
            conn.execute(&sql, []).map_err(storage)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::{SessionRuntimeInfo, register_sqlite_extensions};
    use parking_lot::RwLock;
    use std::sync::Arc;

    #[test]
    fn guard_only_upgrade_preserves_filters_and_quoted_names() {
        let db = Connection::open_in_memory().unwrap();
        register_sqlite_extensions(
            &db,
            Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa"))),
        )
        .unwrap();
        let table = "ledger";
        let col = "amt), \"gross\"";
        let name = sqlite_ident(col);
        let filter = "WHERE (k IS NULL) AND note = 'IFNULL(v, 0), )'";
        db.execute_batch(&format!(r#"
            CREATE TABLE "ledger" (k INTEGER, {name} TEXT COLLATE TSQL_DECIMAL, v TEXT COLLATE TSQL_VARIANT, note TEXT);
            CREATE UNIQUE INDEX "__ix_null_1_ledger" ON "ledger" (IFNULL({name}, 0), IFNULL("v", 0)) {filter};
            INSERT INTO ledger VALUES(NULL,'1.0','{{"t":"INT","v":"2"}}','IFNULL(v, 0), )');
        "#)).unwrap();
        let cols = vec![
            (
                col.to_owned(),
                SqlType::Decimal {
                    precision: 8,
                    scale: 2,
                },
            ),
            ("v".to_owned(), SqlType::SqlVariant),
        ];
        let schema_version = || {
            db.query_row("PRAGMA schema_version", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        super::super::catalog_transaction(&db, |c| upgrade_null_guards(c, table, &cols)).unwrap();
        let version = schema_version();
        super::super::catalog_transaction(&db, |c| upgrade_null_guards(c, table, &cols)).unwrap();
        assert_eq!(version, schema_version());
        let sql: String = db
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name='__ix_null_1_ledger'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(sql.ends_with(filter));
        let insert = r#"INSERT INTO ledger VALUES(NULL,'1.00','{"t":"BIGINT","v":"2"}',?1)"#;
        assert_eq!(
            db.execute(insert, ["IFNULL(v, 0), )"])
                .unwrap_err()
                .sqlite_error_code(),
            Some(rusqlite::ErrorCode::ConstraintViolation)
        );
        db.execute(insert, ["other"]).unwrap();
    }
}
