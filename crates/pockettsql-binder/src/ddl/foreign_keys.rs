//! Checks of a foreign key before the statement that declares it stores it.
use pockettsql_types::collation::Name;
use super::*;
use pockettsql_parser::ForeignKeyRef;

pub(super) struct Declaration<'a> {
    pub name: &'a str,
    /// The referencing table as the statement wrote it.
    pub table: &'a ObjectName,
    pub columns: &'a [String],
    pub target: &'a ForeignKeyRef,
}

fn failed(number: i32, message: String) -> SqlError {
    SqlError::constraint_creation(number, 0, message)
}

/// Count columns and find repeats. The server does this before it reads the catalog.
pub(super) fn check_column_count(key: &Declaration<'_>) -> Result<(), SqlError> {
    let table = key.table.display();
    if key.target.repeated {
        return Err(SqlError::new(8148, 16, 0, format!(
            "More than one column FOREIGN KEY constraint specified for column '{}', table '{table}'.", key.columns[0])));
    }
    let count = SqlError::new(8139, 16, 0, format!(
        "Number of referencing columns in foreign key differs from number of referenced columns, table '{table}'."));
    let repeats = key.columns.iter().enumerate()
        .any(|(i, name)| key.columns[..i].iter().any(|c| c.same_name(name)));
    if repeats {
        return Err(SqlError::new(8136, 16, 1, format!(
            "Duplicate columns specified in FOREIGN KEY constraint key list, table '{table}'.")).followed_by(count));
    }
    if !key.target.columns.is_empty() && key.target.columns.len() != key.columns.len() {
        return Err(count);
    }
    Ok(())
}

fn same_type(a: &SqlType, b: &SqlType) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

/// Resolve the referenced table and key columns.
pub(super) fn resolve(
    conn: &Connection, child: &TableMeta, key: &Declaration<'_>,
) -> Result<(TableMeta, Vec<String>), SqlError> {
    check_column_count(key)?;
    let (name, shown, table) = (key.name, key.target.table.display(), &child.table_name);
    let schema = key.target.table.schema_name().unwrap_or("dbo");
    let Some(target) = find_table(conn, schema, key.target.table.table_name())? else {
        let view: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM __view_sys_objects o JOIN __sys_schemas s ON s.schema_id=o.schema_id
             WHERE s.name=?1 COLLATE SQL_Latin1_General_CP1_CI_AS AND o.name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS)",
            params![schema, key.target.table.table_name()], |r| r.get(0),
        ).map_err(|e| SqlError::internal(e.to_string()))?;
        return Err(if view && !schema.eq_ignore_ascii_case("sys") {
            failed(1768, format!("Foreign key '{name}' references object '{shown}' which is not a user table."))
        } else {
            failed(1767, format!("Foreign key '{name}' references invalid table '{shown}'."))
        });
    };
    let mut own = Vec::with_capacity(key.columns.len());
    for column in key.columns {
        own.push(child.columns.iter().find(|c| c.name.same_name(column)).ok_or_else(|| {
            SqlError::constraint_creation(1769, 1, format!(
                "Foreign key '{name}' references invalid column '{column}' in referencing table '{table}'."))
        })?);
    }
    let names = if key.target.columns.is_empty() {
        let mut stmt = conn.prepare(
            "SELECT c.name FROM __sys_indexes i JOIN __sys_index_columns k
             ON k.object_id=i.object_id AND k.index_id=i.index_id
             JOIN __sys_columns c ON c.object_id=k.object_id AND c.column_id=k.column_id
             WHERE i.object_id=?1 AND i.is_primary_key=1 ORDER BY k.key_ordinal"
        ).map_err(|e| SqlError::internal(e.to_string()))?;
        let names = stmt.query_map([target.object_id], |row| row.get::<_, String>(0))
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if names.is_empty() {
            return Err(failed(1773, format!(
                "Foreign key '{name}' has implicit reference to object '{shown}' which does not have a primary key defined on it.")));
        }
        if names.len() != key.columns.len() {
            return Err(failed(1774, format!(
                "The number of columns in the referencing column list for foreign key '{name}' does not match those of the primary key in the referenced table '{shown}'.")));
        }
        names
    } else {
        key.target.columns.clone()
    };
    for (own, other) in own.iter().zip(&names) {
        let found = target.columns.iter().find(|c| c.name.same_name(other)).ok_or_else(|| {
            failed(1770, format!("Foreign key '{name}' references invalid column '{other}' in referenced table '{shown}'."))
        })?;
        let (from, to) = (format!("{table}.{}", own.name), format!("{shown}.{}", found.name));
        if !same_type(&own.sql_type, &found.sql_type) {
            if !has_key(conn, &target, &names)? {
                return Err(no_matching_key(key));
            }
            return Err(failed(1778, format!(
                "Column '{to}' is not the same data type as referencing column '{from}' in foreign key '{name}'.")));
        }
        if own.sql_type != found.sql_type {
            return Err(failed(1753, format!(
                "Column '{to}' is not the same length or scale as referencing column '{from}' in foreign key '{name}'. Columns participating in a foreign key relationship must be defined with the same length and scale.")));
        }
        if own.collation_name.is_some() && found.collation_name.is_some() && own.collation_name != found.collation_name {
            return Err(failed(1757, format!(
                "Column '{to}' is not of same collation as referencing column '{from}' in foreign key '{name}'.")));
        }
    }
    check_actions(conn, child, &target, key, &own)?;
    Ok((target, names))
}

