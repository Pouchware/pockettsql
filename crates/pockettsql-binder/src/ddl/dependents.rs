//! Objects that use a column and so prevent a change of it.
use pockettsql_types::collation::Name;
use super::*;

/// What ALTER COLUMN changes. DROP COLUMN has none, and every object blocks it.
#[derive(Clone, Copy)]
pub(super) struct ColumnChange {
    /// Same type, length and collation.
    same: bool,
    /// Same variable-length type and collation with at least the old length.
    widens: bool,
    /// Same type name. Precision, scale and length may differ.
    same_family: bool,
    same_collation: bool,
    loses_null: bool,
    gains_null: bool,
}

impl ColumnChange {
    pub(super) fn new(
        (old, old_nullable, old_collation): (&SqlType, bool, Option<&str>),
        (new, nullable, collation): (&SqlType, bool, Option<&str>),
    ) -> Self {
        use SqlType::{NVarChar, VarBinary, VarChar};
        let same_collation = old_collation.is_none() || old_collation == collation;
        let bounded = |ty: &SqlType| match ty {
            VarChar(n) | NVarChar(n) | VarBinary(n) => n.is_some(),
            _ => true,
        };
        let same_family = std::mem::discriminant(old) == std::mem::discriminant(new) && bounded(old) == bounded(new);
        let grows = match (old, new) {
            (VarChar(Some(a)), VarChar(Some(b))) | (NVarChar(Some(a)), NVarChar(Some(b)))
            | (VarBinary(Some(a)), VarBinary(Some(b))) => a <= b,
            _ => false,
        };
        Self {
            same: old == new && same_collation,
            widens: (old == new || grows) && same_collation,
            same_family,
            same_collation,
            loses_null: old_nullable && !nullable,
            gains_null: !old_nullable && nullable,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A module WITH SCHEMABINDING.
    Module,
    Default,
    Computed,
    PrimaryKey,
    /// A UNIQUE constraint, an index or statistics.
    Index,
    Check,
    ForeignKey,
}

fn blocks(kind: Kind, change: Option<ColumnChange>) -> bool {
    let Some(change) = change else { return true };
    match kind {
        Kind::Module => true,
        Kind::Computed => true,
        Kind::Default => !change.same_family,
        Kind::Check => !change.same_family || !change.same_collation,
        Kind::ForeignKey => !change.same,
        Kind::PrimaryKey => !change.widens || change.gains_null,
        Kind::Index => !change.widens || change.loses_null,
    }
}

/// Stored SQL comes from the DDL binder. Column references are delimited
/// identifiers. Do not mistake string literals or function names for them.
pub(super) fn uses(sql: &str, column: &str) -> Result<bool, SqlError> {
    use pockettsql_parser::{TokenKind, tokenize};
    Ok(tokenize(sql)?.iter().any(|t| matches!(&t.kind,
        TokenKind::QuotedIdent(id) | TokenKind::BracketIdent(id) if id.same_name(column))))
}

/// The names of the columns that a stored expression uses, without repeats.
pub(super) fn used_columns<'a>(meta: &'a TableMeta, sql: &str) -> Result<Vec<&'a str>, SqlError> {
    let mut found = Vec::new();
    for column in &meta.columns {
        if uses(sql, &column.name)? {
            found.push(column.name.as_str());
        }
    }
    Ok(found)
}

