//! Foreign keys with a varbinary column. SQLite compares the bytes, and zeros
//! at the end do not count on the server. Triggers find the rows without a
//! parent. Each one is a row of `__pql_open_references`, whose own foreign key
//! never has a parent, so that SQLite refuses the statement at its end.
use super::*;
use rusqlite::OptionalExtension;

fn storage_error(e: rusqlite::Error) -> SqlError {
    SqlError::internal(e.to_string())
}

/// The equality of a key column and the column that refers to it.
pub fn reference_equal(binary: bool, parent: &str, child: &str) -> String {
    if binary { format!("tsql_bin_key({parent}) = tsql_bin_key({child})") } else { format!("{parent} = {child}") }
}

struct Pair {
    child: String,
    parent: String,
    binary: bool,
    default: String,
}

const VARBINARY: i64 = 165;

fn pairs(conn: &Connection, key: i64) -> Result<Vec<Pair>, SqlError> {
    let mut stmt = conn.prepare(
        "SELECT p.name, r.name, r.system_type_id = ?2,
                (SELECT d.dflt_value FROM __sys_tables t JOIN pragma_table_info(t.physical_name, 'main') d
                 WHERE t.object_id = k.parent_object_id AND d.name = p.name COLLATE NOCASE)
         FROM __sys_fk_columns k
         JOIN __sys_columns p ON p.object_id = k.parent_object_id AND p.column_id = k.parent_column_id
         JOIN __sys_columns r ON r.object_id = k.referenced_object_id AND r.column_id = k.referenced_column_id
         WHERE k.constraint_object_id = ?1 ORDER BY k.constraint_column_id").map_err(storage_error)?;
    stmt.query_map([key, VARBINARY], |r| Ok(Pair {
        child: sqlite_ident(&r.get::<_, String>(0)?),
        parent: sqlite_ident(&r.get::<_, String>(1)?),
        binary: r.get(2)?,
        default: r.get::<_, Option<String>>(3)?.map_or_else(|| "NULL".to_owned(), |value| format!("({value})")),
    })).and_then(Iterator::collect).map_err(storage_error)
}

/// Whether triggers check the foreign key, and not SQLite.
pub(super) fn is_binary_reference(conn: &Connection, key: i64) -> Result<bool, SqlError> {
    Ok(pairs(conn, key)?.iter().any(|pair| pair.binary))
}

/// Bring the triggers in line with the foreign keys of the catalog.
pub fn refresh_binary_references(conn: &Connection) -> Result<(), SqlError> {
    let names = conn.prepare("SELECT name FROM main.sqlite_master WHERE type = 'trigger' AND name GLOB '__pql_ref_*'")
        .and_then(|mut stmt| stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>())
        .map_err(storage_error)?;
    for name in names {
        conn.execute_batch(&format!("DROP TRIGGER main.{}", sqlite_ident(&name))).map_err(storage_error)?;
    }
    let keys = conn.prepare(
        "SELECT f.object_id, f.name, c.object_id, p.object_id, f.delete_referential_action, f.update_referential_action
         FROM __sys_fks f JOIN __sys_tables c ON c.object_id = f.parent_object_id
         JOIN __sys_tables p ON p.object_id = f.referenced_object_id
         WHERE f.is_disabled = 0 AND EXISTS(
             SELECT 1 FROM __sys_fk_columns k
             JOIN __sys_columns r ON r.object_id = k.referenced_object_id AND r.column_id = k.referenced_column_id
             WHERE k.constraint_object_id = f.object_id AND r.system_type_id = ?1) ORDER BY f.object_id")
        .and_then(|mut stmt| stmt.query_map([VARBINARY], |r| Ok((
            r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<Result<Vec<_>, _>>())
        .map_err(storage_error)?;
    for (key, name, child, parent, on_delete, on_update) in keys {
        install(conn, key, &name, child, parent, on_delete, on_update)?;
    }
    Ok(())
}

fn install(
    conn: &Connection, key: i64, name: &str, child: i64, parent: i64, on_delete: i32, on_update: i32,
) -> Result<(), SqlError> {
    let table = |id: i64| -> Result<Option<(String, &'static str)>, SqlError> {
        let physical: Option<String> = conn.query_row(
            "SELECT t.physical_name FROM __sys_tables t JOIN main.sqlite_master m ON m.type = 'table' AND m.name = t.physical_name COLLATE NOCASE
             WHERE t.object_id = ?1", [id], |r| r.get(0)).optional().map_err(storage_error)?;
        let Some(physical) = physical else { return Ok(None) };
        let columns = conn.prepare("SELECT name FROM __sys_columns WHERE object_id = ?1")
            .and_then(|mut stmt| stmt.query_map([id], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>())
            .map_err(storage_error)?;
        Ok(Some((physical, pockettsql_catalog::schema::storage_rowid(columns.iter().map(String::as_str))?)))
    };
    let (Some((child, row)), Some((parent, _))) = (table(child)?, table(parent)?) else { return Ok(()) };
    // A file of an older version leaves the key to SQLite.
    if pockettsql_catalog::schema::table_clauses(conn, &child)?.iter().any(|clause| constraint_state::declares(clause, name)) {
        return Ok(());
    }
    let (child, parent) = (sqlite_ident(&child), sqlite_ident(&parent));
    let pairs = pairs(conn, key)?;
    let all = |sep: &str, text: &dyn Fn(&Pair) -> String| pairs.iter().map(text).collect::<Vec<_>>().join(sep);
    let referring = |row: &str| all(" AND ", &|p| reference_equal(p.binary, &format!("{row}.{}", p.parent), &format!("c.{}", p.child)));
    let orphan = |row: &str| format!("{} AND NOT EXISTS(SELECT 1 FROM {parent} p WHERE {})",
        all(" AND ", &|p| format!("{row}.{} IS NOT NULL", p.child)),
        all(" AND ", &|p| reference_equal(p.binary, &format!("p.{}", p.parent), &format!("{row}.{}", p.child))));
    let changed = all(" OR ", &|p| format!("OLD.{0} IS NOT NEW.{0}", p.parent));
    let open = "__pql_open_references";
    let check = format!("INSERT INTO {open}(reference, child, parent) SELECT {key}, NEW.{row}, 1 WHERE {};", orphan("NEW"));
    let forget = format!("DELETE FROM {open} WHERE reference = {key} AND child = OLD.{row};");
    let found = format!("DELETE FROM {open} WHERE reference = {key} AND child IN (SELECT c.{row} FROM {child} c WHERE {});", referring("NEW"));
    let lost = |action: i32, values: Option<String>| {
        let set = |values: String| format!("UPDATE {child} AS c SET {values} WHERE {};", referring("OLD"));
        match action {
            1 => values.map_or_else(|| format!("DELETE FROM {child} AS c WHERE {};", referring("OLD")), set),
            2 => set(all(", ", &|p| format!("{} = NULL", p.child))),
            3 => set(all(", ", &|p| format!("{} = {}", p.child, p.default))),
            _ => format!("INSERT OR IGNORE INTO {open}(reference, child, parent)
                          SELECT {key}, c.{row}, 1 FROM {child} c WHERE {} AND {};", referring("OLD"), orphan("c")),
        }
    };
    let cascade = all(", ", &|p| format!("{} = NEW.{}", p.child, p.parent));
    let trigger = |kind: &str| format!("CREATE TRIGGER main.\"__pql_ref_{key}_{kind}\" AFTER");
    let (own, other) = (all(", ", &|p| p.child.clone()), all(", ", &|p| p.parent.clone()));
    conn.execute_batch(&format!(
        "{} INSERT ON {child} BEGIN {check} END;
         {} UPDATE OF {own} ON {child} BEGIN {forget} {check} END;
         {} DELETE ON {child} BEGIN {forget} END;
         {} INSERT ON {parent} BEGIN {found} END;
         {} UPDATE OF {other} ON {parent} WHEN {changed} BEGIN {} {found} END;
         {} DELETE ON {parent} BEGIN {} END;",
        trigger("ci"), trigger("cu"), trigger("cd"), trigger("pi"),
        trigger("pu"), lost(on_update, Some(cascade)), trigger("pd"), lost(on_delete, None))).map_err(storage_error)
}
