//! Disabled constraints and keys. Storage holds only what is enabled; the
//! catalog keeps everything that is needed to declare the rest again.
use super::*;
use super::alter_index::storage_error;

const CHECKS: &str = "__sys_check_constraints";
const KEYS: &str = "__sys_fks";

struct Constraint {
    id: i64,
    name: String,
    disabled: bool,
}

fn select(conn: &Connection, table: &str, parent: i64, only: Option<&str>) -> Result<Vec<Constraint>, SqlError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT object_id, name, is_disabled FROM {table} WHERE parent_object_id=?1
         AND (?2 IS NULL OR name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS) ORDER BY object_id DESC")).map_err(storage_error)?;
    stmt.query_map(params![parent, only], |r| Ok(Constraint { id: r.get(0)?, name: r.get(1)?, disabled: r.get(2)? }))
        .and_then(Iterator::collect).map_err(storage_error)
}

fn prefix(name: &str) -> String {
    format!("CONSTRAINT {} ", sqlite_ident(name)).to_ascii_uppercase()
}

pub(super) fn declares(clause: &str, name: &str) -> bool {
    clause.trim_start().to_ascii_uppercase().starts_with(&prefix(name))
}

/// Remove the clauses of the named constraints from the stored table.
fn detach(conn: &Connection, physical: &str, names: &[String]) -> Result<(), SqlError> {
    let clauses = pockettsql_catalog::schema::table_clauses(conn, physical)?;
    let kept: Vec<String> = clauses.iter().filter(|c| !names.iter().any(|name| declares(c, name))).cloned().collect();
    if kept.len() == clauses.len() {
        return Ok(());
    }
    pockettsql_catalog::schema::rebuild_table(conn, physical, &kept, None)
}

