//! PRIMARY KEY and UNIQUE constraints of a table that already exists.
use pockettsql_types::collation::Name;
use super::*;

/// A key declaration that a statement adds to a table.
pub(super) struct NewKey<'a> {
    pub name: String,
    pub columns: &'a [String],
    pub descending: &'a [bool],
    pub clustered: Option<bool>,
    pub primary: bool,
    pub ignore_dup_key: bool,
    pub data_space: Option<&'a pockettsql_parser::DataSpace>,
}

fn storage_error(e: rusqlite::Error) -> SqlError {
    let message = e.to_string();
    SqlError::from_storage_function(&message).unwrap_or_else(|| SqlError::internal(message))
}

pub(crate) fn is_key_type(ty: &SqlType) -> bool {
    !matches!(ty, SqlType::VarChar(None) | SqlType::NVarChar(None) | SqlType::VarBinary(None)
        | SqlType::Text | SqlType::NText | SqlType::Image | SqlType::Xml | SqlType::Json
        | SqlType::Geometry | SqlType::Geography | SqlType::Vector(_))
}

/// Check the columns of a key in the order in which the server reports them.
/// `find` returns the type of a column and whether it was declared to accept NULL.
pub(super) fn check_key_columns(
    table: &str, columns: &[String], primary: bool, find: impl Fn(&str) -> Option<(SqlType, bool)>,
) -> Result<(), SqlError> {
    for (i, name) in columns.iter().enumerate() {
        let Some((ty, nullable)) = find(name) else {
            return Err(SqlError::constraint_creation(1911, 1, format!(
                "Column name '{name}' does not exist in the target table or view.")));
        };
        if columns[..i].iter().any(|c| c.same_name(name)) {
            return Err(SqlError::constraint_creation(1909, 1, format!(
                "Cannot use duplicate column names in index. Column name '{name}' listed more than once.")));
        }
        if primary && nullable {
            return Err(SqlError::constraint_creation(8111, 1, format!(
                "Cannot define PRIMARY KEY constraint on nullable column in table '{table}'.")));
        }
        if !is_key_type(&ty) {
            return Err(SqlError::constraint_creation(1919, 1, format!(
                "Column '{name}' in table '{table}' is of a type that is invalid for use as a key column in an index.")));
        }
    }
    Ok(())
}

/// The largest key of an index in bytes.
pub fn key_size_limit(clustered: bool) -> i32 {
    if clustered { 900 } else { 1700 }
}

/// Fixed-length columns alone may not exceed the limit. Variable-length
/// columns only cause a warning.
pub(super) fn check_key_size(
    name: &str, types: impl Iterator<Item = SqlType>, clustered: bool,
) -> Result<(), SqlError> {
    let fixed: i32 = types
        .filter(|ty| !matches!(ty, SqlType::VarChar(_) | SqlType::NVarChar(_) | SqlType::VarBinary(_)
            | SqlType::SqlVariant | SqlType::HierarchyId | SqlType::UserDefined(_)))
        .map(|ty| i32::from(ty.max_length_bytes())).sum();
    let limit = key_size_limit(clustered);
    if fixed <= limit {
        return Ok(());
    }
    let kind = if clustered { "clustered" } else { "nonclustered" };
    Err(SqlError::constraint_creation(1944, 1, format!(
        "Index '{name}' was not created because the index key size is at least {fixed} bytes. The {kind} index key size cannot exceed {limit} bytes. If the index key includes implicit key columns, the index key size cannot exceed 2600 bytes.")))
}

pub(super) fn index_storage_name(meta: &TableMeta, name: &str) -> String {
    format!("{}__{}", meta.physical_name, name.to_ascii_lowercase())
}

/// Allocate the lowest vacant nonclustered id. Existing ids may be
/// referenced by foreign keys and must never be compacted after DROP.
pub(super) fn allocate_index_id(conn: &Connection, meta: &TableMeta, clustered: bool) -> Result<i32, SqlError> {
    let (occupied, next): (Option<String>, i32) = conn.query_row(
        "WITH used AS (SELECT index_id, name FROM __sys_indexes WHERE object_id=?1),
              candidates(id) AS (SELECT 2 UNION ALL SELECT index_id+1 FROM used WHERE index_id>=2)
         SELECT (SELECT COALESCE(name,'') FROM used WHERE index_id=1), MIN(id)
         FROM candidates WHERE id NOT IN (SELECT index_id FROM used)",
        [meta.object_id], |r| Ok((r.get(0)?, r.get(1)?)),
    ).map_err(storage_error)?;
    match occupied {
        Some(name) if clustered => Err(SqlError::new(1902, 16, 3, format!(
            "Cannot create more than one clustered index on table '{}.{}'. Drop the existing clustered index '{name}' before creating another.",
            meta.schema_name, meta.table_name))),
        _ => Ok(if clustered { 1 } else { next }),
    }
}

