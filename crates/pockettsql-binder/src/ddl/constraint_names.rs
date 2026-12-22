//! Validate the statement namespace before publishing any of its objects.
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
