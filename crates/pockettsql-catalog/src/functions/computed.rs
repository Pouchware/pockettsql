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
type Known = HashMap<String, ((i64, i64), Vec<String>)>;

pub(super) fn register(conn: &Connection) -> rusqlite::Result<()> {
    let known = Mutex::new(Known::new());
    // The result is the same for all rows of a statement, and its argument is constant.
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("tsql_is_read", 1, flags, move |ctx| {
        let column: String = ctx.get(0)?;
        let name = sqlite_ident(&column);
        // SAFETY: the connection is used only during the call.
        let conn = unsafe { ctx.get_connection()? };
        let Some(writes) = only_written(&conn, &name) else { return Ok(true) };
        let written = |table: &String| table.is_empty() || holds(&writes, sqlite_ident(table).as_bytes());
        let version = |schema| conn.pragma_query_value(Some(schema), "schema_version", |r| r.get::<_, i64>(0));
        let versions = (version("main")?, version("temp")?);
        let mut known = known.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((at, used)) = known.get(&column) && *at == versions {
            return Ok(used.iter().any(written));
        }
        let used = users(&conn, &column, &name)?;
        let read = used.iter().any(written);
        known.insert(column, (versions, used));
        Ok(read)
    })
}

/// The expression of a column that is not stored.
pub fn unstored_expression(column: &str, sql: &str) -> String {
    // Only the functions can fail.
    if !sql.contains("tsql_") {
        return sql.to_owned();
    }
    format!("CASE WHEN tsql_is_read('{}') THEN ({sql}) END", column.replace('\'', "''"))
}

fn holds(sql: &[u8], text: &[u8]) -> bool {
    sql.windows(text.len()).any(|part| part.eq_ignore_ascii_case(text))
}

/// The text of the writes that run, if no statement that runs names the column.
fn only_written(conn: &Connection, name: &str) -> Option<Vec<u8>> {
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
        if holds(sql, name.as_bytes()) || holds(sql, b"SELECT *") || holds(sql, b".*") {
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