fn strings(conn: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<(String, String)>, SqlError> {
    let error = |e: rusqlite::Error| SqlError::internal(e.to_string());
    let mut stmt = conn.prepare_cached(sql).map_err(error)?;
    stmt.query_map(args, |r| Ok((r.get(0)?, r.get(1)?))).map_err(error)?.collect::<Result<_, _>>().map_err(error)
}

/// In the order in which the server names them.
fn dependents(conn: &Connection, meta: &TableMeta, column: &ColumnCatalogMeta) -> Result<Vec<(Kind, String)>, SqlError> {
    let (oid, id, name) = (meta.object_id, column.column_id, column.name.as_str());
    let object = |object: &str| format!("The object '{object}' is dependent on column '{name}'.");
    let mut found = Vec::new();
    for (default, _) in strings(conn,
        "SELECT name, '' FROM __view_sys_default_constraints WHERE parent_object_id=?1 AND parent_column_id=?2", params![oid, id])?
    {
        found.push((Kind::Default, object(&default)));
    }
    if meta.columns.iter().any(|c| c.is_computed) {
        let clauses = pockettsql_catalog::schema::table_clauses(conn, &meta.physical_name)?;
        for computed in meta.columns.iter().filter(|c| c.is_computed && c.column_id != id) {
            let quoted = sqlite_ident(&computed.name);
            let definition = clauses.iter().find_map(|sql| sql.trim_start().strip_prefix(&quoted))
                .ok_or_else(|| SqlError::internal("Missing computed column definition."))?;
            if uses(definition, name)? {
                found.push((Kind::Computed, format!("The column '{}' is dependent on column '{name}'.", computed.name)));
            }
        }
    }
    const USES_COLUMN: &str = "EXISTS(SELECT 1 FROM __sys_index_columns k
        WHERE k.object_id=i.object_id AND k.index_id=i.index_id AND k.column_id=?2)";
    for (key, kind) in strings(conn, &format!(
        "SELECT i.name, i.is_primary_key||'' FROM __sys_indexes i
         WHERE i.object_id=?1 AND (i.is_primary_key=1 OR i.is_unique_constraint=1) AND {USES_COLUMN} ORDER BY i.index_id"),
        params![oid, id])?
    {
        found.push((if kind == "1" { Kind::PrimaryKey } else { Kind::Index }, object(&key)));
    }
    for (check, definition) in strings(conn,
        "SELECT name, definition FROM __sys_check_constraints WHERE parent_object_id=?1 ORDER BY rowid", [oid])?
    {
        if uses(&definition, name)? {
            found.push((Kind::Check, object(&check)));
        }
    }
    for (module, _) in strings(conn,
        "SELECT m.name, '' FROM __sys_module_dependencies d JOIN __sys_modules m ON m.object_id=d.object_id
         WHERE d.referenced_id=?1 AND d.column_id=?2 ORDER BY m.object_id", params![oid, id])?
    {
        found.push((Kind::Module, object(&module)));
    }
    for (key, _) in strings(conn,
        "SELECT f.name, '' FROM __sys_fks f WHERE EXISTS(SELECT 1 FROM __sys_fk_columns k WHERE k.constraint_object_id=f.object_id
            AND ((k.parent_object_id=?1 AND k.parent_column_id=?2) OR (k.referenced_object_id=?1 AND k.referenced_column_id=?2)))
         ORDER BY f.object_id", params![oid, id])?
    {
        found.push((Kind::ForeignKey, object(&key)));
    }
    for (index, filter) in strings(conn, &format!(
        "SELECT i.name, CASE WHEN {USES_COLUMN} THEN '*' ELSE COALESCE(i.filter_definition,'') END FROM __sys_indexes i
         WHERE i.object_id=?1 AND i.is_primary_key=0 AND i.is_unique_constraint=0 AND i.name IS NOT NULL ORDER BY i.index_id"),
        params![oid, id])?
    {
        if filter == "*" || uses(&filter, name)? {
            found.push((Kind::Index, format!("The index '{index}' is dependent on column '{name}'.")));
        }
    }
    for (statistics, rest) in strings(conn,
        "SELECT name, columns_json||char(10)||COALESCE(filter_definition,'') FROM __sys_user_stats WHERE object_id=?1 ORDER BY stats_id", [oid])?
    {
        let (columns, filter) = rest.split_once('\n').unwrap_or((&rest, ""));
        if columns.split(',').any(|c| c.trim().same_name(name)) || uses(filter, name)? {
            found.push((Kind::Index, format!("The statistics '{statistics}' is dependent on column '{name}'.")));
        }
    }
    Ok(found)
}

pub(super) fn require_independent(
    conn: &Connection, meta: &TableMeta, column: &ColumnCatalogMeta, change: Option<ColumnChange>,
) -> Result<(), SqlError> {
    let mut errors = dependents(conn, meta, column)?.into_iter()
        .filter(|(kind, _)| blocks(*kind, change))
        .map(|(_, message)| SqlError::new(5074, 16, 1, message));
    let Some(mut first) = errors.next() else { return Ok(()) };
    for next in errors {
        first = first.followed_by(next);
    }
    let action = if change.is_some() { "ALTER" } else { "DROP" };
    Err(first.followed_by(SqlError::new(4922, 16, 9, format!(
        "ALTER TABLE {action} COLUMN {} failed because one or more objects access this column.", column.name))))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Measured on SQL Server 2022 and 2025.
    #[test]
    fn each_kind_accepts_its_own_changes() {
        use SqlType::*;
        let accepted = |old: SqlType, new: SqlType| {
            let change = ColumnChange::new((&old, true, None), (&new, true, None));
            [Kind::Index, Kind::Check, Kind::Default, Kind::ForeignKey].map(|kind| !blocks(kind, Some(change)))
        };
        assert_eq!(accepted(Int, Int), [true, true, true, true]);
        assert_eq!(accepted(VarChar(Some(5)), VarChar(Some(9))), [true, true, true, false]);
        assert_eq!(accepted(VarChar(Some(9)), VarChar(Some(5))), [false, true, true, false]);
        assert_eq!(accepted(Char(5), Char(9)), [false, true, true, false]);
        assert_eq!(accepted(VarChar(Some(5)), VarChar(None)), [false, false, false, false]);
        assert_eq!(accepted(Int, BigInt), [false, false, false, false]);
        assert_eq!(accepted(Decimal { precision: 5, scale: 2 }, Decimal { precision: 9, scale: 3 }), [false, true, true, false]);
        let binary = ColumnChange::new((&VarChar(Some(5)), true, Some("A")), (&VarChar(Some(5)), true, Some("B")));
        assert!(blocks(Kind::Check, Some(binary)) && !blocks(Kind::Default, Some(binary)));
        let required = ColumnChange::new((&Int, true, None), (&Int, false, None));
        assert!(blocks(Kind::Index, Some(required)) && !blocks(Kind::PrimaryKey, Some(required)));
    }
}
