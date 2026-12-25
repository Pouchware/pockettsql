//! Keys with IGNORE_DUP_KEY. An INSERT skips each row that repeats such a key.
//! MERGE and UPDATE report the violation like for any other key.
use pockettsql_types::collation::Name;
use super::*;
use pockettsql_catalog::schema::identity_state_table;

fn storage_error(e: rusqlite::Error) -> SqlError {
    SqlError::internal(e.to_string())
}

/// One trigger serves all such keys of a table, so that renaming an index
/// does not concern it.
pub fn install_ignored_keys(conn: &Connection, meta: &TableMeta, keys: &[Vec<String>]) -> Result<(), SqlError> {
    let (schema, table) = meta.physical_name.split_once('.')
        .unwrap_or((if meta.object_id < 0 { "temp" } else { "main" }, &meta.physical_name));
    let trigger = format!("{}.{}", sqlite_ident(schema), sqlite_ident(&format!("__pql_ignore_{}", meta.object_id)));
    conn.execute_batch(&format!("DROP TRIGGER IF EXISTS {trigger}")).map_err(storage_error)?;
    if keys.is_empty() {
        return Ok(());
    }
    let mut repeated = Vec::with_capacity(keys.len());
    for key in keys {
        let mut terms = Vec::with_capacity(key.len());
        for name in key {
            let column = meta.columns.iter().find(|c| c.name.same_name(name))
                .ok_or_else(|| SqlError::invalid_column(name))?;
            let stored = crate::expr::BoundExpr {
                sql: format!("k.{}", sqlite_ident(&column.name)),
                sql_type: column.sql_type.clone(),
                nullable: column.nullable,
            }.with_key_collation();
            let key = if matches!(column.sql_type, SqlType::VarBinary(_)) { "tsql_bin_key" } else { "" };
            terms.push(format!("{key}({}) IS {key}(NEW.{})", stored.sql, sqlite_ident(&column.name)));
        }
        repeated.push(format!("EXISTS(SELECT 1 FROM {} k WHERE {})", sqlite_ident(table), terms.join(" AND ")));
    }
    // A skipped row uses up its identity value.
    let counter = meta.custom_identity().map(|id| {
        let column = sqlite_ident(&id.name);
        let op = if id.identity_increment < 0 { "<" } else { ">" };
        let state = identity_state_table(meta.object_id).split_once('.').map_or("", |(_, name)| name);
        format!("UPDATE {state} SET last_value=NEW.{column}
                 WHERE object_id={} AND (last_value IS NULL OR NEW.{column} {op} last_value);", meta.object_id)
    }).unwrap_or_default();
    // SQLite can evaluate the operands of AND in either order.
    conn.execute_batch(&format!(
        "CREATE TRIGGER {trigger} BEFORE INSERT ON {}
         WHEN CASE WHEN {} THEN tsql_ignore_duplicate() ELSE 0 END
         BEGIN {counter} SELECT RAISE(IGNORE); END",
        sqlite_ident(table), repeated.join(" OR "))).map_err(storage_error)
}

/// Bring the trigger of a permanent table in line with its catalog.
pub fn refresh_ignored_keys(conn: &Connection, meta: &TableMeta) -> Result<(), SqlError> {
    let keys = conn.prepare(
        "SELECT columns_json FROM __sys_indexes WHERE object_id=?1 AND ignore_dup_key=1 AND is_disabled=0 ORDER BY index_id")
        .and_then(|mut stmt| stmt.query_map([meta.object_id], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>())
        .map_err(storage_error)?;
    let keys: Vec<Vec<String>> = keys.iter().map(|k| k.split(',').map(str::to_owned).collect()).collect();
    let mut meta = meta.clone();
    // SQLite does not count a skipped row, so the table needs its own counter.
    if !keys.is_empty() && meta.custom_identity().is_none() && meta.columns.iter().any(|c| c.is_identity) {
        meta.counts_identity = true;
        pockettsql_catalog::schema::install_identity_state(conn, &meta)?;
    }
    install_ignored_keys(conn, &meta, &keys)
}

/// The keys of a temporary table that skip repeated rows.
pub fn declared_ignored_keys<'a>(
    columns: &[ColumnDef], constraints: &[TableConstraint], indexes: impl IntoIterator<Item = &'a CreateIndexStmt>,
) -> Vec<Vec<String>> {
    let mut keys: Vec<Vec<String>> = columns.iter()
        .filter(|c| c.ignore_dup_key).map(|c| vec![c.name.clone()]).collect();
    keys.extend(constraints.iter().filter_map(|constraint| match constraint {
        TableConstraint::PrimaryKey { columns, ignore_dup_key: true, .. }
        | TableConstraint::Unique { columns, ignore_dup_key: true, .. } => Some(columns.clone()),
        _ => None,
    }));
    keys.extend(indexes.into_iter().filter(|i| i.ignore_dup_key).map(|index| {
        index.columns.iter().filter_map(|c| match &c.expr {
            Expr::Ident(name) => Some(name.clone()),
            Expr::CompoundIdent(parts) => parts.last().cloned(),
            _ => None,
        }).collect()
    }));
    keys
}
