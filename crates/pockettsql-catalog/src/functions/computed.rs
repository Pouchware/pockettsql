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
type SchemaVersions = Vec<(String, i64)>;
type Known = HashMap<(String, String), (SchemaVersions, Uses)>;

#[derive(Clone)]
struct Uses {
    used: Vec<String>,
    /// The tables that have the column. Empty if they are not known.
    tables: Vec<String>,
}

fn schema_versions(conn: &Connection) -> rusqlite::Result<SchemaVersions> {
    let mut stmt = conn.prepare_cached("SELECT name FROM pragma_database_list")?;
    let schemas: Vec<String> = stmt.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    let mut out = Vec::with_capacity(schemas.len());
    for schema in schemas {
        let ver: i64 = conn.pragma_query_value(Some(&schema), "schema_version", |r| r.get(0))?;
        out.push((schema, ver));
    }
    Ok(out)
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
            let versions = schema_versions(&conn)?;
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

/// Given the slice immediately preceding `".`, return the byte offset of the
/// opening `"` of the double-quoted SQLite identifier, skipping escaped `""` pairs.
fn quoted_ident_start(before: &[u8]) -> Option<usize> {
    let mut i = before.len();
    while i > 0 {
        i -= 1;
        if before[i] == b'"' {
            if i > 0 && before[i - 1] == b'"' {
                i -= 1;
            } else {
                return Some(i);
            }
        }
    }
    None
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || !b.is_ascii()
}

/// Whether `slice` (after trimming trailing ASCII whitespace) ends with ASCII
/// keyword `kw` on a word boundary.
fn ends_with_kw(slice: &[u8], kw: &[u8]) -> bool {
    let trimmed = slice.trim_ascii_end();
    if trimmed.len() < kw.len() {
        return false;
    }
    let start = trimmed.len() - kw.len();
    trimmed[start..].eq_ignore_ascii_case(kw)
        && (start == 0 || !is_word_byte(trimmed[start - 1]))
}

/// Whether `slice` (after trimming leading ASCII whitespace) starts with ASCII
/// keyword `kw` on a word boundary, returning the remainder after `kw`.
fn strip_leading_kw<'a>(slice: &'a [u8], kw: &[u8]) -> Option<&'a [u8]> {
    let trimmed = slice.trim_ascii_start();
    if trimmed.len() < kw.len() || !trimmed[..kw.len()].eq_ignore_ascii_case(kw) {
        return None;
    }
    let rest = &trimmed[kw.len()..];
    if rest.first().is_some_and(|&b| is_word_byte(b)) {
        return None;
    }
    Some(rest)
}

