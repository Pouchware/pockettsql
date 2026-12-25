use pockettsql_types::collation::Name;
use super::*;

const UQ_GUARD: &str = "__uq_null_";
const IX_GUARD: &str = "__ix_null_";

// SQLite allows repeated NULL keys. Keep the ordinary index for lookups and
// foreign keys, and index just the rows where its uniqueness check is missing.
// It also takes binary values as different that differ only in the zeros at the
// end. Such a key needs the second index for every row.
pub fn null_guard_identity(index: &str) -> Option<(i64, &str, bool)> {
    let (rest, constraint) = if let Some(rest) = index.strip_prefix(UQ_GUARD) {
        (rest, true)
    } else {
        (index.strip_prefix(IX_GUARD)?, false)
    };
    let (oid, name) = rest.split_once('_')?;
    Some((oid.parse().ok()?, name, constraint))
}

pub(super) fn null_guard_name(meta: &TableMeta, name: &str, constraint: bool) -> String {
    let prefix = if constraint { UQ_GUARD } else { IX_GUARD };
    format!("{prefix}{}_{}", meta.object_id, name.to_ascii_lowercase())
}

fn qualified(meta: &TableMeta, name: &str, constraint: bool) -> String {
    let schema = meta
        .physical_name
        .split_once('.')
        .map_or(if meta.object_id < 0 { "temp" } else { "main" }, |(s, _)| s);
    let index = null_guard_name(meta, name, constraint);
    format!("{}.{}", sqlite_ident(schema), sqlite_ident(&index))
}

pub fn remove_null_guard(
    conn: &Connection,
    meta: &TableMeta,
    name: &str,
    constraint: bool,
) -> Result<(), SqlError> {
    let index = qualified(meta, name, constraint);
    conn.execute_batch(&format!("DROP INDEX IF EXISTS {index}"))
        .map_err(|e| SqlError::internal(e.to_string()))
}

pub fn create_null_guard(
    conn: &Connection,
    meta: &TableMeta,
    name: &str,
    columns: &[String],
    filter: Option<&str>,
    constraint: bool,
) -> Result<(), SqlError> {
    let mut terms = Vec::new();
    let mut predicate = Vec::new();
    let mut every_row = false;
    for column in columns {
        let col = meta
            .columns
            .iter()
            .find(|c| c.name.same_name(column))
            .ok_or_else(|| SqlError::internal("Unknown UNIQUE key column"))?;
        let id = sqlite_ident(column);
        let binary = matches!(col.sql_type, SqlType::VarBinary(_));
        every_row |= binary;
        let value = if binary { format!("tsql_bin_key({id})") } else { id.clone() };
        if !col.nullable || col.is_primary_key {
            terms.push(value);
            continue;
        }
        // A separate discriminator keeps NULL distinct from zero or empty text.
        predicate.push(format!("{id} IS NULL"));
        terms.push(format!("({id} IS NULL)"));
        let collation = col.sql_type.storage_key_collation()
            .or(col.collation_name.as_deref().map(|name| pockettsql_types::collation::comparison_name(name, &col.sql_type)))
            .map(|c| format!(" COLLATE {}", sqlite_ident(c)))
            .unwrap_or_default();
        terms.push(format!("IFNULL({value}, 0){collation}"));
    }
    if every_row {
        predicate = vec!["1".to_owned()];
    }
    if predicate.is_empty() {
        return Ok(());
    }
    let filter_text = filter.filter(|s| !s.is_empty());
    let filter = filter_text
        .map(|s| format!(" AND ({s})"))
        .unwrap_or_default();
    let index = qualified(meta, name, constraint);
    let table = meta
        .physical_name
        .split_once('.')
        .map_or(meta.physical_name.as_str(), |(_, t)| t);
    conn.execute_batch(&format!(
        "CREATE UNIQUE INDEX {index} ON {} ({}) WHERE ({}){filter}",
        sqlite_ident(table),
        terms.join(", "),
        predicate.join(" OR ")
    ))
    .map_err(|e| {
        if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
            keys::duplicate_key(conn, meta, name, columns, filter_text)
        } else {
            SqlError::internal(e.to_string())
        }
    })
}
