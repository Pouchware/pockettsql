//! Change the name of a table, a column, an index or a constraint in the
//! catalog together with the storage objects that contain the name.
use pockettsql_types::collation::Name;
use super::*;

fn storage(error: rusqlite::Error) -> SqlError {
    SqlError::internal(error.to_string())
}

/// SQLite has no statement that renames an index.
fn rename_storage_index(conn: &Connection, meta: &TableMeta, old: &str, new: &str) -> Result<bool, SqlError> {
    use rusqlite::OptionalExtension;
    // The name of an index can contain a dot of its own.
    let schema = meta.physical_name.split_once('.').map(|(alias, _)| alias);
    let bare = |name: &str| schema
        .and_then(|alias| name.strip_prefix(alias)?.strip_prefix('.')).unwrap_or(name).to_owned();
    let (schema, old, new) = (schema.unwrap_or("main"), bare(old), bare(new));
    let sql: Option<String> = conn.query_row(
        &format!("SELECT sql FROM {}.sqlite_master WHERE type='index' AND sql IS NOT NULL AND name=?1 COLLATE NOCASE", sqlite_ident(schema)),
        [&old], |r| r.get(0)).optional().map_err(storage)?;
    let Some(sql) = sql else { return Ok(false) };
    if old == new {
        return Ok(true);
    }
    let quoted = sqlite_ident(&old);
    let at = sql.find(&quoted).ok_or_else(|| SqlError::internal("Cannot identify the name of the physical index."))?;
    let sql = format!("{}{}.{}{}", &sql[..at], sqlite_ident(schema), sqlite_ident(&new), &sql[at + quoted.len()..]);
    conn.execute_batch(&format!("DROP INDEX {}.{quoted}; {sql}", sqlite_ident(schema))).map_err(storage)?;
    Ok(true)
}