/// Whether the occurrence of `column` at `at` is a CTE definition header
/// (`WITH "d" [(...)] AS [NOT] [MATERIALIZED] (` or `, "d" [(...)] AS ... (`).
fn is_cte_definition(before: &[u8], after: &[u8]) -> bool {
    let before_trim = before.trim_ascii_end();
    let valid_lead = before_trim.ends_with(b",")
        || ends_with_kw(before_trim, b"WITH")
        || ends_with_kw(before_trim, b"RECURSIVE");
    if !valid_lead {
        return false;
    }
    let mut rest = after.trim_ascii_start();
    if rest.starts_with(b"(") {
        // Skip optional CTE column list `("c1", "c2")`.
        let mut i = 1;
        let mut in_quote = false;
        while i < rest.len() {
            if in_quote {
                if rest[i] == b'"' {
                    if i + 1 < rest.len() && rest[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    in_quote = false;
                }
            } else if rest[i] == b'"' {
                in_quote = true;
            } else if rest[i] == b')' {
                rest = rest[i + 1..].trim_ascii_start();
                break;
            }
            i += 1;
        }
    }
    let Some(mut rest) = strip_leading_kw(rest, b"AS") else {
        return false;
    };
    if let Some(after_not) = strip_leading_kw(rest, b"NOT") {
        rest = after_not;
    }
    if let Some(after_mat) = strip_leading_kw(rest, b"MATERIALIZED") {
        rest = after_mat;
    }
    rest.trim_ascii_start().starts_with(b"(")
}

/// Skip a SQLite single-quoted string literal starting at `sql[i] == b'\''`,
/// returning the index immediately after the closing quote.
fn skip_single_quoted(sql: &[u8], mut i: usize) -> usize {
    i += 1;
    while i < sql.len() {
        if sql[i] == b'\'' {
            if i + 1 < sql.len() && sql[i + 1] == b'\'' {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    sql.len()
}

/// Skip a SQLite double-quoted identifier starting at `sql[i] == b'"'`,
/// returning the index immediately after the closing quote.
fn skip_double_quoted(sql: &[u8], mut i: usize) -> usize {
    i += 1;
    while i < sql.len() {
        if sql[i] == b'"' {
            if i + 1 < sql.len() && sql[i + 1] == b'"' {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    sql.len()
}

/// Compute matching `(open, close)` paren spans across `sql` and a byte mask of
/// positions inside single-quoted string literals.
fn scan_sql_structure(sql: &[u8]) -> (Vec<(usize, usize)>, Vec<bool>) {
    let mut parens = Vec::new();
    let mut stack = Vec::new();
    let mut in_string = vec![false; sql.len()];
    let mut i = 0;
    while i < sql.len() {
        match sql[i] {
            b'\'' => {
                let end = skip_single_quoted(sql, i);
                in_string[i..end].fill(true);
                i = end;
            }
            b'"' => {
                i = skip_double_quoted(sql, i);
            }
            b'-' if i + 1 < sql.len() && sql[i + 1] == b'-' => {
                i += 2;
                while i < sql.len() && sql[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < sql.len() && sql[i + 1] == b'*' => {
                i += 2;
                while i + 1 < sql.len() && !(sql[i] == b'*' && sql[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(sql.len());
            }
            b'(' => {
                stack.push(i);
                i += 1;
            }
            b')' => {
                if let Some(open) = stack.pop() {
                    parens.push((open, i));
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    parens.sort_unstable_by_key(|&(open, _)| open);
    (parens, in_string)
}

/// In a single query scope `(start, end)`, check top-level `FROM` / `UPDATE`
/// table aliases matching `qual_ident`.
/// Returns `Some(true)` if `qual_ident` is bound to one of `tables` in this
/// scope, `Some(false)` if `qual_ident` is bound only to other relations in
/// this scope (shadowing outer scopes), and `None` if `qual_ident` is not
/// declared in this scope.
fn alias_resolves_in_scope(
    sql: &[u8],
    parens: &[(usize, usize)],
    start: usize,
    end: usize,
    qual_ident: &[u8],
    tables: &[String],
) -> Option<bool> {
    let mut i = start;
    let mut in_table_clause = false;
    let mut found_alias = false;
    let mut matched_table = false;
    while i < end {
        match sql[i] {
            b'\'' => {
                i = skip_single_quoted(sql, i).min(end);
            }
            b'"' => {
                i = skip_double_quoted(sql, i).min(end);
            }
            b'(' => {
                // Jump over child parenthesized scopes so inner aliases never leak outward.
                if let Ok(idx) = parens.binary_search_by_key(&i, |&(open, _)| open) {
                    i = (parens[idx].1 + 1).min(end);
                } else {
                    i += 1;
                }
            }
            b if is_word_byte(b) => {
                let word_start = i;
                while i < end && is_word_byte(sql[i]) {
                    i += 1;
                }
                let word = &sql[word_start..i];
                if word.eq_ignore_ascii_case(b"FROM") || word.eq_ignore_ascii_case(b"UPDATE") {
                    in_table_clause = true;
                } else if word.eq_ignore_ascii_case(b"WHERE")
                    || word.eq_ignore_ascii_case(b"GROUP")
                    || word.eq_ignore_ascii_case(b"HAVING")
                    || word.eq_ignore_ascii_case(b"ORDER")
                    || word.eq_ignore_ascii_case(b"LIMIT")
                    || word.eq_ignore_ascii_case(b"UNION")
                    || word.eq_ignore_ascii_case(b"INTERSECT")
                    || word.eq_ignore_ascii_case(b"EXCEPT")
                    || word.eq_ignore_ascii_case(b"WINDOW")
                    || word.eq_ignore_ascii_case(b"SET")
                {
                    in_table_clause = false;
                } else if in_table_clause && word.eq_ignore_ascii_case(b"AS") {
                    let after_as = sql[i..end].trim_ascii_start();
                    if after_as.len() >= qual_ident.len()
                        && after_as[..qual_ident.len()].eq_ignore_ascii_case(qual_ident)
                        && after_as.get(qual_ident.len()) != Some(&b'"')
                    {
                        found_alias = true;
                        let before_as = sql[start..word_start].trim_ascii_end();
                        if let Some(body) = before_as.strip_suffix(b"\"")
                            && let Some(t_start) = quoted_ident_start(body)
                        {
                            let tbl_ident = [&body[t_start..], b"\""].concat();
                            if tables.iter().any(|t| sqlite_ident(t).as_bytes().eq_ignore_ascii_case(&tbl_ident)) {
                                matched_table = true;
                            }
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    found_alias.then_some(matched_table)
}

/// Whether `qual_ident` at position `at` refers to one of `tables` in the
/// innermost enclosing query scope that declares `qual_ident`.
fn qual_refers_to_tables(
    sql: &[u8],
    parens: &[(usize, usize)],
    at: usize,
    qual_ident: &[u8],
    tables: &[String],
) -> bool {
    // Collect enclosing parenthesized scopes from innermost to outermost,
    // followed by the top-level statement scope.
    let mut scopes: Vec<(usize, usize)> = parens
        .iter()
        .copied()
        .filter(|&(open, close)| open < at && at < close)
        .map(|(open, close)| (open + 1, close))
        .collect();
    scopes.sort_unstable_by_key(|a| std::cmp::Reverse(a.0));
    scopes.push((0, sql.len()));
    for (start, end) in scopes {
        if let Some(matched) = alias_resolves_in_scope(sql, parens, start, end, qual_ident, tables) {
            return matched;
        }
    }
    false
}

/// Whether the statement can read the column of one of the tables. The binder
/// writes `"a"."d"` after `"t" AS "a"`, so the column of another table is known.
#[cfg_attr(not(test), allow(dead_code))]
fn reads_column(sql: &[u8], column: &[u8], tables: &[String]) -> bool {
    if tables.is_empty() {
        return holds(sql, column);
    }
    let (parens, in_string) = scan_sql_structure(sql);
    reads_column_with(sql, &parens, &in_string, column, tables)
}

fn reads_column_with(
    sql: &[u8],
    parens: &[(usize, usize)],
    in_string: &[bool],
    column: &[u8],
    tables: &[String],
) -> bool {
    if tables.is_empty() {
        return holds(sql, column);
    }
    sql.windows(column.len()).enumerate().filter(|&(at, part)| {
        !in_string[at]
            && part.eq_ignore_ascii_case(column)
            && (at == 0 || sql[at - 1] != b'"')
            && sql.get(at + column.len()) != Some(&b'"')
    }).any(|(at, _)| {
        let before = &sql[..at];
        let after = &sql[at + column.len()..];
        if ends_with_kw(before, b"AS") {
            return false;
        }
        if is_cte_definition(before, after) {
            return false;
        }
        if after.starts_with(b".") {
            return false;
        }
        if ends_with_kw(before, b"FROM")
            || ends_with_kw(before, b"JOIN")
            || ends_with_kw(before, b"INTO")
            || ends_with_kw(before, b"UPDATE")
        {
            return false;
        }
        let Some(before) = before.strip_suffix(b"\".") else { return true };
        let Some(start) = quoted_ident_start(before) else { return true };
        let qual = &before[start..];
        let qual_ident = [qual, b"\""].concat();
        if tables.iter().any(|table| sqlite_ident(table).as_bytes().eq_ignore_ascii_case(&qual_ident)) {
            return true;
        }
        qual_refers_to_tables(sql, parens, at, &qual_ident, tables)
    })
}

/// Whether `sql` has a `.*` wildcard referencing one of `tables` (ignoring
/// internal binder aliases such as `__id_sub.*` and unrelated tables).
fn reads_qualified_wildcard(
    sql: &[u8],
    parens: &[(usize, usize)],
    in_string: &[bool],
    tables: &[String],
) -> bool {
    if tables.is_empty() {
        return holds(sql, b".*");
    }
    sql.windows(2).enumerate().any(|(at, part)| {
        if part != b".*" || in_string[at] {
            return false;
        }
        let before = &sql[..at];
        if let Some(body) = before.strip_suffix(b"\"")
            && let Some(start) = quoted_ident_start(body)
        {
            let qual_ident = [&body[start..], b"\""].concat();
            if tables
                .iter()
                .any(|table| sqlite_ident(table).as_bytes().eq_ignore_ascii_case(&qual_ident))
            {
                return true;
            }
            return qual_refers_to_tables(sql, parens, at, &qual_ident, tables);
        }
        // Unquoted qualifier before `.*`: ignore internal `__id_sub.*` projection.
        !ends_with_kw(before, b"__id_sub")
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
        if reads_table {
            let (parens, in_string) = scan_sql_structure(sql);
            if reads_column_with(sql, &parens, &in_string, name.as_bytes(), tables)
                || holds(sql, b"SELECT *")
                || reads_qualified_wildcard(sql, &parens, &in_string, tables)
            {
                return None;
            }
        }
        if !reads {
            writes.extend_from_slice(sql);
        }
    }
}

fn users(conn: &Connection, column: &str, name: &str) -> rusqlite::Result<Vec<String>> {
    // A trigger or a foreign key can write a table that the statement does
    // not name. Inspect every attached database's schema instead of assuming
    // an attached database always indexes the column.
    let schemas: Vec<String> = conn
        .prepare_cached("SELECT name FROM pragma_database_list")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut found = Vec::new();
    for schema in schemas {
        let qschema = sqlite_ident(&schema);
        let sql = format!(
            "SELECT CASE WHEN s.type = 'trigger' OR EXISTS(SELECT 1 FROM pragma_foreign_key_list(s.tbl_name, ?3)) THEN '' ELSE s.tbl_name END
             FROM {qschema}.sqlite_schema s
             WHERE s.type IN ('index', 'trigger') AND (instr(lower(s.sql), lower(?2)) > 0
                 OR s.type = 'index' AND s.sql IS NULL AND EXISTS(SELECT 1 FROM pragma_index_info(s.name, ?3) i WHERE i.name = ?1 COLLATE NOCASE))"
        );
        for tbl in conn.prepare(&sql)?.query_map([column, name, &schema], |r| r.get::<_, String>(0))? {
            let tbl = tbl?;
            if !found.contains(&tbl) {
                found.push(tbl);
            }
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::reads_column;

    #[test]
    fn handles_escaped_quotes_scopes_and_ctes() {
        let p = vec!["dbo__p".to_string()];
        let q = vec!["dbo__a\"b".to_string()];

        // #5: escaped double quotes in table name and alias
        assert!(reads_column(
            br#"INSERT INTO "dbo__q" ("a") SELECT "dbo__a""b"."d" FROM "dbo__a""b""#,
            br#""d""#,
            &q,
        ));
        assert!(reads_column(
            br#"INSERT INTO "dbo__q" ("a") SELECT "x""y"."d" FROM "dbo__p" AS "x""y""#,
            br#""d""#,
            &p,
        ));

        // #6: same alias reused in nested EXISTS must not match outer query
        assert!(!reads_column(
            br#"INSERT INTO "dbo__p" ("i", "s") VALUES (0, (SELECT "x"."d" FROM "dbo__v" AS "x" WHERE "x"."i" = 4 AND EXISTS (SELECT 1 FROM "dbo__p" AS "x" WHERE "x"."i" = 0)))"#,
            br#""d""#,
            &p,
        ));
        // Correlated subquery referencing outer alias of p DOES read p.d
        assert!(reads_column(
            br#"SELECT (SELECT "x"."d") FROM "dbo__p" AS "x""#,
            br#""d""#,
            &p,
        ));
        // Inner alias shadowing outer alias of p does NOT read p.d
        assert!(!reads_column(
            br#"SELECT (SELECT "x"."d" FROM "dbo__v" AS "x") FROM "dbo__p" AS "x""#,
            br#""d""#,
            &p,
        ));

        // #15: CTE named "d" must not match column "d"
        assert!(!reads_column(
            br#"WITH "d" AS (SELECT 1 AS "a") INSERT INTO "dbo__p" ("i", "s") SELECT 0, "d"."a" FROM "d""#,
            br#""d""#,
            &p,
        ));
        assert!(!reads_column(
            br#"WITH "c" AS (SELECT 1), "d" ("a") AS (SELECT 2) SELECT "a" FROM "d""#,
            br#""d""#,
            &p,
        ));
        // Real read alongside CTE named "d" still returns true
        assert!(reads_column(
            br#"WITH "d" AS (SELECT 1 AS "a") SELECT "dbo__p"."d" FROM "dbo__p" CROSS JOIN "d""#,
            br#""d""#,
            &p,
        ));
    }
}
