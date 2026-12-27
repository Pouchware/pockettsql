//! Columns that are computed when a statement reads them. SQLite computes
//! them also for every row that a statement writes, but on the server an
//! error of the expression belongs to the statement that reads the column.

use pockettsql_types::sqlite_ident;
use rusqlite::{Connection, ffi, functions::FunctionFlags};
use std::collections::HashMap;
use std::ffi::CStr;
use std::sync::Mutex;

/// The versions of the schemas, and the tables with an index or a trigger that
/// uses a column of this name. An empty name stands for any table.
type Known = HashMap<(String, String), ((i64, i64), Uses)>;

#[derive(Clone)]
struct Uses {
    used: Vec<String>,
    /// The tables that have the column. Empty if they are not known.
    tables: Vec<String>,
}

pub(super) fn register(conn: &Connection) -> rusqlite::Result<()> {
    let known = Mutex::new(Known::new());
    // The result is the same for all rows of a statement, and its argument is constant.
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    // Older databases do not name the table.
    let known = std::sync::Arc::new(known);
    for args in [1, 2] {
        let known = known.clone();
        conn.create_scalar_function("tsql_is_read", args, flags, move |ctx| {
            let column: String = ctx.get(0)?;
            let table: String = if ctx.len() > 1 { ctx.get(1)? } else { String::new() };
            let name = sqlite_ident(&column);
            // SAFETY: the connection is used only during the call.
            let conn = unsafe { ctx.get_connection()? };
            let version = |schema| conn.pragma_query_value(Some(schema), "schema_version", |r| r.get::<_, i64>(0));
            let versions = (version("main")?, version("temp")?);
            let mut known = known.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = (column, table);
            let uses = match known.get(&key) {
                Some((at, uses)) if *at == versions => uses.clone(),
                _ => {
                    let uses = Uses { used: users(&conn, &key.0, &name)?, tables: if key.1.is_empty() { Vec::new() } else { tables(&conn, &key.0, &key.1)? } };
                    known.insert(key, (versions, uses.clone()));
                    uses
                }
            };
            drop(known);
            let Some(writes) = only_written(&conn, &name, &uses.tables) else { return Ok(true) };
            Ok(uses.used.iter().any(|table| table.is_empty() || holds(&writes, sqlite_ident(table).as_bytes())))
        })?;
    }
    Ok(())
}

/// The present names of the tables that were created as `table` with the column.
fn tables(conn: &Connection, column: &str, table: &str) -> rusqlite::Result<Vec<String>> {
    // An attached database can have the table too.
    let schemas: Vec<String> = conn.prepare("SELECT name FROM pragma_database_list")?.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let mut found = Vec::new();
    for schema in schemas {
        let sql = format!("SELECT name FROM {}.sqlite_schema WHERE type = 'table' AND instr(sql, ?1) > 0", sqlite_ident(&schema));
        for name in conn.prepare(&sql)?.query_map([call(column, table)], |r| r.get::<_, String>(0))? {
            found.push(name?);
        }
    }
    Ok(found)
}

fn call(column: &str, table: &str) -> String {
    format!("tsql_is_read('{}', '{}')", column.replace('\'', "''"), table.replace('\'', "''"))
}

/// The expression of a column that is not stored.
pub fn unstored_expression(table: &str, column: &str, sql: &str) -> String {
    // Only the functions can fail.
    if !sql.contains("tsql_") {
        return sql.to_owned();
    }
    format!("CASE WHEN {} THEN ({sql}) END", call(column, table))
}

fn holds(sql: &[u8], text: &[u8]) -> bool {
    sql.windows(text.len()).any(|part| part.eq_ignore_ascii_case(text))
}

/// Whether `sql` has `name` as a word, with or without quotes.
fn names(sql: &[u8], name: &[u8]) -> bool {
    let word = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || !b.is_ascii());
    sql.windows(name.len()).enumerate().any(|(at, part)| part.eq_ignore_ascii_case(name)
        && !word(at.checked_sub(1).and_then(|at| sql.get(at))) && !word(sql.get(at + name.len())))
}

/// Whether the statement can read the column of one of the tables. The binder
/// writes `"a"."d"` after `"t" AS "a"`, so the column of another table is known.
fn reads_column(sql: &[u8], column: &[u8], tables: &[String]) -> bool {
    if tables.is_empty() {
        return holds(sql, column);
    }
    sql.windows(column.len()).enumerate().filter(|(_, part)| part.eq_ignore_ascii_case(column)).any(|(at, _)| {
        let before = &sql[..at];
        if before.ends_with(b" AS ") {
            return false;
        }
        let Some(before) = before.strip_suffix(b"\".") else { return true };
        let Some(start) = before.iter().rposition(|b| *b == b'"') else { return true };
        let qual = &before[start..];
        let qual_ident = [qual, b"\""].concat();
        if tables.iter().any(|table| sqlite_ident(table).as_bytes().eq_ignore_ascii_case(&qual_ident)) {
            return true;
        }
        let alias = [b" AS ", qual, b"\""].concat();
        holds(sql, &alias) && tables.iter().any(|table| holds(sql, &[sqlite_ident(table).as_bytes(), &alias].concat()))
    })
}

/// The text of the writes that run, if no statement that runs names the column.
fn only_written(conn: &Connection, name: &str, tables: &[String]) -> Option<Vec<u8>> {
    let mut writes = Vec::new();
    let mut stmt = std::ptr::null_mut();
    loop {
        // SAFETY: the handle is open, and the statements of this connection
        // stay prepared while one of them calls this function.
        let (sql, reads) = unsafe {
            stmt = ffi::sqlite3_next_stmt(conn.handle(), stmt);
            if stmt.is_null() {
                return (!writes.is_empty()).then_some(writes);
            }
            let sql = ffi::sqlite3_sql(stmt);
            if ffi::sqlite3_stmt_busy(stmt) == 0 || sql.is_null() {
                continue;
            }
            (CStr::from_ptr(sql).to_bytes(), ffi::sqlite3_stmt_readonly(stmt) != 0)
        };
        // Another table can have a column with this name.
        let reads_table = tables.is_empty() || tables.iter().any(|table| names(sql, table.replace('"', "\"\"").as_bytes()));
        if reads_table && (reads_column(sql, name.as_bytes(), tables) || holds(sql, b"SELECT *") || holds(sql, b".*")) {
            return None;
        }
        if !reads {
            writes.extend_from_slice(sql);
        }
    }
}

fn users(conn: &Connection, column: &str, name: &str) -> rusqlite::Result<Vec<String>> {
    // A trigger or a foreign key can write a table that the statement does
    // not name, and an attached database has its own indexes.
    conn.prepare(
        "SELECT '' FROM pragma_database_list WHERE name NOT IN ('main', 'temp')
         UNION SELECT CASE WHEN s.type = 'trigger' OR EXISTS(SELECT 1 FROM pragma_foreign_key_list(s.tbl_name)) THEN '' ELSE s.tbl_name END
         FROM (SELECT type, name, tbl_name, sql FROM main.sqlite_schema UNION ALL SELECT type, name, tbl_name, sql FROM temp.sqlite_schema) s
         WHERE s.type IN ('index', 'trigger') AND (instr(lower(s.sql), lower(?2)) > 0
             OR s.type = 'index' AND s.sql IS NULL AND EXISTS(SELECT 1 FROM pragma_index_info(s.name) i WHERE i.name = ?1 COLLATE NOCASE))",
    )?.query_map([column, name], |r| r.get(0))?.collect()
}