/// Whether a unique index has exactly these columns.
fn has_key(conn: &Connection, target: &TableMeta, names: &[String]) -> Result<bool, SqlError> {
    let ids = names.iter().filter_map(|name| target.columns.iter().find(|c| c.name.same_name(name)))
        .map(|c| c.column_id.to_string()).collect::<Vec<_>>().join(",");
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM __sys_indexes i WHERE i.object_id = ?1 AND i.is_unique = 1 AND i.is_disabled = 0
            AND i.has_filter = 0 AND (SELECT group_concat(k.column_id, ',' ORDER BY k.key_ordinal) FROM __sys_index_columns k
                WHERE k.object_id = i.object_id AND k.index_id = i.index_id AND k.is_included_column = 0) = ?2)",
        rusqlite::params![target.object_id, ids], |row| row.get(0),
    ).map_err(|e| SqlError::internal(e.to_string()))
}

pub(super) fn no_matching_key(key: &Declaration<'_>) -> SqlError {
    failed(1776, format!(
        "There are no primary or candidate keys in the referenced table '{}' that match the referencing column list in the foreign key '{}'.",
        key.target.table.display(), key.name))
}

fn check_actions(
    conn: &Connection, child: &TableMeta, target: &TableMeta, key: &Declaration<'_>, own: &[&ColumnCatalogMeta],
) -> Result<(), SqlError> {
    let actions = [key.target.on_delete, key.target.on_update];
    let has = |action| actions.contains(&Some(action));
    if has(ReferentialAction::SetNull) && own.iter().any(|c| !c.nullable) {
        return Err(failed(1761, format!(
            "Cannot create the foreign key \"{}\" with the SET NULL referential action, because one or more referencing columns are not nullable.", key.name)));
    }
    if has(ReferentialAction::SetDefault) && own.iter().any(|c| !c.nullable && c.default_expr.is_none()) {
        return Err(failed(1762, format!(
            "Cannot create the foreign key \"{}\" with the SET DEFAULT referential action, because one or more referencing not-nullable columns lack a default constraint.", key.name)));
    }
    // SET NULL and SET DEFAULT update the row, also for a delete.
    let deletes = key.target.on_delete == Some(ReferentialAction::Cascade);
    let updates = key.target.on_update.is_some_and(|action| action != ReferentialAction::NoAction)
        || has(ReferentialAction::SetNull) || has(ReferentialAction::SetDefault);
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM __sys_triggers WHERE parent_object_id = ?1 AND is_instead_of = 1 AND (?2 AND on_delete OR ?3 AND on_update))",
        rusqlite::params![child.object_id, deletes, updates], |row| row.get::<_, bool>(0)).map_err(|e| SqlError::internal(e.to_string()))?
    {
        return Err(failed(1787, format!(
            "Cannot define foreign key constraint '{}' with cascaded DELETE or UPDATE on table '{}' because the table has an INSTEAD OF DELETE or UPDATE TRIGGER defined on it.",
            key.name, child.table_name)));
    }
    // The server follows deletes and updates separately.
    for (action, column) in actions.into_iter().zip(["delete_referential_action", "update_referential_action"]) {
        if action.is_none_or(|a| a == ReferentialAction::NoAction) {
            continue;
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT referenced_object_id, parent_object_id FROM __sys_fks WHERE {column}<>0"
        )).map_err(|e| SqlError::internal(e.to_string()))?;
        let mut edges = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .and_then(|rows| rows.collect::<Result<Vec<(i64, i64)>, _>>())
            .map_err(|e| SqlError::internal(e.to_string()))?;
        edges.push((target.object_id, child.object_id));
        if repeats_a_table(&edges, target.object_id) {
            return Err(failed(1785, format!(
                "Introducing FOREIGN KEY constraint '{}' on table '{}' may cause cycles or multiple cascade paths. Specify ON DELETE NO ACTION or ON UPDATE NO ACTION, or modify other FOREIGN KEY constraints.",
                key.name, child.table_name)));
        }
    }
    Ok(())
}

/// Whether a change of `table` or of a table above it can reach some table twice.
fn repeats_a_table(edges: &[(i64, i64)], table: i64) -> bool {
    let mut above = vec![table];
    let mut next = 0;
    while next < above.len() {
        let current = above[next];
        for (from, to) in edges {
            if *to == current && !above.contains(from) {
                above.push(*from);
            }
        }
        next += 1;
    }
    above.into_iter().any(|start| {
        let mut reached = vec![start];
        let mut next = 0;
        while next < reached.len() {
            let current = reached[next];
            for (from, to) in edges {
                if *from == current {
                    if reached.contains(to) {
                        return true;
                    }
                    reached.push(*to);
                }
            }
            next += 1;
        }
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cascades_may_not_reach_a_table_twice() {
        assert!(!repeats_a_table(&[(1, 2), (2, 3)], 2));
        assert!(repeats_a_table(&[(1, 1)], 1));
        assert!(repeats_a_table(&[(1, 2), (1, 2)], 1));
        assert!(repeats_a_table(&[(1, 2), (2, 1)], 2));
        assert!(repeats_a_table(&[(1, 2), (1, 3), (2, 4), (3, 4)], 3));
        assert!(!repeats_a_table(&[(1, 3), (2, 3)], 2));
    }
}
