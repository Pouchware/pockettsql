//! ALTER DATABASE, and the writes that a read-only database refuses.
use super::*;
use pockettsql_parser::ast::{DatabaseOption, FileChange, FilegroupChange, InsertSource, TerminationMode};

fn failed(error: SqlError) -> SqlError {
    error.followed_by(SqlError::new(5069, 16, 1, "ALTER DATABASE statement failed."))
}

fn read_only(database: &str, state: u8) -> SqlError {
    SqlError::new(3906, 16, state, format!("Failed to update database \"{database}\" because the database is read-only."))
}

fn is_system(database: &str) -> bool {
    ["master", "tempdb", "model", "msdb"].iter().any(|name| database.same_name(name))
}

/// The system procedures that change the current database.
fn writes_catalog(procedure: &str) -> bool {
    [
        "sp_rename", "sp_addextendedproperty", "sp_updateextendedproperty", "sp_dropextendedproperty", "sp_addrole", "sp_droprole",
        "sp_addrolemember", "sp_droprolemember", "sp_addtype", "sp_droptype", "sp_adduser", "sp_dropuser", "sp_grantdbaccess",
        "sp_revokedbaccess", "sp_settriggerorder", "sp_refreshview", "sp_refreshsqlmodule", "sp_bindrule", "sp_unbindrule",
        "sp_bindefault", "sp_unbindefault", "sp_changeobjectowner", "sp_setapprole", "sp_addapprole", "sp_dropapprole",
        "sp_tableoption", "sp_indexoption",
    ].iter().any(|name| procedure.same_name(name))
}