/// The error for the first key value that the existing rows repeat.
pub(super) fn duplicate_key(
    conn: &Connection, meta: &TableMeta, index: &str, columns: &[String], filter: Option<&str>,
) -> SqlError {
    let list = columns.iter().map(|c| sqlite_ident(c)).collect::<Vec<_>>().join(", ");
    let filter = filter.map(|f| format!(" WHERE {f}")).unwrap_or_default();
    let types: Vec<_> = columns.iter()
        .filter_map(|name| meta.columns.iter().find(|c| c.name.same_name(name)).map(|c| &c.sql_type))
        .collect();
    let keys = columns.iter().zip(&types).map(|(c, ty)| match ty {
        SqlType::VarBinary(_) => format!("tsql_bin_key({})", sqlite_ident(c)),
        _ => sqlite_ident(c),
    }).collect::<Vec<_>>().join(", ");
    let value = conn.query_row(
        &format!("SELECT {list} FROM {}{filter} GROUP BY {keys} HAVING COUNT(*) > 1 ORDER BY {list} LIMIT 1",
            sqlite_table_ref(&meta.physical_name)), [],
        |row| {
            let mut parts = Vec::with_capacity(types.len());
            for (i, ty) in types.iter().enumerate() {
                let value = crate::lower::sqlite_value_to_sql_value(row.get_ref(i)?, ty).unwrap_or(SqlValue::Null);
                parts.push(value.key_text());
            }
            Ok(parts.join(", "))
        },
    ).unwrap_or_default();
    SqlError::new(1505, 16, 1, format!(
        "The CREATE UNIQUE INDEX statement terminated because a duplicate key was found for the object name '{}.{}' and the index name '{index}'. The duplicate key value is ({value}).",
        meta.schema_name, meta.table_name))
        .with_origin(pockettsql_types::error::ErrorOrigin::ColumnRewrite)
}

/// The same error for a constraint also reports that no constraint was created.
pub(super) fn as_constraint(error: SqlError) -> SqlError {
    if matches!(error.number, 1505 | 1902 | 1908) {
        SqlError::constraint_creation(error.number, error.state, error.message)
    } else {
        error
    }
}

/// The statement that creates the separate index of a key.
pub(super) fn storage_index_sql(meta: &TableMeta, name: &str, columns: &[String]) -> String {
    let list = columns.iter().map(|c| sqlite_ident(c)).collect::<Vec<_>>().join(", ");
    let storage = index_storage_name(meta, name);
    let (index, table) = match meta.physical_name.split_once('.') {
        Some((alias, bare)) => (format!("{}.{}", sqlite_ident(alias), sqlite_ident(&storage)), sqlite_ident(bare)),
        None => (sqlite_ident(&storage), sqlite_ident(&meta.physical_name)),
    };
    format!("CREATE UNIQUE INDEX {index} ON {table} ({list})")
}

pub(super) fn add_key(conn: &Connection, meta: &TableMeta, key: &NewKey<'_>) -> Result<(), SqlError> {
    if key.primary {
        require_no_primary_key(conn, meta)?;
    }
    check_key_columns(&meta.table_name, key.columns, key.primary, |name| {
        meta.columns.iter().find(|c| c.name.same_name(name)).map(|c| (c.sql_type.clone(), c.nullable))
    })?;
    determinism::check_indexed(conn, meta, &key.name, key.columns.iter().map(String::as_str)).map_err(as_constraint)?;
    let clustered = match key.clustered {
        Some(clustered) => clustered,
        // A primary key takes the clustered index if the table has none.
        None => key.primary && !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM __sys_indexes WHERE object_id=?1 AND index_id=1)",
            [meta.object_id], |r| r.get::<_, bool>(0)).map_err(storage_error)?,
    };
    let id = allocate_index_id(conn, meta, clustered).map_err(as_constraint)?;
    check_key_size(&key.name, key.columns.iter().filter_map(|name|
        meta.columns.iter().find(|c| c.name.same_name(name)).map(|c| c.sql_type.clone())), clustered)?;
    conn.execute_batch(&storage_index_sql(meta, &key.name, key.columns)).map_err(|e| {
        if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
            as_constraint(duplicate_key(conn, meta, &key.name, key.columns, None))
        } else {
            storage_error(e)
        }
    })?;
    create_null_guard(conn, meta, &key.name, key.columns, None, true).map_err(as_constraint)?;
    conn.execute(
        "INSERT INTO __sys_indexes (object_id, index_id, name, is_unique, is_primary_key, is_unique_constraint, columns_json, is_clustered, ignore_dup_key)
         VALUES (?1, ?2, ?3, 1, ?5, NOT ?5, ?4, ?2=1, ?6)",
        params![meta.object_id, id, key.name, key.columns.join(","), key.primary, key.ignore_dup_key],
    ).map_err(storage_error)?;
    for (i, name) in key.columns.iter().enumerate() {
        conn.execute(
            "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key)
             SELECT ?1, ?2, ?3, column_id, ?3, ?5 FROM __sys_columns
             WHERE object_id=?1 AND name=?4 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![meta.object_id, id, (i + 1) as i32, name, key.descending.get(i).copied().unwrap_or(false)],
        ).map_err(storage_error)?;
        if key.primary {
            conn.execute(
                "UPDATE __sys_columns SET is_primary_key=1
                 WHERE object_id=?1 AND name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![meta.object_id, name],
            ).map_err(storage_error)?;
        }
    }
    partitions::place_index(conn, meta, &key.name, key.data_space).map_err(as_constraint)?;
    if key.ignore_dup_key {
        refresh_ignored_keys(conn, meta)?;
    }
    Ok(())
}