/// Give an index or a key constraint another name.
pub fn rename_index(conn: &Connection, meta: &TableMeta, old: &str, new: &str) -> Result<(), SqlError> {
    let constraint: bool = conn.query_row(
        "SELECT is_primary_key OR is_unique_constraint FROM __sys_indexes
         WHERE object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
        params![meta.object_id, old], |r| r.get(0)).map_err(storage)?;
    atomic_ddl(conn, || {
        let found = rename_storage_index(
            conn, meta, &keys::index_storage_name(meta, old), &keys::index_storage_name(meta, new))?;
        let guard = |name: &str| nullable_keys::null_guard_name(meta, name, constraint);
        rename_storage_index(conn, meta, &guard(old), &guard(new))?;
        if constraint && !found {
            rename_clause(conn, meta, old, new)?;
        }
        conn.execute("UPDATE __sys_indexes SET name=?3 WHERE object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![meta.object_id, old, new]).map_err(storage)?;
        constraint_names::forget_generated_name(conn, meta.object_id, old)
    })
}

/// A primary key of one column has no clause of its own.
fn rename_clause(conn: &Connection, meta: &TableMeta, old: &str, new: &str) -> Result<(), SqlError> {
    let prefix = format!("CONSTRAINT {} ", sqlite_ident(old));
    let mut clauses = pockettsql_catalog::schema::table_clauses(conn, &meta.physical_name)?;
    let Some(clause) = clauses.iter_mut()
        .find(|c| c.trim_start().get(..prefix.len()).is_some_and(|start| start.same_name(&prefix)))
    else { return Ok(()) };
    *clause = format!("CONSTRAINT {} {}", sqlite_ident(new), &clause.trim_start()[prefix.len()..]);
    pockettsql_catalog::schema::rebuild_table(conn, &meta.physical_name, &clauses, None)
}

/// `kind` is the type of the constraint in sys.objects.
pub fn rename_constraint(conn: &Connection, meta: &TableMeta, kind: &str, old: &str, new: &str) -> Result<(), SqlError> {
    let (catalog, parent) = match kind {
        "PK" | "UQ" => return rename_index(conn, meta, old, new),
        "C" => ("__sys_check_constraints", "parent_object_id"),
        "F" => ("__sys_fks", "parent_object_id"),
        _ => {
            conn.execute("UPDATE __sys_columns SET default_constraint_name=?3 WHERE object_id=?1 AND column_id=(
                    SELECT parent_column_id FROM __view_sys_default_constraints
                    WHERE parent_object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                params![meta.object_id, old, new]).map_err(storage)?;
            return constraint_names::forget_generated_name(conn, meta.object_id, old);
        }
    };
    atomic_ddl(conn, || {
        rename_clause(conn, meta, old, new)?;
        conn.execute(&format!("UPDATE {catalog} SET name=?3 WHERE {parent}=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS"),
            params![meta.object_id, old, new]).map_err(storage)?;
        constraint_names::forget_generated_name(conn, meta.object_id, old)
    })
}

pub fn rename_table(conn: &Connection, meta: &TableMeta, new: &str) -> Result<(), SqlError> {
    let bare = physical_table_name(&meta.schema_name, new);
    let (schema, old_bare) = meta.physical_name.split_once('.').unwrap_or(("main", &meta.physical_name));
    let physical = if meta.physical_name.contains('.') { format!("{schema}.{bare}") } else { bare.clone() };
    atomic_ddl(conn, || {
        if old_bare != bare {
            conn.execute_batch(&format!("ALTER TABLE {}.{} RENAME TO {}",
                sqlite_ident(schema), sqlite_ident(old_bare), sqlite_ident(&bare))).map_err(storage)?;
        }
        let names = conn.prepare("SELECT name FROM __sys_indexes WHERE object_id=?1 AND name IS NOT NULL")
            .and_then(|mut s| s.query_map([meta.object_id], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>())
            .map_err(storage)?;
        let renamed = TableMeta { physical_name: physical.clone(), ..meta.clone() };
        for name in names {
            rename_storage_index(conn, meta, &keys::index_storage_name(meta, &name), &keys::index_storage_name(&renamed, &name))?;
        }
        conn.execute("UPDATE __sys_tables SET name=?2, physical_name=?3 WHERE object_id=?1",
            params![meta.object_id, new, physical]).map(drop).map_err(storage)
    })
}

/// What keeps a column from being renamed.
pub enum ColumnUse {
    /// A computed column or a CHECK constraint reads it.
    Expression,
    /// A filter of this index reads it.
    Filter(String),
}

pub fn column_use(conn: &Connection, meta: &TableMeta, column: &str) -> Result<Option<ColumnUse>, SqlError> {
    let rows = |sql: &str| conn.prepare(sql)
        .and_then(|mut s| s.query_map([meta.object_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()).map_err(storage);
    for (_, definition) in rows("SELECT name, definition FROM __sys_check_constraints WHERE parent_object_id=?1")? {
        if dependents::uses(&definition, column)? {
            return Ok(Some(ColumnUse::Expression));
        }
    }
    if meta.columns.iter().any(|c| c.is_computed) {
        let clauses = pockettsql_catalog::schema::table_clauses(conn, &meta.physical_name)?;
        for computed in meta.columns.iter().filter(|c| c.is_computed && !c.name.same_name(column)) {
            let quoted = sqlite_ident(&computed.name);
            let definition = clauses.iter().find_map(|sql| sql.trim_start().strip_prefix(&quoted));
            if definition.is_some_and(|sql| dependents::uses(sql, column).unwrap_or(true)) {
                return Ok(Some(ColumnUse::Expression));
            }
        }
    }
    for (index, filter) in rows("SELECT name, filter_definition FROM __sys_indexes WHERE object_id=?1 AND filter_definition IS NOT NULL")? {
        if dependents::uses(&filter, column)? {
            return Ok(Some(ColumnUse::Filter(index)));
        }
    }
    Ok(None)
}

/// SQLite changes the name in the indexes, keys and triggers. The catalog
/// also stores lists of column names.
pub fn rename_column(conn: &Connection, meta: &TableMeta, old: &str, new: &str) -> Result<(), SqlError> {
    const LISTS: [(&str, &str, &str); 4] = [
        ("__sys_indexes", "columns_json", "object_id"),
        ("__sys_user_stats", "columns_json", "object_id"),
        ("__sys_fks", "parent_columns", "parent_object_id"),
        ("__sys_fks", "referenced_columns", "referenced_object_id"),
    ];
    atomic_ddl(conn, || {
        if meta.versioning == pockettsql_catalog::schema::Versioning::Current {
            rename_column(conn, &super::system_versioning::history_of(conn, meta)?, old, new)?;
        }
        conn.execute_batch(&format!("ALTER TABLE {} RENAME COLUMN {} TO {}",
            sqlite_table_ref(&meta.physical_name), sqlite_ident(old), sqlite_ident(new))).map_err(storage)?;
        conn.execute("UPDATE __sys_columns SET name=?3 WHERE object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![meta.object_id, old, new]).map_err(storage)?;
        for (table, field, owner) in LISTS {
            let rows = conn.prepare(&format!("SELECT rowid, {field} FROM {table} WHERE {owner}=?1"))
                .and_then(|mut s| s.query_map([meta.object_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<Result<Vec<_>, _>>()).map_err(storage)?;
            for (id, list) in rows {
                let changed = list.split(',')
                    .map(|name| if name.trim().same_name(old) { new } else { name })
                    .collect::<Vec<_>>().join(",");
                if changed != list {
                    conn.execute(&format!("UPDATE {table} SET {field}=?2 WHERE rowid=?1"), params![id, changed]).map_err(storage)?;
                }
            }
        }
        Ok(())
    })
}
