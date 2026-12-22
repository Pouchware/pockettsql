//! Columnstore and XML indexes, and CREATE INDEX with DROP_EXISTING. A
//! columnstore or XML index is an entry of the catalog only: the rows stay in
//! their table and every query reads them there.

use pockettsql_catalog::TableMeta;
use pockettsql_parser::{CreateIndexStmt, Expr, IndexKind, XmlIndexPurpose};
use pockettsql_types::{SqlError, SqlType, collation::Name};
use rusqlite::{Connection, OptionalExtension, params};

use super::{alter_index::storage_error, definition, keys};

/// The value of sys.indexes.type for an index that is not a B-tree.
const XML: i64 = 3;
const FIRST_XML_ID: i64 = 256_000;

fn named_columns(stmt: &CreateIndexStmt) -> impl Iterator<Item = (&str, bool)> {
    stmt.columns.iter().filter_map(|key| match &key.expr {
        Expr::Ident(name) | Expr::QuotedIdent(name) => Some((name.as_str(), key.asc)),
        Expr::CompoundIdent(parts) => parts.last().map(|name| (name.as_str(), key.asc)),
        _ => None,
    })
}

fn failure_state(kind: &IndexKind) -> u8 {
    match kind {
        IndexKind::PrimaryXml => 201,
        IndexKind::SecondaryXml { .. } => 202,
        _ => 1,
    }
}

/// Error 1913 when the table has an index of this name.
pub(super) fn require_new_name(conn: &Connection, meta: &TableMeta, stmt: &CreateIndexStmt) -> Result<(), SqlError> {
    let taken: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM __sys_indexes WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
        params![meta.object_id, stmt.name], |r| r.get(0)).map_err(storage_error)?;
    if !taken {
        return Ok(());
    }
    Err(SqlError::new(1913, 16, failure_state(&stmt.kind), format!(
        "The operation failed because an index or statistics with name '{}' already exists on table '{}'.",
        stmt.name, stmt.table.display())))
}

/// The id of the index that a CREATE INDEX statement makes.
pub(super) fn allocate_id(conn: &Connection, meta: &TableMeta, stmt: &CreateIndexStmt) -> Result<i32, SqlError> {
    keys::allocate_index_id(conn, meta, stmt.clustered).map_err(|mut error| {
        // The server repeats the name of the table as the statement wrote it.
        error.message = error.message.replacen(&format!("'{}.{}'", meta.schema_name, meta.table_name), &format!("'{}'", stmt.table.display()), 1);
        error
    })
}

/// Make the index of a constraint the clustered index of its table.
fn make_clustered(conn: &Connection, object_id: i64, from: i32, to: i32) -> Result<(), SqlError> {
    let referenced: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM __sys_fks WHERE referenced_object_id = ?1 AND key_index_id = ?2)", params![object_id, from], |r| r.get(0))
        .map_err(storage_error)?;
    if referenced {
        return Err(SqlError::new(1930, 16, 1,
            "Cannot convert a nonclustered index to a clustered index because a foreign key constraint references the index. Remove the foreign key constraint and then retry the operation."));
    }
    for sql in [
        "UPDATE __sys_indexes SET index_id = ?3, is_clustered = 1 WHERE object_id = ?1 AND index_id = ?2",
        "UPDATE __sys_index_columns SET index_id = ?3 WHERE object_id = ?1 AND index_id = ?2",
        "UPDATE __sys_fulltext_indexes SET unique_index_id = ?3 WHERE object_id = ?1 AND unique_index_id = ?2",
    ] {
        conn.execute(sql, params![object_id, from, to]).map_err(storage_error)?;
    }
    Ok(())
}

/// What DROP_EXISTING leaves to do.
pub(super) enum Replaced {
    /// The new index takes this id when it stays on the same side of the
    /// clustered index.
    Index(Option<i32>),
    /// The index of a constraint already has the definition.
    Constraint,
}

