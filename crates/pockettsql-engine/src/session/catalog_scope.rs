use super::*;
use pockettsql_parser::AlterTableAction;

/// Operations whose catalog mutations use the current SQLite connection's
/// main schema must never discard a database or server qualifier. Validate
/// the entire statement before any DDL trigger or multi-object mutation.
impl Session {
    pub(super) fn require_current_catalog(&self, obj: &ObjectName) -> Result<(), SqlError> {
        if obj.parts.len() > 3
            || obj
                .db_name()
                .is_some_and(|db| !db.eq_ignore_ascii_case(&self.current_db_cached))
        {
            if let Some(db) = obj.db_name()
                && !self.instance.list_databases()?.iter().any(|(_, name, ..)| name.eq_ignore_ascii_case(db))
            {
                return Err(SqlError::new(2702, 16, 2, format!("Database '{db}' does not exist.")));
            }
            return Err(SqlError::internal(format!(
                "Cross-database target '{}' is unsupported for this operation. Execute in the target database.",
                obj.display()
            )));
        }
        Ok(())
    }

    /// A foreign key cannot leave its database.
    fn require_local_reference(&self, key: &str, table: &ObjectName) -> Result<(), SqlError> {
        let Some(db) = table.db_name().filter(|db| !db.eq_ignore_ascii_case(&self.current_db_cached)) else {
            return self.require_current_catalog(table);
        };
        let mut found = false;
        if self.instance.list_databases()?.iter().any(|(_, name, ..)| name.eq_ignore_ascii_case(db)) {
            let runtime = Arc::new(RwLock::new(SessionRuntimeInfo::new(db, &self.runtime.read().login_name)));
            let (_, conn) = self.instance.open_database_connection(db, runtime)?;
            found = pockettsql_catalog::find_table(&conn, table.schema_name().unwrap_or("dbo"), table.table_name())?.is_some();
        }
        let shown = table.display();
        Err(if found {
            SqlError::constraint_creation(1763, 0, format!(
                "Cross-database foreign key references are not supported. Foreign key '{shown}'."))
        } else {
            SqlError::constraint_creation(1767, 0, format!("Foreign key '{key}' references invalid table '{shown}'."))
        })
    }

    pub(super) fn validate_catalog_scope(&self, stmt: &Stmt) -> Result<(), SqlError> {
        let check = |obj: &ObjectName| self.require_current_catalog(obj);
        let constraint = |c: &TableConstraint| {
            if let TableConstraint::ForeignKey { name, columns, references } = c {
                self.require_local_reference(name.as_deref().unwrap_or(&columns[0]), &references.table)?;
            }
            Ok::<_, SqlError>(())
        };
        let scope = |scope: &TriggerScope| {
            if let TriggerScope::Table(t) = scope {
                check(t)?;
            }
            Ok::<_, SqlError>(())
        };
        match stmt {
            Stmt::Select(s) => s.body.into_target().map_or(Ok(()), check),
            Stmt::Merge(m) => check(&m.target),
            Stmt::CreateTable(t) => {
                check(&t.name)?;
                if let Some(h) = &t.history_table {
                    check(h)?;
                }
                for col in &t.columns {
                    if let Some(fk) = &col.references {
                        self.require_local_reference(col.fk_constraint_name.as_deref().unwrap_or(&col.name), &fk.table)?;
                    }
                }
                t.constraints.iter().try_for_each(constraint)
            }
            Stmt::AlterTable(t) => {
                check(&t.name)?;
                for action in &t.actions {
                    match action {
                        AlterTableAction::AddColumn(col) | AlterTableAction::AlterColumn(col) => {
                            if let Some(fk) = &col.references {
                                self.require_local_reference(col.fk_constraint_name.as_deref().unwrap_or(&col.name), &fk.table)?;
                            }
                        }
                        AlterTableAction::AddConstraint(c)
                        | AlterTableAction::AddConstraintWithCheck { constraint: c, .. } => {
                            constraint(c)?
                        }
                        AlterTableAction::SetSystemVersioning {
                            history_table: Some(h),
                            ..
                        } => check(h)?,
                        _ => {}
                    }
                }
                Ok(())
            }
            Stmt::CreateIndex(i) => check(&i.table),
            Stmt::CreateProcedure(p) => check(&p.name),
            Stmt::CreateFunction(f) => check(&f.name),
            Stmt::CreateView(v) => check(&v.name),
            Stmt::CreateTrigger(t) => {
                check(&t.name)?;
                scope(&t.scope)
            }
            Stmt::ToggleTrigger {
                triggers, scope: s, ..
            } => {
                scope(s)?;
                triggers.iter().flatten().try_for_each(check)
            }
            Stmt::CreateSecurityPolicy {
                name,
                predicate_func,
                target,
                ..
            } => {
                check(name)?;
                check(predicate_func)?;
                check(target)
            }
            Stmt::DropTables { names, .. } => names.iter().try_for_each(check),
            Stmt::DropStatistics { targets } => targets.iter().try_for_each(|(t, _)| check(t)),
            Stmt::CreateQueue {
                name,
                activation_proc,
                ..
            }
            | Stmt::AlterQueue {
                name,
                activation_proc,
                ..
            } => {
                check(name)?;
                activation_proc.as_ref().map_or(Ok(()), check)
            }
            Stmt::DropTable { name, .. }
            | Stmt::DropQueue { name }
            | Stmt::DropSecurityPolicy { name, .. }
            | Stmt::DropProcedure { name, .. }
            | Stmt::DropFunction { name, .. }
            | Stmt::DropTrigger { name, .. }
            | Stmt::DropView { name, .. }
            | Stmt::CreateTypeTable { name, .. }
            | Stmt::CreateTypeAlias { name, .. }
            | Stmt::DropType { name, .. }
            | Stmt::CreateSynonym { name, .. }
            | Stmt::DropSynonym { name, .. }
            | Stmt::CreateSequence { name, .. }
            | Stmt::AlterSequence { name, .. }
            | Stmt::DropSequence { name, .. }
            | Stmt::TruncateTable { name }
            | Stmt::CreateService { queue: name, .. }
            | Stmt::ReceiveFromQueue { queue: name, .. }
            | Stmt::PermissionStmt {
                target: Some(name), ..
            }
            | Stmt::AlterSchemaTransfer { object: name, .. }
            | Stmt::UpdateStatistics { target: name } => check(name),
            Stmt::InsertBulk { table, .. }
            | Stmt::BulkInsert { table, .. }
            | Stmt::DbccCheckIdent { table, .. }
            | Stmt::CreateStatistics { table, .. }
            | Stmt::AlterIndex { table, .. }
            | Stmt::DropIndex {
                table: Some(table), ..
            }
            | Stmt::CreateSpatialIndex { table, .. }
            | Stmt::CreateFullTextIndex { table, .. }
            | Stmt::DropFullTextIndex { table } => check(table),
            _ => Ok(()),
        }
    }
}