/// The clause of a foreign key, from the catalog.
fn foreign_key_clause(conn: &Connection, key: &Constraint) -> Result<String, SqlError> {
    let (target, on_delete, on_update): (String, i32, i32) = conn.query_row(
        "SELECT t.physical_name, f.delete_referential_action, f.update_referential_action
         FROM __sys_fks f JOIN __sys_tables t ON t.object_id=f.referenced_object_id WHERE f.object_id=?1",
        [key.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(storage_error)?;
    let mut stmt = conn.prepare(
        "SELECT p.name, r.name FROM __sys_fk_columns k
         JOIN __sys_columns p ON p.object_id=k.parent_object_id AND p.column_id=k.parent_column_id
         JOIN __sys_columns r ON r.object_id=k.referenced_object_id AND r.column_id=k.referenced_column_id
         WHERE k.constraint_object_id=?1 ORDER BY k.constraint_column_id").map_err(storage_error)?;
    let pairs = stmt.query_map([key.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .and_then(Iterator::collect::<Result<Vec<_>, _>>).map_err(storage_error)?;
    if pairs.is_empty() {
        return Err(SqlError::internal("Missing foreign key components."));
    }
    let (own, other): (Vec<_>, Vec<_>) = pairs.iter().map(|(a, b)| (sqlite_ident(a), sqlite_ident(b))).unzip();
    let action = |code| ref_action_sql(match code {
        1 => ReferentialAction::Cascade,
        2 => ReferentialAction::SetNull,
        3 => ReferentialAction::SetDefault,
        _ => ReferentialAction::NoAction,
    });
    Ok(format!("CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({}) ON DELETE {} ON UPDATE {}",
        sqlite_ident(&key.name), own.join(", "), sqlite_ident(&target), other.join(", "), action(on_delete), action(on_update)))
}

fn mark(conn: &Connection, table: &str, id: i64, disabled: bool, untrusted: bool) -> Result<(), SqlError> {
    conn.execute(&format!("UPDATE {table} SET is_disabled=?2, is_not_trusted=?3 WHERE object_id=?1"),
        params![id, disabled, untrusted]).map(drop).map_err(storage_error)
}

/// ALTER TABLE NOCHECK CONSTRAINT.
pub(super) fn disable(conn: &Connection, meta: &TableMeta, only: Option<&str>) -> Result<(), SqlError> {
    let mut names = Vec::new();
    for table in [KEYS, CHECKS] {
        for constraint in select(conn, table, meta.object_id, only)? {
            mark(conn, table, constraint.id, true, true)?;
            names.push(constraint.name);
        }
    }
    refresh_binary_references(conn)?;
    detach(conn, &meta.physical_name, &names)
}

/// ALTER TABLE CHECK CONSTRAINT.
pub(super) fn enable(
    conn: &Connection, database: &str, meta: &TableMeta, only: Option<&str>, validate: bool,
) -> Result<(), SqlError> {
    use rusqlite::OptionalExtension;
    let keys = select(conn, KEYS, meta.object_id, only)?;
    for key in &keys {
        let index: Option<String> = conn.query_row(
            "SELECT i.name FROM __sys_fks f JOIN __sys_indexes i ON i.object_id=f.referenced_object_id AND i.index_id=f.key_index_id
             WHERE f.object_id=?1 AND i.is_disabled=1", [key.id], |r| r.get(0)).optional().map_err(storage_error)?;
        if let Some(index) = index {
            return Err(SqlError::new(1989, 16, 1, format!(
                "Cannot enable foreign key constraint '{}' as index '{index}' on referenced key is disabled.", key.name))
                .followed_by(SqlError::new(4916, 16, 0, "Could not enable or disable the constraint. See previous errors.")));
        }
    }
    if validate {
        validate_table_constraints_in_conn(conn, database, meta, only, false)?;
    }
    let mut clauses = pockettsql_catalog::schema::table_clauses(conn, &meta.physical_name)?;
    let before = clauses.len();
    let checks = select(conn, CHECKS, meta.object_id, only)?;
    for (table, list) in [(KEYS, &keys), (CHECKS, &checks)] {
        for constraint in list.iter().rev() {
            mark(conn, table, constraint.id, false, !validate)?;
            if !constraint.disabled || clauses.iter().any(|c| declares(c, &constraint.name)) {
                continue;
            }
            if table == KEYS && binary_references::is_binary_reference(conn, constraint.id)? {
                continue;
            }
            clauses.push(if table == KEYS {
                foreign_key_clause(conn, constraint)?
            } else {
                let definition: String = conn.query_row("SELECT definition FROM __sys_check_constraints WHERE object_id=?1",
                    [constraint.id], |r| r.get(0)).map_err(storage_error)?;
                format!("CONSTRAINT {} CHECK ({definition})", sqlite_ident(&constraint.name))
            });
        }
    }
    refresh_binary_references(conn)?;
    if clauses.len() == before {
        return Ok(());
    }
    pockettsql_catalog::schema::rebuild_table(conn, &meta.physical_name, &clauses, None)
}

/// Whether storage still declares a disabled CHECK or FOREIGN KEY that a write
/// to the table meets. Files of older versions do.
pub fn stored_while_disabled(conn: &Connection, object_id: i64) -> Result<(bool, bool), SqlError> {
    let any = |table: &str, condition: &str| -> Result<bool, SqlError> {
        conn.query_row(&format!(
            "SELECT EXISTS(SELECT 1 FROM {table} c JOIN __sys_tables t ON t.object_id=c.parent_object_id
             JOIN main.sqlite_master m ON m.type='table' AND m.name=t.physical_name COLLATE NOCASE
             WHERE c.is_disabled=1 AND ({condition})
             AND instr(upper(m.sql), upper('CONSTRAINT \"'||replace(c.name,'\"','\"\"')||'\" '))>0)"),
            [object_id], |r| r.get(0)).map_err(storage_error)
    };
    Ok((any(CHECKS, "c.parent_object_id=?1")?, any(KEYS, "c.parent_object_id=?1 OR c.referenced_object_id=?1")?))
}

/// Disable the foreign keys that use an index. Return their names and tables.
pub fn disable_references(conn: &Connection, object_id: i64, index_id: i64) -> Result<Vec<(String, String)>, SqlError> {
    let mut stmt = conn.prepare(
        "SELECT f.object_id, f.name, t.name, t.physical_name FROM __sys_fks f JOIN __sys_tables t ON t.object_id=f.parent_object_id
         WHERE f.referenced_object_id=?1 AND f.key_index_id=?2 ORDER BY f.object_id DESC").map_err(storage_error)?;
    let found = stmt.query_map([object_id, index_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .and_then(Iterator::collect::<Result<Vec<(i64, String, String, String)>, _>>).map_err(storage_error)?;
    let mut disabled = Vec::with_capacity(found.len());
    for (id, name, table, physical) in found {
        mark(conn, KEYS, id, true, true)?;
        detach(conn, &physical, std::slice::from_ref(&name))?;
        disabled.push((name, table));
    }
    Ok(disabled)
}

/// Remove the storage of a PRIMARY KEY or UNIQUE constraint that stays in the catalog.
pub fn disable_key(conn: &Connection, meta: &TableMeta, name: &str, primary: bool) -> Result<(), SqlError> {
    if !keys::drop_key(conn, meta, name, primary)? {
        detach(conn, &meta.physical_name, &[name.to_owned()])?;
    }
    Ok(())
}

/// Create the storage of a disabled key again.
pub fn enable_key(conn: &Connection, meta: &TableMeta, name: &str, index_id: i64, primary: bool) -> Result<(), SqlError> {
    let columns = key_columns(conn, meta, index_id)?;
    conn.execute_batch(&keys::storage_index_sql(meta, name, &columns)).map_err(|e| {
        if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
            keys::duplicate_key(conn, meta, name, &columns, None)
        } else {
            storage_error(e)
        }
    })?;
    create_null_guard(conn, meta, name, &columns, None, true)?;
    if primary {
        conn.execute(
            "UPDATE __sys_columns SET is_primary_key=1 WHERE object_id=?1 AND column_id IN
             (SELECT column_id FROM __sys_index_columns WHERE object_id=?1 AND index_id=?2)",
            params![meta.object_id, index_id]).map_err(storage_error)?;
    }
    Ok(())
}

fn key_columns(conn: &Connection, meta: &TableMeta, index_id: i64) -> Result<Vec<String>, SqlError> {
    let mut stmt = conn.prepare(
        "SELECT c.name FROM __sys_index_columns k JOIN __sys_columns c ON c.object_id=k.object_id AND c.column_id=k.column_id
         WHERE k.object_id=?1 AND k.index_id=?2 AND k.is_included_column=0 ORDER BY k.key_ordinal").map_err(storage_error)?;
    stmt.query_map([meta.object_id, index_id], |r| r.get(0)).and_then(Iterator::collect).map_err(storage_error)
}

/// The error of a unique index that cannot be built from the rows.
pub fn duplicate_index_key(conn: &Connection, meta: &TableMeta, name: &str, index_id: i64, filter: Option<&str>) -> SqlError {
    match key_columns(conn, meta, index_id) {
        Ok(columns) => keys::duplicate_key(conn, meta, name, &columns, filter),
        Err(e) => e,
    }
}
