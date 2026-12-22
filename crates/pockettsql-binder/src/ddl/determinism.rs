//! Computed columns that cannot be stored or indexed.

use pockettsql_types::collation::Name;
use super::*;
use rusqlite::OptionalExtension;
use pockettsql_parser::definition::{called_functions, calls_nondeterministic};

/// A function without SCHEMABINDING counts as non-deterministic.
fn nondeterministic(conn: &Connection, definition: &str) -> Result<bool, SqlError> {
    if calls_nondeterministic(definition) {
        return Ok(true);
    }
    for (schema, name) in called_functions(definition) {
        if let Some(function) = pockettsql_catalog::find_module(conn, &schema, &name, None)? {
            let bound = function.definition.to_ascii_uppercase().contains("SCHEMABINDING");
            if !bound || calls_nondeterministic(&function.definition) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn not_indexable(table: &str, column: &str) -> SqlError {
    SqlError::new(2729, 16, 1, format!(
        "Column '{column}' in table '{table}' cannot be used in an index or statistics or as a partition key because it is non-deterministic."))
}

pub(super) fn check_declared(
    conn: &Connection, table: &str, columns: &[ColumnDef], constraints: &[TableConstraint],
) -> Result<(), SqlError> {
    let key = |name: &str| constraints.iter().any(|c| match c {
        TableConstraint::PrimaryKey { columns, .. } | TableConstraint::Unique { columns, .. } =>
            columns.iter().any(|c| c.same_name(name)),
        _ => false,
    });
    for column in columns {
        let Some(definition) = &column.computed_definition else { continue };
        let indexed = column.is_primary_key || column.is_unique || key(&column.name);
        if !column.persisted && !indexed || !nondeterministic(conn, definition)? {
            continue;
        }
        if column.persisted {
            return Err(SqlError::new(4936, 16, 1, format!(
                "Computed column '{}' in table '{table}' cannot be persisted because the column is non-deterministic.", column.name)));
        }
        let error = not_indexable(&format!("dbo.{table}"), &column.name);
        return Err(SqlError::constraint_creation(error.number, 1, error.message));
    }
    Ok(())
}

pub(super) fn check_indexed<'a>(
    conn: &Connection, meta: &TableMeta, index: &str, names: impl Iterator<Item = &'a str>,
) -> Result<(), SqlError> {
    for name in names {
        let Some(column) = meta.columns.iter().find(|c| c.is_computed && c.name.same_name(name)) else { continue };
        let definition: Option<String> = conn.query_row(
            "SELECT computed_definition FROM __sys_columns WHERE object_id=?1 AND column_id=?2",
            params![meta.object_id, column.column_id], |r| r.get(0),
        ).optional().map_err(|e| SqlError::internal(e.to_string()))?.flatten();
        let Some(definition) = definition else { continue };
        let table = format!("{}.{}", meta.schema_name, meta.table_name);
        if nondeterministic(conn, &definition)? {
            return Err(not_indexable(&table, &column.name));
        }
        if matches!(column.sql_type, SqlType::Float | SqlType::Real) && !is_persisted(conn, meta, &column.name)? {
            return Err(SqlError::new(2799, 16, 1, format!(
                "Cannot create index or statistics '{index}' on table '{table}' because the computed column '{}' is imprecise and not persisted. Consider removing column from index or statistics key or marking computed column persisted.",
                column.name)));
        }
    }
    Ok(())
}

fn is_persisted(conn: &Connection, meta: &TableMeta, column: &str) -> Result<bool, SqlError> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo(?1) WHERE name=?2 COLLATE NOCASE AND hidden=3)",
        params![meta.physical_name, column], |r| r.get(0)).map_err(|e| SqlError::internal(e.to_string()))
}
