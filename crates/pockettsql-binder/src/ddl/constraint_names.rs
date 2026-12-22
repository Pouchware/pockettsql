//! Validate the statement namespace before publishing any of its objects.
use pockettsql_types::collation::Name;
use super::*;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct Declarations {
    names: Vec<String>,
    seen: HashSet<String>,
}

impl Declarations {
    fn add(&mut self, name: &str) -> Result<(), SqlError> {
        if !self
            .seen
            .insert(pockettsql_types::Collation::default().fold(name.trim_end_matches(' ')))
        {
            return Err(SqlError::new(
                8168,
                16,
                0,
                format!(
                    "Cannot create, drop, enable, or disable more than one constraint, column, index, or trigger named '{name}' in this context. Duplicate names are not allowed."
                ),
            ));
        }
        self.names.push(name.to_owned());
        Ok(())
    }

    pub(super) fn column(&mut self, table: &ObjectName, col: &ColumnDef) -> Result<(), SqlError> {
        let default = col.default_metadata.as_deref();
        if default.is_some_and(|d| d.repeated) {
            return Err(SqlError::new(
                8148,
                16,
                0,
                format!(
                    "More than one column DEFAULT constraint specified for column '{}', table '{}'.",
                    col.name,
                    table.display()
                ),
            ));
        }
        if col.default.is_some() && col.identity.is_some() {
            return Err(identity_default(table.table_name(), &col.name));
        }
        for name in [
            default.and_then(|d| d.name.as_ref()),
            col.check_constraint_name.as_ref(),
            col.fk_constraint_name.as_ref(),
            col.pk_constraint_name.as_ref(),
            col.uq_constraint_name.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            self.add(name)?;
        }
        Ok(())
    }

    pub(super) fn constraint(&mut self, constraint: &TableConstraint) -> Result<(), SqlError> {
        let name = match constraint {
            TableConstraint::PrimaryKey { name, .. }
            | TableConstraint::Unique { name, .. }
            | TableConstraint::ForeignKey { name, .. }
            | TableConstraint::Check { name, .. }
            | TableConstraint::Default { name, .. } => name,
            // An index is no object of the schema.
            TableConstraint::Index(_) => return Ok(()),
        };
        if let Some(name) = name {
            self.add(name)?;
        }
        Ok(())
    }

    pub(super) fn check_schema(
        &self,
        conn: &Connection,
        schema: i64,
        table: &str,
    ) -> Result<(), SqlError> {
        for name in &self.names {
            if conn.query_row(
                "SELECT ?1 = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS OR EXISTS(
                 SELECT 1 FROM __view_sys_objects WHERE schema_id=?3 AND name=?1 COLLATE SQL_Latin1_General_CP1_CI_AS)",
                params![name, table, schema], |r| r.get::<_, bool>(0),
            ).map_err(|e| SqlError::internal(e.to_string()))? {
                return Err(SqlError::constraint_creation(2714, 5, format!(
                    "There is already an object named '{name}' in the database.")));
            }
        }
        Ok(())
    }
}

pub(super) fn identity_default(table: &str, column: &str) -> SqlError {
    SqlError::constraint_creation(
        1754,
        0,
        format!(
            "Defaults cannot be created on columns with an IDENTITY attribute. Table '{table}', column '{column}'."
        ),
    )
}

/// The name of a constraint that the statement does not name. A key has 16
/// hexadecimal digits and the others 8, for at most 30 characters.
pub fn generated_name(kind: &str, table: &str, column: Option<&str>, hash: u64) -> String {
    let start = |text: &str, length: usize| text.chars().take(length).collect::<String>();
    if matches!(kind, "PK" | "UQ") {
        return format!("{kind}__{}__{hash:016X}", start(table, 8));
    }
    let hash = hash as u32;
    match column {
        // The two names share 14 characters. A short one leaves more for the other.
        Some(column) => {
            let column = start(column, 14usize.saturating_sub(table.chars().count()).max(5));
            format!("{kind}__{}__{column}__{hash:08X}", start(table, 14 - column.chars().count()))
        }
        None => format!("{kind}__{}__{hash:08X}", start(table, 16)),
    }
}

/// Generates names that a replay of the same statement repeats.
pub(super) struct Generator<'a> {
    conn: &'a Connection,
    schema: i64,
    table: &'a str,
    seed: i64,
    next: u64,
    pub(super) names: Vec<String>,
}

impl<'a> Generator<'a> {
    pub(super) fn new(conn: &'a Connection, schema: i64, table: &'a str, seed: i64) -> Self {
        Self { conn, schema, table, seed, next: 0, names: Vec::new() }
    }

