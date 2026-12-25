//! Computed columns that cannot be stored or indexed.

use pockettsql_types::collation::Name;
use super::*;
use crate::binder::group_windows::children;
use pockettsql_parser::Expr;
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

/// The type of a value where the text of the column shows it.
fn shown_type<'a>(value: &'a Expr, columns: &'a [ColumnDef]) -> Option<&'a SqlType> {
    match value {
        Expr::Cast { sql_type, .. } | Expr::Convert { sql_type, .. } => Some(sql_type),
        Expr::String { .. } => Some(&SqlType::VarChar(None)),
        Expr::Ident(name) | Expr::QuotedIdent(name) => columns.iter()
            .find(|c| c.name.same_name(name) && c.computed_expr.is_none()).map(|c| &c.sql_type),
        _ => None,
    }
}

/// These styles give the same text in every session.
fn is_fixed_style(style: Option<&Expr>) -> bool {
    match style {
        Some(Expr::Int(style)) => match style.parse() {
            Ok(20 | 21) => true,
            Ok(style) => style > 100 && !matches!(style, 106 | 107 | 109 | 113),
            Err(_) => false,
        },
        _ => false,
    }
}

/// A conversion that depends on the language or on the type inside a variant.
fn converts_by_session(value: &mut Expr, columns: &[ColumnDef]) -> bool {
    let (from, to, style) = match value {
        Expr::Cast { expr, sql_type, .. } => (shown_type(expr, columns), Some(&*sql_type), None),
        Expr::Convert { expr, sql_type, style, .. } => (shown_type(expr, columns), Some(&*sql_type), style.as_deref()),
        _ => (None, None, None),
    };
    if let (Some(from), Some(to)) = (from, to) {
        let old = |ty: &SqlType| matches!(ty, SqlType::DateTime | SqlType::SmallDateTime);
        if *from == SqlType::SqlVariant && *to != SqlType::SqlVariant
            || (from.is_string() && to.is_datetime() || old(from) && to.is_string()) && !is_fixed_style(style)
        {
            return true;
        }
    }
    children(value).into_iter().any(|child| converts_by_session(child, columns))
}

fn not_indexable(table: &str, column: &str) -> SqlError {
    SqlError::new(2729, 16, 1, format!(
        "Column '{column}' in table '{table}' cannot be used in an index or statistics or as a partition key because it is non-deterministic."))
}

/// A computed column cannot use another one. `computed` has the names of all.
pub(super) fn check_nested(table: &str, value: &Expr, computed: &[&str]) -> Result<(), SqlError> {
    fn used<'a>(value: &mut Expr, computed: &[&'a str]) -> Option<&'a str> {
        let name = match value {
            Expr::Ident(name) | Expr::QuotedIdent(name) => computed.iter().find(|c| c.same_name(name)).copied(),
            _ => None,
        };
        name.or_else(|| children(value).into_iter().find_map(|child| used(child, computed)))
    }
    match used(&mut value.clone(), computed) {
        Some(name) => Err(SqlError::new(1759, 16, 0, format!(
            "Computed column '{name}' in table '{table}' is not allowed to be used in another computed-column definition."))),
        None => Ok(()),
    }
}

pub(super) fn check_declared(
    conn: &Connection, table: &str, columns: &[ColumnDef], constraints: &[TableConstraint],
) -> Result<(), SqlError> {
    let computed: Vec<&str> = columns.iter().filter(|c| c.computed_expr.is_some()).map(|c| c.name.as_str()).collect();
    for value in columns.iter().filter_map(|c| c.computed_expr.as_ref()) {
        check_nested(table, value, &computed)?;
    }
    let key = |name: &str| constraints.iter().any(|c| match c {
        TableConstraint::PrimaryKey { columns, .. } | TableConstraint::Unique { columns, .. } =>
            columns.iter().any(|c| c.same_name(name)),
        _ => false,
    });
    for column in columns {
        let Some(definition) = &column.computed_definition else { continue };
        let indexed = column.is_primary_key || column.is_unique || key(&column.name);
        if !column.persisted && !indexed
            || !column.computed_expr.clone().is_some_and(|mut value| converts_by_session(&mut value, columns))
                && !nondeterministic(conn, definition)?
        {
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

pub fn is_persisted(conn: &Connection, meta: &TableMeta, column: &str) -> Result<bool, SqlError> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo(?1) WHERE name=?2 COLLATE NOCASE AND hidden=3)",
        params![meta.physical_name, column], |r| r.get(0)).map_err(|e| SqlError::internal(e.to_string()))
}