enum Write<'a> {
    /// The rows count, not the statement.
    Rows(&'a ObjectName),
    /// The server refuses it before it looks for the object.
    New(Option<&'a ObjectName>),
    Change(Option<&'a ObjectName>),
    Procedure,
}

fn write_of(stmt: &Stmt) -> Option<Write<'_>> {
    Some(match stmt {
        Stmt::Insert(insert) => Write::Rows(&insert.table),
        // It only sets variables.
        Stmt::Update(update) if update.assignments.is_empty() && update.xml_modifies.is_empty() => return None,
        Stmt::Update(update) => Write::Rows(&update.target),
        Stmt::Delete(delete) => Write::Rows(&delete.target),
        Stmt::Merge(merge) => Write::Rows(&merge.target),
        Stmt::Select(select) => Write::New(Some(select.body.into_target()?)),
        Stmt::Exec(call) => {
            if call.name_variable.is_some() || !writes_catalog(call.proc_name.table_name()) { return None }
            Write::Procedure
        }
        Stmt::CreateTable(create) => Write::New(Some(&create.name)),
        Stmt::CreateSchema { .. } | Stmt::CreateSequence { .. } | Stmt::CreateTypeTable { .. } | Stmt::CreateTypeAlias { .. }
        | Stmt::CreateSynonym { .. } | Stmt::CreateDefault { .. } | Stmt::CreateRule { .. }
        | Stmt::CreateUser { .. } | Stmt::CreateRole { .. } => Write::New(None),
        Stmt::CreateIndex(create) => Write::Change(Some(&create.table)),
        Stmt::AlterTable(alter) => Write::Change(Some(&alter.name)),
        Stmt::DropTable { name, .. } | Stmt::TruncateTable { name, .. } | Stmt::DropProcedure { name, .. }
        | Stmt::AlterIndex { table: name, .. } | Stmt::DropIndex { table: Some(name), .. } => Write::Change(Some(name)),
        Stmt::CreateProcedure(create) => Write::Change(Some(&create.name)),
        Stmt::CreateDatabase { .. } | Stmt::DropDatabase { .. } | Stmt::AlterDatabase { .. } | Stmt::CreateLogin { .. }
        | Stmt::AlterLogin { .. } | Stmt::DropLogin { .. } | Stmt::RestoreDatabase { .. } | Stmt::RestoreLog { .. } => return None,
        Stmt::CreateStatistics { table: name, .. } => Write::Change(Some(name)),
        Stmt::DropStatistics { targets } => {
            if !targets.is_empty() && targets.iter().all(|(name, _)| is_temp_or_var_obj(name)) {
                return None;
            }
            Write::Change(targets.first().map(|(name, _)| name))
        }
        Stmt::PermissionStmt { target: None, permissions, .. }
            if permissions
                .iter()
                .any(|(p, _)| pockettsql_catalog::functions::is_server_permission(p)) =>
        {
            return None;
        }
        Stmt::PermissionStmt { .. } | Stmt::DropUser { .. } | Stmt::DropRole { .. } | Stmt::AlterRole { .. }
        | Stmt::UpdateStatistics { .. }
        | Stmt::DbccCheckIdent { .. } | Stmt::BulkInsert { .. } => Write::Change(None),
        _ if stmt_is_ddl_like(stmt) => Write::Change(None),
        _ => return None,
    })
}

impl Session {
    /// The statement writes to a database that is read-only.
    pub(super) fn read_only_target(&self, stmt: &Stmt) -> Option<String> {
        let own = self.current_db();
        let options = &self.instance.database_options;
        let target = match write_of(stmt)? {
            Write::Rows(name) | Write::New(Some(name)) | Write::Change(Some(name)) => {
                if is_temp_or_var_obj(name) { return None }
                name.db_name().unwrap_or(&own)
            }
            _ => &own,
        };
        options.is_on(target, "is_read_only").then(|| target.to_owned())
    }

    /// The server refuses a new object before it looks at its name.
    pub(super) fn refuse_new_object(&self, database: &str, stmt: &Stmt) -> Result<(), SqlError> {
        let unknown = |ty| matches!(pockettsql_catalog::resolve_sql_type_alias(&self.conn, ty), Err(error) if error.number == 2715);
        match stmt {
            Stmt::CreateTable(create) if create.columns.iter().any(|column| unknown(&column.sql_type)) => return Ok(()),
            Stmt::Insert(InsertStmt { source: InsertSource::Exec(_), .. }) => {}
            _ if matches!(write_of(stmt), Some(Write::New(_))) => {}
            _ => return Ok(()),
        }
        let error = read_only(database, 1);
        Err(match stmt {
            Stmt::CreateSchema { .. } => error.followed_by(SqlError::new(2759, 16, 0, "CREATE SCHEMA failed due to previous errors.")),
            _ => error,
        })
    }

    /// Runs the statement, and takes it back if it changed the read-only database.
    pub(super) fn run_read_only(
        &mut self, database: &str, stmt: &Stmt, outputs: &mut Vec<ExecOutput>,
        run: impl FnOnce(&mut Self, &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError>,
    ) -> Result<FlowSignal, SqlError> {
        let state = match stmt {
            Stmt::AlterTable(_) => 12,
            Stmt::UpdateStatistics { .. } => 13,
            _ => 1,
        };
        let statement_only = self.transaction.depth() == 0 || self.cold().try_depth > 0;
        let refused = || {
            let error = read_only(database, state);
            match stmt {
                // It only ends the statement.
                Stmt::DropTable { .. } | Stmt::DropTables { .. } | Stmt::DropView { .. } | Stmt::DropProcedure { .. }
                | Stmt::DropFunction { .. } | Stmt::DropTrigger { .. } | Stmt::DropSequence { .. }
                | Stmt::DropSynonym { .. } | Stmt::DropDefault { .. } | Stmt::DropRule { .. } if statement_only =>
                    error.with_origin(pockettsql_types::error::ErrorOrigin::ExecutedRow),
                _ => error,
            }
        };
        let write = write_of(stmt);
        let first = outputs.len();
        let mut flow = FlowSignal::None;
        let changes = self.conn.total_changes();
        let switches = |session: &Self| -> Result<Option<String>, SqlError> {
            session.conn.query_row("SELECT group_concat(object_id || is_disabled) FROM __sys_triggers", [], |r| r.get(0))
                .map_err(|e| session.map_sqlite_err(e))
        };
        let switched = if matches!(stmt, Stmt::ToggleTrigger { .. }) { Some(switches(self)?) } else { None };
        // The next values are in memory.
        let sequence = match stmt {
            Stmt::DropSequence { name, .. } | Stmt::AlterSequence { name, .. } => {
                let (schema, name) = (name.schema_name().unwrap_or("dbo").to_owned(), name.table_name().to_owned());
                self.instance.sequence(&self.current_db(), &schema, &name).map(|state| (schema, name, state))
            }
            _ => None,
        };
        let rows = matches!(write, Some(Write::Rows(_)));
        if self.transaction.depth() > 0 {
            self.materialize_storage(false)?;
        }
        let result = self.with_statement_boundary(true, |session| {
            flow = run(session, outputs)?;
            let wrote = match (stmt, outputs.last()) {
                (Stmt::TruncateTable { .. } | Stmt::AlterTable(_) | Stmt::AlterIndex { .. }, _) => true,
                (_, Some(ExecOutput::RowCount { count, .. })) if rows => *count > 0,
                _ if rows => session.rowcount > 0,
                (Stmt::ToggleTrigger { .. }, _) => switched != Some(switches(session)?),
                _ => session.conn.total_changes() != changes,
            };
            if wrote { Err(refused()) } else { Ok(()) }
        });
        if !rows && result.is_err() {
            self.invalidate_db_schema();
            if let Some((schema, name, state)) = sequence {
                self.instance.update_sequence_cache(&self.current_db(), &schema, &name, Some(state));
            }
        }
        match result {
            Ok(()) => Ok(flow),
            // The server meets the read-only page before it checks the values of the row.
            Err(error) if rows && error.number != 3906 && super::stmt_dispatch::failed_at_run_time(&error) => {
                outputs.truncate(first);
                Err(refused())
            }
            Err(error) if matches!(stmt, Stmt::AlterTable(_)) && !matches!(error.number, 3906 | 4902) => Err(refused()),
            Err(error) if matches!(stmt, Stmt::DropTables { .. }) && error.number == 3701 && self.conn.total_changes() != changes => {
                outputs.push(ExecOutput::Error(error));
                Err(refused())
            }
            Err(error) => {
                if rows {
                    // The client already has the columns of OUTPUT.
                    let sends = match stmt {
                        Stmt::Insert(InsertStmt { output, .. }) | Stmt::Update(UpdateStmt { output, .. }) => output,
                        Stmt::Merge(merge) => &merge.output,
                        Stmt::Delete(delete) => &delete.output,
                        _ => &None,
                    }.as_ref().is_some_and(|output| output.into_table.is_none());
                    let set = outputs.drain(first..).find_map(|output| match output {
                        ExecOutput::ResultSet(set) | ExecOutput::Unfinished(set) if sends => Some(set),
                        _ => None,
                    });
                    outputs.extend(set.map(|set| ExecOutput::Unfinished(pockettsql_types::ResultSet { rows: Vec::new(), ..set })));
                }
                // These procedures roll back themselves.
                if error.number == 3906 && self.transaction.depth() > 0
                    && let Stmt::Exec(call) = stmt
                    && ["sp_refreshview", "sp_refreshsqlmodule", "sp_addextendedproperty", "sp_updateextendedproperty", "sp_dropextendedproperty"].iter().any(|name| call.proc_name.table_name().same_name(name))
                {
                    self.rollback_tx(None)?;
                }
                Err(error)
            }
        }
    }

    pub(super) fn check_database_change(&self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<bool, SqlError> {
        let Stmt::AlterDatabase {
            name, options, compatibility_level, allow_snapshot_isolation, read_committed_snapshot, collation, rename, termination, encryption, ..
        } = stmt else { return Ok(true) };
        let database = if name.eq_ignore_ascii_case("CURRENT") { self.current_db() } else { name.clone() };
        let Some(database) = self.instance.resolve_database_name(&database)? else {
            if rename.is_some() || collation.is_some() {
                return Err(SqlError::new(911, 16, 1, format!(
                    "Database '{database}' does not exist. Make sure that the name is entered correctly.")));
            }
            return Err(failed(SqlError::new(5011, 14, 5, format!(
                "User does not have permission to alter database '{database}', the database does not exist, or the database is not in a state that allows access checks."))));
        };
        let refuse = |option: &str, state: u8| Err(SqlError::new(5058, 16, state, format!(
            "Option '{option}' cannot be set in database '{database}'.")));
        let (master, tempdb, msdb) = (database.same_name("master"), database.same_name("tempdb"), database.same_name("msdb"));
        for DatabaseOption { word, column, value } in options {
            match *column {
                "state" | "user_access" | "is_read_only" if value != "0" && (master || tempdb) =>
                    return refuse(word, if master { 5 } else { 4 }),
                "state" if value == "6" && msdb => return refuse(word, 6),
                "recovery_model" | "is_auto_close_on" if tempdb => return refuse(word, 1),
                "is_query_store_on" if tempdb && value == "0" => return Err(failed(SqlError::new(12438, 16, 1,
                    "Cannot perform action because Query Store cannot be enabled on system database tempdb."))),
                "mirror" if value == "HADR" && !self.current_db().same_name("master") => return Err(SqlError::new(35208, 16, 3,
                    "Availability group DDL operations are permitted only when you are using the master database.  Run the 'USE master' statement, and retry your availability group DDL statement.")),
                "mirror" => return Err(SqlError::new(1416, 16, 1, format!(
                    "Database \"{database}\" is not configured for database mirroring."))),
                "tuning" if !self.instance.database_options.is_on(&database, "is_query_store_on") =>
                    return Err(failed(SqlError::new(15705, 16, 1,
                        "Automatic Tuning option FORCE_LAST_GOOD_PLAN cannot be enabled, because Query Store is not turned on."))),
                "contained" => return Err(failed(SqlError::new(12807, 16, 1, format!(
                    "The option '{value}' cannot be set on non-contained database.")))),
                "containment" => return Err(failed(SqlError::new(12824, 16, 1,
                    "The sp_configure value 'contained database authentication' must be set to 1 in order to alter a contained database.  You may need to use RECONFIGURE to set the value_in_use."))),
                _ => {}
            }
        }
        if allow_snapshot_isolation.is_some() && read_committed_snapshot.is_some() {
            return Err(failed(SqlError::new(5082, 16, 1, format!(
                "Cannot change the versioning state on database \"{database}\" together with another database state."))));
        }
        if allow_snapshot_isolation.is_some() {
            if termination.is_specified() {
                return Err(failed(SqlError::new(5083, 16, 1,
                    "The termination option is not supported when making versioning state changes.")));
            }
            if master || msdb {
                outputs.push(ExecOutput::info(3987, 0, 1, "SNAPSHOT ISOLATION is always enabled in this database."));
                return Ok(false);
            }
        }
        if read_committed_snapshot.is_some() && master {
            return refuse("READ_COMMITTED_SNAPSHOT", 2);
        }
        if encryption.is_some() && is_system(&database) {
            return Err(failed(SqlError::new(33102, 16, 1,
                "Cannot encrypt a system database. Database encryption operations cannot be performed for 'master', 'model', 'tempdb', 'msdb', or 'resource' databases.")));
        }
        let stored = &self.instance.database_options;
        let (offline, frozen) = (stored.get(&database, "state").as_deref() == Some("6"), stored.is_on(&database, "is_read_only"));
        if let Some(collation) = collation.as_ref().filter(|_| offline || frozen) {
            return Err(SqlError::new(5073, 16, 1, format!(
                "Cannot alter collation for database '{database}' because it is READONLY, OFFLINE, or marked SUSPECT."))
                .followed_by(SqlError::new(5072, 16, 1, format!(
                    "ALTER DATABASE failed. The default collation of database '{database}' cannot be set to {collation}."))));
        }
        if compatibility_level.is_some() && frozen {
            return Err(failed(read_only(&database, 1)));
        }
        if rename.is_some() {
            if is_system(&database) {
                return Err(SqlError::new(5016, 16, 1, format!("Cannot change the name of the system database {database}.")));
            }
            if frozen {
                return Err(SqlError::new(902, 16, 1, "To change the NAME, the database must be in state in which a checkpoint can be executed."));
            }
        }
        Ok(true)
    }

    pub(super) fn change_database_options(&mut self, database: &str, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let Stmt::AlterDatabase { options, rename, filegroup, file, change_tracking, change_tracking_retention_minutes, termination, .. } = stmt else { return Ok(()) };
        let database = self.instance.resolve_database_name(database)?.ok_or_else(|| SqlError::database_not_found(database))?;
        let own = database.same_name(&self.current_db());
        if options.iter().any(|option| option.column == "state" && option.value == "6") && own {
            self.switch_database("master")?;
        }
        let mut changes: Vec<_> = options.iter().map(|option| (option.column.to_owned(), option.value.clone())).collect();
        if *change_tracking == Some(true) && change_tracking_retention_minutes.is_none() {
            changes.extend([("change_retention".into(), "2".into()), ("change_retention_units".into(), "3".into())]);
        }
        let db_term = match *termination {
            TerminationMode::None => pockettsql_catalog::instance::DbTermination::None,
            TerminationMode::Immediate => pockettsql_catalog::instance::DbTermination::Immediate,
            TerminationMode::NoWait => pockettsql_catalog::instance::DbTermination::NoWait,
            TerminationMode::After(secs) => pockettsql_catalog::instance::DbTermination::After(secs),
        };
        self.instance.set_database_options_with_termination(&database, &changes, self.session_id, db_term)?;
        if let Some(new) = rename {
            if !new.same_name(&database) {
                self.release_read_snapshot();
                self.detach_databases()?;
                if own {
                    self.switch_database("master")?;
                }
                let renamed = self.instance.rename_database(&database, new).map_err(|error| if error.number == 1801 {
                    SqlError::new(1801, 16, 4, format!("Database '{new}' already exists. Choose a different database name."))
                } else { error });
                if own {
                    self.switch_database(if renamed.is_ok() { new } else { &database })?;
                }
                renamed?;
                let _ = self.instance.sync_connection_db_cache(&self.conn);
                self.invalidate_db_schema();
            }
            outputs.push(ExecOutput::info(5021, 0, 2, format!("The database name '{new}' has been set.")));
        }
        if let Some(change) = filegroup {
            self.change_filegroup(&database, change, outputs)?;
        }
        if let Some(change) = file {
            self.change_file(&database, change)?;
        }
        Ok(())
    }

    fn change_file(&self, database: &str, change: &FileChange) -> Result<(), SqlError> {
        let log_name = format!("{database}_log");
        match change {
            FileChange::Remove(name) => {
                if !name.same_name(database) && !name.same_name(&log_name) {
                    return Err(SqlError::new(
                        5009,
                        16,
                        9,
                        "One or more files listed in the statement could not be found or could not be initialized.",
                    ));
                }
            }
            FileChange::Modify(name) => {
                if !name.same_name(database) && !name.same_name(&log_name) {
                    return Err(SqlError::new(
                        5041,
                        16,
                        1,
                        format!("MODIFY FILE failed. File '{name}' does not exist."),
                    ));
                }
            }
        }
        Ok(())
    }

    fn change_filegroup(&mut self, database: &str, change: &FilegroupChange, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        let (FilegroupChange::Add(name) | FilegroupChange::Remove(name) | FilegroupChange::Modify { name, .. }) = change;
        let options = Arc::clone(&self.instance.database_options);
        let exists = name.same_name("PRIMARY") || options.filegroups(database).iter().any(|group| group.same_name(name))
            || database.same_name(&self.current_db()) && self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM __sys_tables WHERE filegroup = ?1 COLLATE NOCASE)", [name], |r| r.get(0))
                .map_err(|e| self.map_sqlite_err(e))?;
        let missing = |state| Err(SqlError::new(5014, 16, state, format!(
            "The filegroup '{name}' does not exist in database '{database}'.")));
        match change {
            FilegroupChange::Add(_) if exists => return Err(SqlError::new(5035, 16, 1, format!(
                "Filegroup '{name}' already exists in this database. Specify a different name or remove the conflicting filegroup if it is empty."))),
            FilegroupChange::Add(_) => self.instance.set_database_options(database, &[(format!("filegroup.{name}"), "1".into())])?,
            FilegroupChange::Remove(_) if !exists => return missing(1),
            FilegroupChange::Remove(_) => {
                let known = options.filegroups(database).into_iter().find(|group| group.same_name(name));
                if let Some(group) = known {
                    self.instance.set_database_options(database, &[(format!("filegroup.{group}"), "0".into())])?;
                }
                outputs.push(ExecOutput::info(5044, 0, 1, format!("The filegroup '{name}' has been removed.")));
            }
            FilegroupChange::Modify { .. } if !exists => return missing(2),
            FilegroupChange::Modify { default: true, .. } if !name.same_name("PRIMARY") => {
                return Err(SqlError::new(
                    5050,
                    16,
                    1,
                    format!("Cannot change the properties of empty filegroup '{name}'. The filegroup must contain at least one file."),
                ));
            }
            FilegroupChange::Modify { .. } => {}
        }
        Ok(())
    }

    pub(super) fn change_scoped_configuration(
        &mut self, secondary: bool, setting: Option<&(String, String)>, plan: bool,
    ) -> Result<(), SqlError> {
        if self.transaction.depth() > 0 {
            let error = SqlError::new(226, 16, 7,
                "ALTER DATABASE SCOPED CONFIGURATION statement not allowed within multi-statement transaction.");
            return Err(SqlError { aborts_batch: true, ..error });
        }
        if plan {
            return Err(SqlError::new(12117, 16, 1,
                "Cannot free the plan because a plan was not found in the database plan cache that corresponds to the specified plan handle. Specify a cached plan handle for the database. For a list of cached plan handles, query the sys.dm_exec_query_stats dynamic management view."));
        }
        let Some((name, value)) = setting else { return Ok(()) };
        if value == "PRIMARY" && !secondary {
            return Err(SqlError::new(12109, 16, 1,
                "Statement 'ALTER DATABASE SCOPED CONFIGURATION' failed, because it attempted to set the value to 'PRIMARY' for the primary replica. A settings can only be set to 'PRIMARY' when the setting is applied to the secondary."));
        }
        if name == "MAXDOP" && value != "PRIMARY" && !value.parse::<i64>().is_ok_and(|count| (0..=32767).contains(&count)) {
            return Err(SqlError::new(12108, 16, 1, format!(
                "'{value}' is out of range for the database scoped configuration option 'MAXDOP'. See sp_configure option 'max degree of parallelism' for valid values.")));
        }
        let scope = if secondary { "secondary" } else { "scoped" };
        self.instance.set_database_options(&self.current_db(), &[(format!("{scope}.{name}"), value.clone())])
    }
}