/// Remove the index that DROP_EXISTING names.
pub(super) fn replace(
    conn: &Connection, meta: &TableMeta, stmt: &CreateIndexStmt, record_catalog: bool,
) -> Result<Replaced, SqlError> {
    if !record_catalog {
        super::alter_index::drop_index_inner(conn, meta, &stmt.name, false)?;
        return Ok(Replaced::Index(None));
    }
    let found: Option<(i32, bool, bool, String)> = conn.query_row(
        "SELECT index_id, COALESCE(is_clustered, is_primary_key), is_primary_key + is_unique_constraint, name
         FROM __sys_indexes WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
        params![meta.object_id, stmt.name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ).optional().map_err(storage_error)?;
    let Some((id, clustered, constraint, name)) = found else {
        return Err(SqlError::new(7999, 16, 9, format!(
            "Could not find any index named '{}' for table '{}'.", stmt.name, stmt.table.display())));
    };
    let mismatch = |state| Err(SqlError::new(1907, 16, state, format!(
        "Cannot recreate index '{name}'. The new index definition does not match the constraint being enforced by the existing index.")));
    let mut moved = None;
    if constraint {
        if stmt.kind != IndexKind::Rows || !stmt.unique || !stmt.included_columns.is_empty() || stmt.where_clause.is_some() {
            return mismatch(1);
        }
        if stmt.clustered && !clustered {
            moved = Some(allocate_id(conn, meta, stmt)?);
        }
        let keys: Vec<(String, bool)> = conn.prepare(
            "SELECT c.name, NOT k.is_descending_key FROM __sys_index_columns k
             JOIN __sys_columns c ON c.object_id = k.object_id AND c.column_id = k.column_id
             WHERE k.object_id = ?1 AND k.index_id = ?2 AND k.key_ordinal > 0 ORDER BY k.key_ordinal")
            .and_then(|mut st| st.query_map(params![meta.object_id, id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .map_err(storage_error)?;
        let same = named_columns(stmt).count() == keys.len()
            && named_columns(stmt).zip(&keys).all(|((name, asc), (known, known_asc))| known.same_name(name) && asc == *known_asc);
        if !same {
            return mismatch(2);
        }
    }
    if clustered && !stmt.clustered {
        return Err(SqlError::new(1925, 16, 2,
            "Cannot convert a clustered index to a nonclustered index by using the DROP_EXISTING option. To change the index type from clustered to nonclustered, delete the clustered index, and then create a nonclustered index by using two separate statements."));
    }
    if constraint {
        if let Some(to) = moved {
            make_clustered(conn, meta.object_id, id, to)?;
        }
        return Ok(Replaced::Constraint);
    }
    super::alter_index::drop_index_inner(conn, meta, &stmt.name, true)?;
    Ok(Replaced::Index((clustered == stmt.clustered).then_some(id)))
}

fn missing_column(name: &str, state: u8) -> SqlError {
    SqlError::new(1911, 16, state, format!("Column name '{name}' does not exist in the target table or view."))
}

/// Create a columnstore or XML index.
pub(super) fn create(
    conn: &Connection, meta: &TableMeta, stmt: &CreateIndexStmt, filter: Option<&str>, kept: Option<i32>, record_catalog: bool,
) -> Result<(), SqlError> {
    match &stmt.kind {
        IndexKind::Columnstore => create_columnstore(conn, meta, stmt, filter, kept, record_catalog),
        kind => create_xml(conn, meta, stmt, kind, record_catalog),
    }
}

/// The types that a columnstore cannot hold. Only a clustered one can hold a
/// type of up to 2 GB.
fn stored_in_columnstore(ty: &SqlType, clustered: bool) -> bool {
    match ty {
        SqlType::VarChar(None) | SqlType::NVarChar(None) | SqlType::VarBinary(None) => clustered,
        SqlType::Text | SqlType::NText | SqlType::Image | SqlType::Xml | SqlType::SqlVariant | SqlType::RowVersion
        | SqlType::HierarchyId | SqlType::Geometry | SqlType::Geography => false,
        _ => true,
    }
}

fn create_columnstore(
    conn: &Connection, meta: &TableMeta, stmt: &CreateIndexStmt, filter: Option<&str>, kept: Option<i32>, record_catalog: bool,
) -> Result<(), SqlError> {
    let mut columns = Vec::new();
    for (name, _) in named_columns(stmt) {
        columns.push(meta.columns.iter().find(|c| c.name.same_name(name)).ok_or_else(|| missing_column(name, 1))?);
    }
    if stmt.clustered {
        columns = meta.columns.iter().filter(|c| !c.is_computed).collect();
    }
    if let Some(column) = columns.iter().find(|c| !stored_in_columnstore(&c.sql_type, stmt.clustered)) {
        return Err(SqlError::new(35343, 16, 1, format!(
            "The statement failed. Column '{}' has a data type that cannot participate in a columnstore index.", column.name)));
    }
    if !record_catalog {
        return Ok(());
    }
    require_new_name(conn, meta, stmt)?;
    let (clustered, columnstore): (bool, bool) = conn.query_row(
        "SELECT COALESCE(MAX(COALESCE(is_clustered, is_primary_key)), 0), COALESCE(MAX(COALESCE(kind, 0) IN (5, 6)), 0)
         FROM __sys_indexes WHERE object_id = ?1", [meta.object_id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(storage_error)?;
    if stmt.clustered && clustered {
        return Err(SqlError::new(35372, 16, 3, format!(
            "You cannot create more than one clustered index on table '{}'. Consider creating a new clustered index using 'with (drop_existing = on)' option.",
            stmt.table.display())));
    }
    if columnstore {
        return Err(SqlError::new(35339, 16, 1, "Multiple columnstore indexes are not supported."));
    }
    let id = match kept {
        Some(id) => id,
        None => keys::allocate_index_id(conn, meta, stmt.clustered)?,
    };
    // A clustered columnstore holds every column, also one that is added
    // later. The views read them from the table.
    let listed: &[_] = if stmt.clustered { &[] } else { &columns };
    conn.execute(
        "INSERT INTO __sys_indexes (object_id, index_id, name, has_filter, filter_definition, tsql_filter, columns_json, is_clustered, kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![meta.object_id, id, stmt.name, filter.is_some(), filter,
            stmt.where_clause.as_ref().and_then(definition::filter_definition),
            listed.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(","),
            stmt.clustered, if stmt.clustered { 5 } else { 6 }]).map_err(storage_error)?;
    for (at, column) in listed.iter().enumerate() {
        add_column(conn, meta, id.into(), at + 1, column.column_id, true)?;
    }
    super::partitions::place_index(conn, meta, &stmt.name, stmt.data_space.as_ref())
}

fn add_column(conn: &Connection, meta: &TableMeta, index: i64, at: usize, column: i32, included: bool) -> Result<(), SqlError> {
    conn.execute(
        "INSERT INTO __sys_index_columns (object_id, index_id, index_column_id, column_id, key_ordinal, is_descending_key, is_included_column)
         VALUES (?1, ?2, ?3, ?4, 0, 0, ?5)",
        params![meta.object_id, index, at as i64, column, included]).map(drop).map_err(storage_error)
}

fn create_xml(
    conn: &Connection, meta: &TableMeta, stmt: &CreateIndexStmt, kind: &IndexKind, record_catalog: bool,
) -> Result<(), SqlError> {
    let state = failure_state(kind);
    let table = stmt.table.display();
    let name = named_columns(stmt).next().map_or("", |(name, _)| name);
    let column = meta.columns.iter().find(|c| c.name.same_name(name)).ok_or_else(|| missing_column(name, state))?;
    if let IndexKind::PrimaryXml = kind
        && column.sql_type != SqlType::Xml
    {
        return Err(SqlError::new(6330, 16, state, format!(
            "Column '{name}' on table '{table}' is not of type XML, which is required to create an XML index on it.")));
    }
    if !record_catalog {
        return Ok(());
    }
    require_new_name(conn, meta, stmt)?;
    // The primary index of a column has no index that it uses.
    let primary = |filter: &str, value: &dyn rusqlite::ToSql| conn.query_row(
        &format!("SELECT i.index_id, i.name, k.column_id FROM __sys_indexes i
            JOIN __sys_index_columns k ON k.object_id = i.object_id AND k.index_id = i.index_id
            WHERE i.object_id = ?1 AND i.kind = 3 AND i.using_xml_index IS NULL AND {filter}"),
        params![meta.object_id, value], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i32>(2)?)),
    ).optional().map_err(storage_error);
    let (using, purpose) = match kind {
        IndexKind::SecondaryXml { using, purpose } => {
            let (id, _, indexed) = primary("i.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS", using)?.ok_or_else(|| SqlError::new(6333, 16, state, format!(
                "Could not find PRIMARY XML index named '{using}' on table '{table}'")))?;
            if indexed != column.column_id {
                return Err(SqlError::new(6344, 16, 1, format!(
                    "The primary xml index '{using}' does not exist on table '{table}' column '{name}'.")));
            }
            (Some(id), Some(match purpose {
                XmlIndexPurpose::Path => "P",
                XmlIndexPurpose::Value => "V",
                XmlIndexPurpose::Property => "R",
            }))
        }
        _ => {
            if let Some((_, known, _)) = primary("k.column_id = ?2", &column.column_id)? {
                return Err(SqlError::new(6331, 16, state, format!(
                    "Primary XML Index '{known}' already exists on column '{name}' on table '{table}', and multiple Primary XML Indexes per column are not allowed.")));
            }
            let keyed: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM __sys_indexes i WHERE i.object_id = ?1 AND i.is_primary_key = 1 AND COALESCE(i.is_clustered, 1) = 1
                    AND (SELECT COUNT(*) FROM __sys_index_columns k WHERE k.object_id = i.object_id AND k.index_id = i.index_id) < 32)",
                [meta.object_id], |r| r.get(0)).map_err(storage_error)?;
            if !keyed {
                return Err(SqlError::new(6332, 16, state, format!(
                    "Table '{table}' needs to have a clustered primary key with less than 32 columns in it in order to create a primary XML index on it.")));
            }
            (None, None)
        }
    };
    let id: i64 = conn.query_row(
        "SELECT COALESCE(MAX(index_id) + 1, ?2) FROM __sys_indexes WHERE object_id = ?1 AND index_id >= ?2",
        params![meta.object_id, FIRST_XML_ID], |r| r.get(0)).map_err(storage_error)?;
    conn.execute(
        "INSERT INTO __sys_indexes (object_id, index_id, name, columns_json, is_clustered, kind, using_xml_index, xml_index_purpose)
         VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7)",
        params![meta.object_id, id, stmt.name, column.name, XML, using, purpose]).map_err(storage_error)?;
    add_column(conn, meta, id, 1, column.column_id, false)
}

/// Remove the secondary XML indexes of a primary one.
pub(super) fn drop_secondary(conn: &Connection, meta: &TableMeta, primary: &str) -> Result<(), SqlError> {
    let secondary = "SELECT s.index_id FROM __sys_indexes s JOIN __sys_indexes p ON p.object_id = s.object_id AND p.index_id = s.using_xml_index
        WHERE s.object_id = ?1 AND p.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS";
    for table in ["__sys_index_columns", "__sys_indexes"] {
        conn.execute(&format!("DELETE FROM {table} WHERE object_id = ?1 AND index_id IN ({secondary})"),
            params![meta.object_id, primary]).map_err(storage_error)?;
    }
    Ok(())
}

/// A primary key cannot go while an XML index refers to its rows.
pub(super) fn require_no_xml_index(conn: &Connection, meta: &TableMeta, key: &str) -> Result<(), SqlError> {
    let used: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM __sys_indexes WHERE object_id = ?1 AND kind = 3)", [meta.object_id], |r| r.get(0)).map_err(storage_error)?;
    if !used {
        return Ok(());
    }
    Err(SqlError::new(3734, 16, 1, format!(
        "Could not drop the primary key constraint '{key}' because the table has an XML or spatial index.")))
}

/// Whether the rows of a table are in a clustered columnstore.
pub fn is_columnstore(conn: &Connection, table: i64) -> Result<bool, SqlError> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM __sys_indexes WHERE object_id = ?1 AND kind = 5)", [table], |r| r.get(0))
        .map_err(storage_error)
}