pub(super) fn require_no_primary_key(conn: &Connection, meta: &TableMeta) -> Result<(), SqlError> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM __sys_indexes WHERE object_id=?1 AND is_primary_key=1)",
        [meta.object_id], |r| r.get(0)).map_err(storage_error)?;
    if exists {
        return Err(SqlError::constraint_creation(1779, 0, format!(
            "Table '{}' already has a primary key defined on it.", meta.table_name)));
    }
    Ok(())
}

/// The declaration without its PRIMARY KEY, or None if it has none.
fn without_primary_key(clause: &str) -> Option<String> {
    let text = clause.trim_start();
    if !text.starts_with('"') {
        return None;
    }
    // The key follows the type and NOT NULL, before any expression.
    let name = text[1..].replace("\"\"", "__").find('"')? + 2;
    let (column, rest) = text.split_at(name);
    let rest = if let Some(tail) = rest.strip_prefix(" INTEGER PRIMARY KEY AUTOINCREMENT") {
        format!(" INTEGER NOT NULL{tail}")
    } else {
        let at = rest.find(" PRIMARY KEY")?;
        if rest[..at].contains('(') {
            return None;
        }
        format!("{}{}", &rest[..at], &rest[at + " PRIMARY KEY".len()..])
    };
    Some(format!("{column}{rest}"))
}

fn is_primary_key_clause(clause: &str) -> bool {
    let text = clause.trim_start();
    let body = match text.strip_prefix("CONSTRAINT \"") {
        Some(rest) => match rest.replace("\"\"", "__").find('"') {
            Some(end) => rest[end + 1..].trim_start(),
            None => return false,
        },
        None => text,
    };
    body.starts_with("PRIMARY KEY")
}

/// Drop the storage of a key. Return false if the key is a clause of the
/// table that the caller must remove by its name.
pub(super) fn drop_key(conn: &Connection, meta: &TableMeta, name: &str, primary: bool) -> Result<bool, SqlError> {
    let storage = index_storage_name(meta, name);
    let separate: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type='index' AND name=?1 COLLATE NOCASE AND tbl_name=?2 COLLATE NOCASE)",
        params![storage, meta.physical_name], |r| r.get(0),
    ).map_err(storage_error)?;
    if separate {
        conn.execute_batch(&format!("DROP INDEX main.{}", sqlite_ident(&storage))).map_err(storage_error)?;
    }
    remove_null_guard(conn, meta, name, true)?;
    if !primary {
        return Ok(separate);
    }
    if !separate {
        let mut changed = false;
        let clauses = pockettsql_catalog::schema::table_clauses(conn, &meta.physical_name)?;
        let kept = clauses.into_iter().filter_map(|clause| {
            if is_primary_key_clause(&clause) {
                changed = true;
                return None;
            }
            Some(match without_primary_key(&clause) {
                Some(declaration) => { changed = true; declaration }
                None => clause,
            })
        }).collect::<Vec<_>>();
        if !changed {
            return Err(SqlError::internal("Cannot safely identify the physical primary key."));
        }
        pockettsql_catalog::schema::rebuild_table(conn, &meta.physical_name, &kept, None)?;
    }
    conn.execute("UPDATE __sys_columns SET is_primary_key=0 WHERE object_id=?1", [meta.object_id])
        .map_err(storage_error)?;
    let table = find_table(conn, &meta.schema_name, &meta.table_name)?
        .ok_or_else(|| SqlError::invalid_object(&meta.table_name))?;
    if meta.custom_identity().is_none() && table.custom_identity().is_some() {
        // SQLite counted the identity of the old key. Continue from its value.
        pockettsql_catalog::schema::install_identity_state(conn, &table)?;
        conn.execute("DELETE FROM main.sqlite_sequence WHERE name=?1", [&meta.physical_name])
            .map_err(storage_error)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_leaves_only_its_own_clause() {
        assert_eq!(without_primary_key("\"a\" INTEGER PRIMARY KEY AUTOINCREMENT").unwrap(), "\"a\" INTEGER NOT NULL");
        assert_eq!(without_primary_key("\"a\"\"b\" INT NOT NULL PRIMARY KEY DEFAULT (1)").unwrap(),
            "\"a\"\"b\" INT NOT NULL DEFAULT (1)");
        assert_eq!(without_primary_key("\"a\" TEXT DEFAULT (' PRIMARY KEY')"), None);
        assert!(is_primary_key_clause("CONSTRAINT \"p\"\"k\" PRIMARY KEY (\"a\")"));
        assert!(!is_primary_key_clause("CONSTRAINT \"PRIMARY KEY\" UNIQUE (\"a\")"));
    }
}