    fn name(&mut self, kind: &str, column: Option<&str>) -> Result<String, SqlError> {
        loop {
            // FNV-1a, which does not depend on the platform or the process.
            let input = format!("{}.{}.{}.{}", self.schema, self.table.to_lowercase(), self.seed, self.next);
            let hash = input.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
            self.next += 1;
            let name = generated_name(kind, self.table, column, hash ^ (hash >> 32));
            let used: bool = self.conn.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM __sys_generated_names WHERE name=?1)",
            ).and_then(|mut s| s.query_row([&name], |r| r.get(0))).map_err(|e| SqlError::internal(e.to_string()))?;
            if !used && !self.names.contains(&name) {
                self.names.push(name.clone());
                return Ok(name);
            }
        }
    }

    pub(super) fn column(&mut self, col: &mut ColumnDef) -> Result<(), SqlError> {
        let column = Some(col.name.as_str());
        if col.is_primary_key && col.pk_constraint_name.is_none() {
            col.pk_constraint_name = Some(self.name("PK", None)?);
        }
        if col.is_unique && col.uq_constraint_name.is_none() {
            col.uq_constraint_name = Some(self.name("UQ", None)?);
        }
        if let Some(default) = &mut col.default_metadata && default.name.is_none() {
            default.name = Some(self.name("DF", column)?);
        }
        if col.check_expr.is_some() && col.check_constraint_name.is_none() {
            col.check_constraint_name = Some(self.name("CK", column)?);
        }
        if col.references.is_some() && col.fk_constraint_name.is_none() {
            col.fk_constraint_name = Some(self.name("FK", column)?);
        }
        Ok(())
    }

    /// `check_column` finds the only column that a CHECK expression uses.
    pub(super) fn constraint(
        &mut self, constraint: &mut TableConstraint,
        check_column: impl FnOnce(&Expr) -> Result<Option<String>, SqlError>,
    ) -> Result<(), SqlError> {
        match constraint {
            TableConstraint::PrimaryKey { name: name @ None, .. } => *name = Some(self.name("PK", None)?),
            TableConstraint::Unique { name: name @ None, .. } => *name = Some(self.name("UQ", None)?),
            TableConstraint::Default { name: name @ None, column, .. } => *name = Some(self.name("DF", Some(column))?),
            TableConstraint::ForeignKey { name: name @ None, columns, .. } => {
                let column = if let [column] = columns.as_slice() { Some(column.as_str()) } else { None };
                *name = Some(self.name("FK", column)?);
            }
            TableConstraint::Check { name: name @ None, expr } =>
                *name = Some(self.name("CK", check_column(expr)?.as_deref())?),
            _ => {}
        }
        Ok(())
    }

    pub(super) fn record(&self, object_id: i64) -> Result<(), SqlError> {
        for name in &self.names {
            self.conn.execute("INSERT OR IGNORE INTO __sys_generated_names (parent_object_id, name) VALUES (?1, ?2)",
                params![object_id, name]).map_err(|e| SqlError::internal(e.to_string()))?;
        }
        Ok(())
    }
}

/// The CHECK of a column definition reads only this column.
pub(super) fn check_own_column<'a>(
    column: &ColumnDef, table: &str, conn: &Connection, scope: &DdlScope, columns: impl Iterator<Item = &'a str>,
) -> Result<(), SqlError> {
    let Some(expr) = &column.check_expr else { return Ok(()) };
    let sql = lower_ddl_expr(expr, conn, scope)?;
    for other in columns.filter(|name| !name.same_name(&column.name)) {
        if dependents::uses(&sql, other)? {
            return Err(SqlError::constraint_creation(8141, 0, format!(
                "Column CHECK constraint for column '{}' references another column, table '{table}'.", column.name)));
        }
    }
    Ok(())
}

/// The only one of the columns that the expression uses.
pub(super) fn single_column<'a>(
    expr: &Expr, conn: &Connection, scope: &DdlScope, columns: impl Iterator<Item = &'a str>,
) -> Result<Option<String>, SqlError> {
    let sql = lower_ddl_expr(expr, conn, scope)?;
    let mut found = None;
    for column in columns {
        if dependents::uses(&sql, column)? && found.replace(column.to_owned()).is_some() {
            return Ok(None);
        }
    }
    Ok(found)
}

pub(super) fn forget_generated_name(conn: &Connection, object_id: i64, name: &str) -> Result<(), SqlError> {
    conn.execute("DELETE FROM __sys_generated_names WHERE parent_object_id=?1 AND name=?2", params![object_id, name])
        .map(drop).map_err(|e| SqlError::internal(e.to_string()))
}
