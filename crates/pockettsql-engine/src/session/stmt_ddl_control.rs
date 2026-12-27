use pockettsql_types::collation::Name;
use pockettsql_types::error::ErrorOrigin;
use pockettsql_types::message;
use pockettsql_parser::{IndexKind, SelectAssignStmt, SetOptionStmt};
use super::format_mstvf::*;
use super::helpers::*;
use super::*;

impl Session {
    /// Functions of the statement change the runtime, so nothing may hold it.
    fn truncation_level(&self) -> i32 {
        let runtime = self.runtime.read();
        runtime.truncation_level(runtime.compat_level)
    }

    pub(super) fn exec_stmt_secondary(
        &mut self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::BackupDatabase { .. } | Stmt::BackupLog { .. } | Stmt::RestoreDatabase { .. } | Stmt::RestoreLog { .. } => self.exec_backup_restore_stmt(stmt, outputs),
            Stmt::Merge(m) => {
                let (target, planned) = self.merge_target(m)?;
                let target_oid = (target.object_id > 0).then_some(target.object_id);
                if let Some(oid) = target_oid {
                    self.check_table_clustered_index_enabled(oid, &m.target.display())?;
                    if !planned.as_ref().is_some_and(|p| p.base.through_view) && !self.is_current_principal_sysadmin() {
                        for event in crate::merge::action_events(m) {
                            let permission = match event {
                                TriggerEvent::Insert => "INSERT",
                                TriggerEvent::Update => "UPDATE",
                                TriggerEvent::Delete => "DELETE",
                            };
                            let updated = m.when_clauses.iter().filter_map(|when| match when {
                                pockettsql_parser::MergeWhen::Matched { action, .. }
                                | pockettsql_parser::MergeWhen::NotMatchedBySource { action, .. } => Some(action),
                                pockettsql_parser::MergeWhen::NotMatchedByTarget { .. } => None,
                            }).filter_map(|action| match action {
                                pockettsql_parser::MergeMatchedAction::Update(items) if permission == "UPDATE" => Some(items),
                                _ => None,
                            }).flatten().map(|(name, _)| name.clone()).collect::<Vec<_>>();
                            self.require_named(oid, permission, &updated)?;
                        }
                    }
                }
                let events = crate::merge::action_events(m);
                let mut checked = Vec::new();
                if let Some(plan) = &planned {
                    for event in &events {
                        self.check_view_permission(&plan.base, *event)?;
                        match event {
                            TriggerEvent::Insert => checked.push("INSERT"),
                            TriggerEvent::Update => checked.push("UPDATE"),
                            TriggerEvent::Delete => {}
                        }
                    }
                }
                let checks = planned.as_ref().map_or(&[][..], |p| p.base.checks.as_slice());
                let prev_verb = self.cold().current_dml_verb;
                let prev_oid = self.cold().current_dml_target_oid;
                self.cold_mut().current_dml_verb = "MERGE";
                self.cold_mut().current_dml_target_oid = target_oid;
                let skips = std::mem::replace(&mut self.runtime.write().ignore_duplicates, false);
                self.announce_write(Some(&target), |s, table| s.merge_mode(table, m))?;
                let res = self.with_constraint_guard(Some(&target), true, outputs, |session, out| {
                    session.with_view_checks(&target, checks, &checked, out,
                        |s, out| crate::merge::execute_merge(s, m, &target, planned.as_ref(), out))
                });
                self.runtime.write().ignore_duplicates = skips;
                self.cold_mut().current_dml_verb = prev_verb;
                self.cold_mut().current_dml_target_oid = prev_oid;
                res?;
                Ok(FlowSignal::None)
            }
            Stmt::AlterTable(at) => {
                let table = at.name.table_name();
                let mut local = None;
                if table.starts_with('#') {
                    let mut stmt = at.clone();
                    let mut added = Vec::new();
                    stmt.actions.retain_mut(|action| match action {
                        pockettsql_parser::AlterTableAction::AddConstraint(c) | pockettsql_parser::AlterTableAction::AddConstraintWithCheck { constraint: c, .. }
                            if matches!(c, TableConstraint::ForeignKey { .. }) => { added.push(c.clone()); false }
                        _ => true,
                    });
                    let mut columns = stmt.actions.iter_mut().filter_map(|action| match action {
                        pockettsql_parser::AlterTableAction::AddColumn(column) => Some(&mut *column),
                        _ => None,
                    }).collect::<Vec<_>>();
                    super::stmt_dispatch::keep_server_collation(columns.iter_mut().map(|c| &mut **c));
                    super::stmt_dispatch::skip_foreign_keys(&stmt.name, &mut columns, Some(&mut added), outputs)?;
                    local = Some(stmt);
                }
                let at = local.as_ref().unwrap_or(at);
                self.adopt_global(table)?;
                if table.starts_with("##") && !self.is_own_temp(table) {
                    let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("tempdb", &self.runtime.read().login_name)));
                    let (_, tempdb) = self.instance.open_database_connection("tempdb", rt)?;
                    execute_alter_table_in_database(&tempdb, at, "tempdb", self.truncation_level())?;
                    outputs.push(ExecOutput::Done);
                    return Ok(FlowSignal::None);
                }
                if table.starts_with('#') {
                    self.alter_temp_table(at)?;
                    outputs.push(ExecOutput::Done);
                    return Ok(FlowSignal::None);
                }
                let sch = at.name.schema_name().unwrap_or("dbo");
                let cmd_txt = format!("ALTER TABLE {}", at.name.display());
                self.run_with_ddl_trigger(
                    "ALTER_TABLE",
                    sch,
                    at.name.table_name(),
                    "TABLE",
                    &cmd_txt,
                    outputs,
                    |s| {
                        s.switch_partitions(at)?;
                        execute_alter_table_in_database(&s.conn, at, &s.current_db(), s.truncation_level())
                    },
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateIndex(_) | Stmt::DropIndex { .. } | Stmt::AlterIndex { .. } if self.exec_view_index(stmt, outputs)? => Ok(FlowSignal::None),
            Stmt::CreateIndex(ci) => {
                let tbl = ci.table.table_name();
                self.adopt_global(tbl)?;
                if tbl.starts_with("##") && !self.is_own_temp(tbl) {
                    let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                        "tempdb",
                        &self.runtime.read().login_name,
                    )));
                    let (_, tconn) = self.instance.open_database_connection("tempdb", rt)?;
                    execute_create_index(&tconn, ci)?;
                } else if tbl.starts_with('#') {
                    let meta = self
                        .find_temp_table(tbl)
                        .ok_or_else(|| SqlError::invalid_object(&ci.table.display()))?;
                    if ci.drop_existing && !self.cold().temp_definitions.get(&meta.physical_name)
                        .is_some_and(|known| known.indexes.iter().any(|index| index.name.same_name(&ci.name)))
                    {
                        return Err(SqlError::new(7999, 16, 9, format!(
                            "Could not find any index named '{}' for table '{}'.", ci.name, ci.table.display())));
                    }
                    execute_create_index_on_meta(&self.conn, &meta, ci, false)?;
                    if let Some(definition) = self.cold_mut().temp_definitions.get_mut(&meta.physical_name) {
                        definition.indexes.push(ci.clone());
                    }
                    if ci.ignore_dup_key {
                        self.refresh_temp_ignored_keys(&meta)?;
                    }
                } else {
                    let sch = ci.table.schema_name().unwrap_or("dbo");
                    let cmd_txt = format!("CREATE INDEX {} ON {}", ci.name, ci.table.display());
                    self.run_with_ddl_trigger(
                        "CREATE_INDEX",
                        sch,
                        &ci.name,
                        "INDEX",
                        &cmd_txt,
                        outputs,
                        |s| execute_create_index(&s.conn, ci),
                    )?;
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropIndex {
                name,
                table,
                if_exists,
            } => {
                if let Some(tbl_obj) = table {
                    let tbl = tbl_obj.table_name();
                    self.adopt_global(tbl)?;
                    if tbl.starts_with("##") && !self.is_own_temp(tbl) {
                        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                            "tempdb",
                            &self.runtime.read().login_name,
                        )));
                        let (_, tconn) = self.instance.open_database_connection("tempdb", rt)?;
                        execute_drop_index(&tconn, name, Some(tbl_obj), *if_exists)?;
                    } else if tbl.starts_with('#') {
                        if let Some(meta) = self.find_temp_table(tbl) {
                            execute_drop_index_on_meta(&self.conn, &meta, name, false)?;
                            // The other indexes are found by their storage.
                            if let Some(known) = self.cold_mut().temp_definitions.get_mut(&meta.physical_name) {
                                known.indexes.retain(|index| index.kind == IndexKind::Rows || !index.name.same_name(name));
                            }
                            self.refresh_temp_ignored_keys(&meta)?;
                        } else if !*if_exists {
                            return Err(SqlError::new(
                                3701,
                                11,
                                7,
                                format!(
                                    "Cannot drop the index '{name}', because it does not exist or you do not have permission."
                                ),
                            ));
                        }
                    } else {
                        let sch = tbl_obj.schema_name().unwrap_or("dbo");
                        let cmd_txt = format!("DROP INDEX {name} ON {}", tbl_obj.display());
                        self.run_with_ddl_trigger(
                            "DROP_INDEX",
                            sch,
                            name,
                            "INDEX",
                            &cmd_txt,
                            outputs,
                            |s| execute_drop_index(&s.conn, name, Some(tbl_obj), *if_exists),
                        )?;
                    }
                } else {
                    execute_drop_index(&self.conn, name, None, *if_exists)?;
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::AlterIndex {
                index_name,
                table,
                action,
                partition,
                ignore_dup_key,
            } => {
                if let Some(partition) = partition {
                    self.require_index_partition(table, index_name.as_deref(), matches!(action, AlterIndexAction::Reorganize), partition)?;
                }
                let sch = table.schema_name().unwrap_or("dbo").to_string();
                let target_nm = index_name.clone().unwrap_or_else(|| "ALL".to_string());
                let cmd_txt = format!("ALTER INDEX {target_nm} ON {}", table.display());
                let mut warnings = Vec::new();
                self.run_with_ddl_trigger(
                    "ALTER_INDEX",
                    &sch,
                    &target_nm,
                    "INDEX",
                    &cmd_txt,
                    outputs,
                    |s| {
                        warnings = s.exec_alter_index(index_name.as_deref(), table, *action, *ignore_dup_key)?;
                        Ok(())
                    },
                )?;
                outputs.append(&mut warnings);
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateFullTextCatalog { name, is_default } => {
                create_fulltext_catalog(&self.conn, name, *is_default)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropFullTextCatalog { name } => {
                drop_fulltext_catalog(&self.conn, name)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateFullTextIndex {
                table,
                columns,
                key_index: _,
                catalog,
            } => {
                let tm = self.resolve_user_table(table)?;
                let idx_cols: Vec<String> = if columns.is_empty() {
                    tm.columns
                        .iter()
                        .filter(|c| c.sql_type.is_string())
                        .map(|c| c.name.clone())
                        .collect()
                } else {
                    columns.clone()
                };
                if idx_cols.is_empty() {
                    return Err(SqlError::invalid_syntax("Full-text index requires at least one character column."));
                }
                let key = tm.storage_rowid()?;
                let fts_name = format!("__fts_{}", tm.object_id);
                let fts_ident = sqlite_ident(&fts_name);
                let phys_ident = sqlite_ident(&tm.physical_name);
                let cols_sql: Vec<String> = idx_cols.iter().map(|c| sqlite_ident(c)).collect();
                let new_cols_sql: Vec<String> = idx_cols
                    .iter()
                    .map(|c| format!("new.{}", sqlite_ident(c)))
                    .collect();
                let old_cols_sql: Vec<String> = idx_cols
                    .iter()
                    .map(|c| format!("old.{}", sqlite_ident(c)))
                    .collect();
                let cols_joined = cols_sql.join(", ");
                let sql = format!(
                    r#"
                    DROP TRIGGER IF EXISTS "{fts_name}_ai";
                    DROP TRIGGER IF EXISTS "{fts_name}_ad";
                    DROP TRIGGER IF EXISTS "{fts_name}_au";
                    DROP TABLE IF EXISTS {fts_ident};
                    CREATE VIRTUAL TABLE {fts_ident} USING fts5({cols_joined}, content='{phys}', content_rowid='{key}');
                    INSERT INTO {fts_ident}(rowid, {cols_joined}) SELECT {key}, {cols_joined} FROM {phys_ident};
                    CREATE TRIGGER "{fts_name}_ai" AFTER INSERT ON {phys_ident} BEGIN
                        INSERT INTO {fts_ident}(rowid, {cols_joined}) VALUES (new.{key}, {new_vals});
                    END;
                    CREATE TRIGGER "{fts_name}_ad" AFTER DELETE ON {phys_ident} BEGIN
                        INSERT INTO {fts_ident}({fts_ident}, rowid, {cols_joined}) VALUES ('delete', old.{key}, {old_vals});
                    END;
                    CREATE TRIGGER "{fts_name}_au" AFTER UPDATE ON {phys_ident} BEGIN
                        INSERT INTO {fts_ident}({fts_ident}, rowid, {cols_joined}) VALUES ('delete', old.{key}, {old_vals});
                        INSERT INTO {fts_ident}(rowid, {cols_joined}) VALUES (new.{key}, {new_vals});
                    END;
                    "#,
                    phys = tm.physical_name.replace('\'', "''"),
                    new_vals = new_cols_sql.join(", "),
                    old_vals = old_cols_sql.join(", "),
                );
                self.conn
                    .execute_batch(&sql)
                    .map_err(|e| self.map_sqlite_err(e))?;
                create_fulltext_index_meta(
                    &self.conn,
                    tm.object_id,
                    1,
                    catalog.as_deref(),
                    &idx_cols,
                    &fts_name,
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropFullTextIndex { table } => {
                let tm = self.resolve_user_table(table)?;
                if let Some(ft) = find_fulltext_index(&self.conn, tm.object_id)? {
                    let fts = &ft.fts_table_name;
                    let _ = self.conn.execute_batch(&format!(
                        r#"
                        DROP TRIGGER IF EXISTS "{fts}_ai";
                        DROP TRIGGER IF EXISTS "{fts}_ad";
                        DROP TRIGGER IF EXISTS "{fts}_au";
                        DROP TABLE IF EXISTS "{}";
                        "#,
                        fts.replace('"', "\"\"")
                    ));
                    drop_fulltext_index_meta(&self.conn, tm.object_id)?;
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateSpatialIndex {
                name,
                table,
                column,
            } => {
                self.exec_create_spatial_index(name, table, column)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateMessageType { name, validation } => {
                self.exec_create_message_type(name, validation)?;
                Ok(FlowSignal::None)
            }
            Stmt::DropMessageType { name } => {
                self.exec_drop_message_type(name)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateContract { name, .. } => {
                self.exec_create_contract(name)?;
                Ok(FlowSignal::None)
            }
            Stmt::DropContract { name } => {
                self.exec_drop_contract(name)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateQueue {
                name,
                activation_status,
                activation_proc,
                max_readers,
            } => {
                self.exec_create_queue(
                    name,
                    *activation_status,
                    activation_proc.as_ref(),
                    *max_readers,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::AlterQueue {
                name,
                activation_status,
                activation_proc,
                max_readers,
            } => {
                self.exec_alter_queue(
                    name,
                    *activation_status,
                    activation_proc.as_ref(),
                    *max_readers,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::DropQueue { name } => {
                self.exec_drop_queue(name)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateUser { name, login, default_schema } => {
                crate::security::check_access_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_create_user(&self.conn, name, login.as_deref(), default_schema.as_deref())?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropUser { name, if_exists } => {
                crate::security::check_access_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )
                .map_err(|_| SqlError::new(15151, 16, 1, format!(
                    "Cannot drop the user '{name}', because it does not exist or you do not have permission.")))?;
                crate::security::exec_drop_user(&self.conn, name, *if_exists)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::AlterUser {
                name,
                new_name,
                default_schema,
            } => {
                crate::security::check_access_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_alter_user(
                    &self.conn,
                    name,
                    new_name.as_deref(),
                    default_schema.as_ref().map(|o| o.as_deref()),
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateRole { name } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_create_role(&self.conn, name)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropRole { name, if_exists } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_drop_role(&self.conn, name, *if_exists)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::AlterRole { role, add, member } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_alter_role(&self.conn, role, *add, member)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateApplicationRole { .. }
            | Stmt::AlterApplicationRole { .. }
            | Stmt::DropApplicationRole { .. } => self.exec_crypto_or_approle_stmt(stmt, outputs),
            Stmt::CreateServerRole {
                name,
                authorization,
            } => {
                if !self.has_server_permission("CREATE SERVER ROLE") {
                    return Err(SqlError::new(
                        15247,
                        16,
                        1,
                        "User does not have permission to perform this action.",
                    ));
                }
                self.instance
                    .create_server_role(name, authorization.as_deref())?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropServerRole { name, if_exists } => {
                if !self.has_server_permission("ALTER ANY SERVER ROLE") {
                    return Err(SqlError::new(
                        15247,
                        16,
                        1,
                        "User does not have permission to perform this action.",
                    ));
                }
                self.instance.drop_server_role(name, *if_exists)?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::AlterServerRole { role, add, member } => {
                let perm = if role.eq_ignore_ascii_case("sysadmin") {
                    "CONTROL SERVER"
                } else {
                    "ALTER ANY SERVER ROLE"
                };
                if !self.has_server_permission(perm) {
                    return Err(SqlError::new(
                        15247,
                        16,
                        1,
                        "User does not have permission to perform this action.",
                    ));
                }
                self.instance
                    .alter_server_role_member(role, *add, member)?;
                self.sync_server_principals_runtime();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::PermissionStmt {
                kind,
                permissions,
                class,
                target,
                principals,
            } => {
                if permissions.iter().any(|(name, _)| matches!(name.as_str(), "ALL" | "ALL PRIVILEGES")) {
                    outputs.push(ExecOutput::info(4628, 0, 2,
                        "The ALL permission is deprecated and maintained only for compatibility. It DOES NOT imply ALL permissions defined on the entity."));
                }
                if target.is_none()
                    && permissions
                        .iter()
                        .any(|(p, _)| pockettsql_catalog::functions::is_server_permission(p))
                {
                    if !permissions
                        .iter()
                        .all(|(p, _)| pockettsql_catalog::functions::is_server_permission(p))
                    {
                        return Err(SqlError::new(
                            4606,
                            16,
                            1,
                            "Granted or revoked privilege is not compatible with object.",
                        ));
                    }
                    if !self.current_db().same_name("master") {
                        return Err(SqlError::new(
                            4621,
                            16,
                            10,
                            "Permissions at the server scope can only be granted when the current database is master.",
                        ));
                    }
                    if !self.has_server_permission("CONTROL SERVER") {
                        return Err(SqlError::new(
                            15247,
                            16,
                            1,
                            "User does not have permission to perform this action.",
                        ));
                    }
                    let caller_login = self.runtime.read().login_name.clone();
                    if principals
                        .iter()
                        .any(|name| name.same_name("sa") || name.same_name(&caller_login))
                    {
                        outputs.push(ExecOutput::info(4624, 0, 2,
                            "Cannot grant, deny, or revoke permissions to sa, dbo, entity owner, information_schema, sys, or yourself."));
                        outputs.push(ExecOutput::Done);
                        return Ok(FlowSignal::None);
                    }
                    let state = match kind {
                        pockettsql_parser::PermKind::Grant => Some('G'),
                        pockettsql_parser::PermKind::Deny => Some('D'),
                        pockettsql_parser::PermKind::Revoke => None,
                    };
                    for principal in principals {
                        let known_role = self
                            .instance
                            .shared_principals()
                            .read()
                            .roles
                            .iter()
                            .any(|(_, r)| r.eq_ignore_ascii_case(principal));
                        if !known_role && !self.instance.login_exists(principal) {
                            return Err(SqlError::new(
                                15151,
                                16,
                                1,
                                format!(
                                    "Cannot find the login '{principal}', because it does not exist or you do not have permission."
                                ),
                            ));
                        }
                        for (perm, _) in permissions {
                            self.instance.set_server_permission(principal, perm, state)?;
                        }
                    }
                    outputs.push(ExecOutput::Done);
                    return Ok(FlowSignal::None);
                }
                let fixed = |name: &String| ["sa", "dbo", "sys", "information_schema"].iter().any(|p| p.same_name(name))
                    || name.same_name(self.current_user_name());
                if principals.iter().any(fixed) {
                    outputs.push(ExecOutput::info(4624, 0, 2,
                        "Cannot grant, deny, or revoke permissions to sa, dbo, entity owner, information_schema, sys, or yourself."));
                    outputs.push(ExecOutput::Done);
                    return Ok(FlowSignal::None);
                }
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                ).map_err(|e| match target {
                    Some(name) if *class == pockettsql_parser::SecurableClass::Object => SqlError::new(15151, 16, 1, format!(
                        "Cannot find the object '{}', because it does not exist or you do not have permission.", name.table_name())),
                    _ => e,
                })?;
                crate::security::exec_permission_stmt(
                    &self.conn,
                    *kind,
                    &self.current_db(),
                    permissions,
                    *class,
                    target.as_ref(),
                    principals,
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::ExecuteAsUser(user) => {
                if user.is_empty() {
                    self.execute_as_caller();
                    outputs.push(ExecOutput::Done);
                    return Ok(FlowSignal::None);
                }
                if !crate::security::user_exists(&self.conn, user)? {
                    return Err(SqlError::new(
                        15517,
                        16,
                        1,
                        format!(
                            "Cannot execute as the database principal because the principal \"{user}\" does not exist, this type of principal cannot be impersonated, or you do not have permission."
                        ),
                    ));
                }
                let can_impersonate = if self.cold().user_stack.is_empty()
                    && self.cold().app_role_cookie.is_none()
                {
                    let login = self.runtime.read().login_name.clone();
                    self.is_server_sysadmin()
                        || self.is_login_db_owner_in_current_db(&login)
                        || self.mapped_db_user_for_login(&login).is_some_and(|mapped| {
                            mapped.same_name(user)
                                || crate::security::has_impersonate_permission(
                                    &self.conn, &mapped, user,
                                )
                        })
                } else {
                    let caller = self.current_user_name();
                    caller.eq_ignore_ascii_case("dbo")
                        || caller.same_name(user)
                        || self.is_principal_db_owner_in_current_db(caller)
                        || crate::security::has_impersonate_permission(&self.conn, caller, user)
                };
                if !can_impersonate {
                    return Err(SqlError::new(
                        15517,
                        16,
                        1,
                        format!(
                            "Cannot execute as the database principal because the principal \"{user}\" does not exist, this type of principal cannot be impersonated, or you do not have permission."
                        ),
                    ));
                }
                self.cold_mut().user_stack.push(user.clone());
                self.sync_runtime_user();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::Revert => {
                self.revert_user();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::Checkpoint => {
                let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                if !self.nocount {
                    outputs.push(ExecOutput::Done);
                }
                Ok(FlowSignal::None)
            }
            Stmt::CreateSecurityPolicy {
                name,
                predicate_func,
                predicate_arg_col,
                target,
                enabled,
            } => {
                crate::security::exec_create_security_policy(
                    &self.conn,
                    name,
                    predicate_func,
                    predicate_arg_col,
                    target,
                    *enabled,
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropSecurityPolicy { name, if_exists } => {
                crate::security::exec_drop_security_policy(&self.conn, name, *if_exists)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::XmlModifyVar { var, dml } => {
                let key = var.name_key();
                let Some((ty, cur)) = self.cold().vars.get(&key).cloned() else {
                    return Err(SqlError::undeclared_variable(&format!("@{var}")));
                };
                if !cur.is_null() {
                    let vars_map = self.collect_xml_vars();
                    let next_xml = pockettsql_catalog::xml::xml_modify(
                        &cur.to_display_string(),
                        dml,
                        &vars_map,
                    )
                    .map_err(|e| SqlError::from_storage_function(&e).unwrap_or_else(|| SqlError::internal(e)))?;
                    self.cold_mut().vars.insert(key, (ty, SqlValue::String(next_xml)));
                }
                Ok(FlowSignal::None)
            }
            Stmt::CreateService {
                name,
                queue,
                contracts,
            } => {
                self.exec_create_service(name, queue, contracts)?;
                Ok(FlowSignal::None)
            }
            Stmt::DropService { name } => {
                self.exec_drop_service(name)?;
                Ok(FlowSignal::None)
            }
            Stmt::BeginDialog {
                handle_var,
                from_service,
                to_service,
                contract,
            } => {
                self.exec_begin_dialog(
                    handle_var,
                    from_service,
                    to_service,
                    contract.as_deref(),
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::SendOnConversation {
                handle,
                message_type,
                body,
            } => {
                self.exec_send_on_conversation(handle, message_type.as_deref(), body.as_ref())?;
                Ok(FlowSignal::None)
            }
            Stmt::ReceiveFromQueue {
                top,
                items,
                queue,
                into_table,
                timeout_ms,
            } => {
                self.exec_receive_from_queue(
                    top.as_ref(),
                    items,
                    queue,
                    into_table.as_deref(),
                    timeout_ms.as_ref(),
                    outputs,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::EndConversation { handle } => {
                self.exec_end_conversation(handle)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateTypeTable {
                name,
                columns,
                definition,
                ..
            } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let mut seen = std::collections::HashSet::new();
                for column in columns {
                    if !seen.insert(column.name.name_key()) {
                        return Err(SqlError::new(2705, 16, 3, format!(
                            "Column names in each table must be unique. Column name '{}' in table '{}' is specified more than once.",
                            column.name, name.table_name())));
                    }
                    resolve_sql_type_alias(&self.conn, &column.sql_type)?;
                }
                let json = serde_json::json!({
                    "ddl": format!("CREATE TABLE __tt {definition}"),
                    "quoted_identifier": self.quoted_identifier,
                }).to_string();
                create_table_type(&self.conn, schema, name.table_name(), &json)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateTypeAlias {
                name,
                base_type,
                nullable,
            } => {
                let schema = name.schema_name().unwrap_or("dbo");
                if name.parts.len() == 1 && is_system_type(name.table_name()) {
                    return Err(SqlError::new(219, 16, 1, format!(
                        "The type '{}' already exists, or you do not have permission to create it.", name.table_name())));
                }
                match base_type {
                    SqlType::UserDefined(base) => return Err(SqlError::new(222, 16, 1, format!(
                        "The base type \"{base}\" is not a valid base type for the alias data type."))),
                    SqlType::Xml => return Err(SqlError::new(15226, 16, 1, "Cannot create alias types from an XML datatype.")),
                    _ => {}
                }
                create_alias_type(&self.conn, schema, name.table_name(), base_type, *nullable)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropType { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let tname = name.table_name();
                self.check_type_is_unused(name)?;
                if !drop_alias_type(&self.conn, schema, tname)? {
                    drop_table_type(&self.conn, schema, tname, *if_exists)?;
                }
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateSynonym { name, target } => {
                let schema = name.schema_name().unwrap_or("dbo");
                create_synonym(&self.conn, schema, name.table_name(), &target.quoted())?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateDefault { name, definition } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let obj = name.table_name();
                if self.object_kind(name)?.is_some() {
                    return Err(SqlError::object_already_exists(obj));
                }
                let _ = upsert_module(&self.conn, schema, obj, "D", definition, false)?;
                self.invalidate_db_schema();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropDefault { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                if let Some(m) = pockettsql_catalog::find_module(&self.conn, schema, name.table_name(), Some("D"))? {
                    if self.is_module_bound(m.object_id, "D")? {
                        return Err(SqlError::new(
                            3716,
                            16,
                            1,
                            format!("The default '{}' cannot be dropped because it is bound to one or more column.", name.display()),
                        ));
                    }
                    self.clear_module_bindings(m.object_id)?;
                }
                drop_module(&self.conn, schema, name.table_name(), "D", *if_exists)?;
                self.invalidate_db_schema();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreateRule { name, definition } => {
                let schema = name.schema_name().unwrap_or("dbo");
                let obj = name.table_name();
                if self.object_kind(name)?.is_some() {
                    return Err(SqlError::object_already_exists(obj));
                }
                let _ = upsert_module(&self.conn, schema, obj, "R", definition, false)?;
                self.invalidate_db_schema();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropRule { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                if let Some(m) = pockettsql_catalog::find_module(&self.conn, schema, name.table_name(), Some("R"))? {
                    if self.is_module_bound(m.object_id, "R")? {
                        return Err(SqlError::new(
                            3716,
                            16,
                            1,
                            format!("The rule '{}' cannot be dropped because it is bound to one or more column.", name.display()),
                        ));
                    }
                    self.clear_module_bindings(m.object_id)?;
                }
                drop_module(&self.conn, schema, name.table_name(), "R", *if_exists)?;
                self.invalidate_db_schema();
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropSynonym { name, if_exists } => {
                let schema = name.schema_name().unwrap_or("dbo");
                drop_synonym(&self.conn, schema, name.table_name(), *if_exists)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::CreatePartitionFunction { .. } | Stmt::DropPartitionFunction { .. } | Stmt::CreatePartitionScheme { .. } | Stmt::DropPartitionScheme { .. } | Stmt::AlterPartitionFunction { .. } | Stmt::AlterPartitionScheme { .. } => self.exec_partition_stmt(stmt, outputs),
            Stmt::TruncateTable { name, partitions } => {
                if name.parts.len() == 1 && name.table_name().starts_with('@') {
                    return Err(SqlError::new(
                        4701,
                        16,
                        1,
                        format!(
                            "Cannot find the object \"{}\" because it does not exist or you do not have permissions.",
                            name.display()
                        ),
                    ));
                }
                self.adopt_global(name.table_name())?;
                if name.table_name().starts_with("##") && !self.is_own_temp(name.table_name()) && !self.current_db().same_name("tempdb") {
                    if self.public_global(name.table_name())?.is_none() {
                        return Err(SqlError::new(4701, 16, 1, format!(
                            "Cannot find the object \"{}\" because it does not exist or you do not have permissions.", name.display())));
                    }
                    return self.exec_in_database("tempdb", stmt, outputs);
                }
                let tm = self.resolve_user_table(name)?;
                if tm.versioning != Versioning::Off {
                    return Err(SqlError::new(13545, 16, 1, format!(
                        "Truncate failed on table '{}' because it is not a supported operation on system-versioned tables.",
                        tm.full_name(&self.current_db()))));
                }
                if pockettsql_catalog::change_capture::is_captured(&self.conn, tm.object_id)? {
                    return Err(SqlError::new(4711, 16, 1, format!(
                        "Cannot truncate table '{}' because it is published for replication or enabled for Change Data Capture.", name.display())));
                }
                let fk_ref: Option<i64> = self
                    .conn
                    .query_row(
                        "SELECT 1 FROM __sys_fks WHERE referenced_object_id = ?1 AND parent_object_id != ?1 LIMIT 1",
                        params![tm.object_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                if fk_ref.is_some() {
                    return Err(SqlError::new(
                        4712,
                        16,
                        1,
                        format!(
                            "Cannot truncate table '{}' because it is being referenced by a FOREIGN KEY constraint.",
                            name.display()
                        ),
                    ));
                }
                if !partitions.is_empty() {
                    self.truncate_partitions(&tm, &name.display(), partitions)?;
                    self.rowcount = 0;
                    outputs.push(ExecOutput::Done);
                    return Ok(FlowSignal::None);
                }
                pockettsql_binder::ddl::atomic_ddl(&self.conn, || {
                    use pockettsql_catalog::change_tracking as changes;
                    // The deleted rows are no changes.
                    let version: Option<(i64, Option<String>)> = if tm.object_id >= 0 && changes::is_tracked(&self.conn, tm.object_id)? {
                        Some(self.conn.query_row("SELECT current_version, writer FROM __sys_ct_state WHERE id = 1", [],
                            |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| self.map_sqlite_err(e))?)
                    } else {
                        None
                    };
                    self.conn.execute(&format!("DELETE FROM {}", sqlite_ident(&tm.physical_name)), [])
                        .map_err(|e| self.map_sqlite_err(e))?;
                    if let Some((version, writer)) = version {
                        self.conn.execute("UPDATE __sys_ct_state SET current_version = ?1, writer = ?2 WHERE id = 1", params![version, writer])
                            .map_err(|e| self.map_sqlite_err(e))?;
                        changes::restart_table_change_tracking(&self.conn, tm.object_id)?;
                    }
                    if tm.custom_identity().is_some() {
                        let state = pockettsql_catalog::schema::identity_state_table(tm.object_id);
                        self.conn.execute(&format!("UPDATE {state} SET last_value=NULL WHERE object_id=?1"),
                            [tm.object_id]).map_err(|e| self.map_sqlite_err(e))?;
                    }
                    if tm.object_id >= 0 {
                        self.conn.execute("DELETE FROM main.sqlite_sequence WHERE name IN (?1, ?2)",
                            [&tm.physical_name, &pockettsql_catalog::schema::identity_start(tm.object_id)])
                            .map_err(|e| self.map_sqlite_err(e))?;
                    }
                    Ok(())
                })?;
                self.rowcount = 0;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DbccCheckIdent { .. } => self.exec_dbcc_checkident_stmt(stmt, outputs),
            Stmt::Dbcc(dbcc_stmt) => {
                self.exec_dbcc(dbcc_stmt, outputs)?;
                Ok(FlowSignal::None)
            }
            Stmt::BulkInsert {
                table,
                path,
                field_terminator,
                row_terminator,
                first_row,
                last_row,
                keep_nulls,
                fire_triggers,
            } => {
                self.exec_bulk_insert_file(
                    table,
                    path,
                    field_terminator,
                    row_terminator,
                    *first_row,
                    *last_row,
                    *keep_nulls,
                    *fire_triggers,
                    outputs,
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::Label(_) => Ok(FlowSignal::None),
            Stmt::Goto(label) => Ok(FlowSignal::Goto(label.clone())),
            Stmt::WaitForDelay(expr) => {
                let s = self.eval_expr_typed(expr, None)?.to_display_string();
                let ms = parse_waitfor_delay_ms(&s);
                let mut elapsed = 0u64;
                while elapsed < ms {
                    if self.cancel_flag.load(Ordering::Relaxed) {
                        return Err(SqlError::cancelled());
                    }
                    let step = (ms - elapsed).min(20);
                    std::thread::sleep(std::time::Duration::from_millis(step));
                    elapsed += step;
                }
                Ok(FlowSignal::None)
            }
            Stmt::WaitForTime(expr) => {
                let s = self.eval_expr_typed(expr, None)?.to_display_string();
                let ms = compute_waitfor_time_ms(&s)?;
                let mut elapsed = 0u64;
                while elapsed < ms {
                    if self.cancel_flag.load(Ordering::Relaxed) {
                        return Err(SqlError::cancelled());
                    }
                    let step = (ms - elapsed).min(20);
                    std::thread::sleep(std::time::Duration::from_millis(step));
                    elapsed += step;
                }
                Ok(FlowSignal::None)
            }
            Stmt::DeclareTable {
                name,
                columns,
                constraints,
            } => {
                let full_name = if name.starts_with('@') {
                    name.clone()
                } else {
                    format!("@{name}")
                };
                // A loop runs the declaration again. The table keeps its rows.
                self.create_temp_table(&full_name, columns, constraints, true)?;
                Ok(FlowSignal::None)
            }
            Stmt::Declare(decls) => {
                for d in decls {
                    if let Some(tt_obj) = &d.table_type {
                        if let Some(base_ty) = self.resolve_alias_obj(tt_obj)? {
                            let val = if let Some(expr) = &d.init {
                                self.eval_expr_typed(expr, Some(&base_ty))?
                            } else {
                                SqlValue::Null
                            };
                            self.cold_mut().vars.insert(d.name.name_key(), (base_ty, val));
                        } else if !self.cold().temp_tables.contains_key(&format!("@{}", d.name.trim_start_matches('@').to_ascii_lowercase())) {
                            self.create_var_from_table_type(&d.name, tt_obj)?;
                        }
                    } else {
                        let (eff_ty, _) = resolve_sql_type_alias(&self.conn, &d.sql_type)?;
                        let val = if let Some(expr) = &d.init {
                            self.eval_expr_typed(expr, Some(&eff_ty))?
                        } else {
                            SqlValue::Null
                        };
                        self.cold_mut().vars.insert(d.name.name_key(), (eff_ty, val));
                    }
                }
                Ok(FlowSignal::None)
            }
            Stmt::SetVar { name, value } => {
                let key = name.name_key();
                let Some((ty, _)) = self.cold().vars.get(&key).cloned() else {
                    return Err(undeclared_target(name));
                };
                let next = self.eval_expr_typed(value, Some(&ty))?;
                self.cold_mut().vars.insert(key, (ty, next));
                Ok(FlowSignal::None)
            }
            Stmt::SelectAssign(sa) => {
                // A storage lock repeats the statement, so earlier assignments
                // of the failed attempt must not accumulate.
                let before: Vec<_> = sa.assignments.iter()
                    .filter_map(|(name, _)| self.cold().vars.get_key_value(&name.name_key()))
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                let result = self.exec_select_assign_stmt(sa);
                if matches!(&result, Err(e) if e.origin == ErrorOrigin::StorageLock) {
                    self.cold_mut().vars.extend(before);
                }
                result
            }
            Stmt::SetOption(opt) => {
                let signal = self.exec_set_option_stmt(opt)?;
                if opt.option.eq_ignore_ascii_case("LANGUAGE") && self.cold().try_depth == 0 {
                    outputs.push(ExecOutput::info(5703, 0, 1,
                        format!("Changed language setting to {}.", self.cold().language)));
                }
                Ok(signal)
            }
            Stmt::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let holds = if let Some(label) = &self.cold().entering {
                    label_place(then_branch, label).is_some()
                } else {
                    let holds = self.eval_condition(condition)?;
                    self.note_condition(outputs);
                    self.rowcount = 0;
                    self.last_error = 0;
                    holds
                };
                if holds {
                    self.exec_stmt_list(then_branch, outputs)
                } else if let Some(el) = else_branch {
                    self.exec_stmt_list(el, outputs)
                } else {
                    Ok(FlowSignal::None)
                }
            }
            Stmt::While { condition, body } => {
                loop {
                    self.check_attention()?;
                    self.lock_reads(&stmt.read_queries())?;
                    self.store_writes_for(stmt)?;
                    if self.cold().entering.is_none() {
                        let holds = self.eval_condition(condition)?;
                        self.note_condition(outputs);
                        self.rowcount = 0;
                        self.last_error = 0;
                        if !holds {
                            break;
                        }
                    }
                    match self.exec_stmt_list(body, outputs)? {
                        FlowSignal::None | FlowSignal::Continue => continue,
                        FlowSignal::Break => break,
                        sig @ (FlowSignal::Return(_) | FlowSignal::Goto(_)) => return Ok(sig),
                    }
                }
                Ok(FlowSignal::None)
            }
            Stmt::Break => Ok(FlowSignal::Break),
            Stmt::Continue => Ok(FlowSignal::Continue),
            Stmt::BeginEnd(stmts) => self.exec_stmt_list(stmts, outputs),
            Stmt::TryCatch {
                try_body,
                catch_body,
            } => {
                self.cold_mut().try_depth += 1;
                self.rowcount = 0;
                self.last_error = 0;
                let try_res = self.exec_stmt_list(try_body, outputs);
                self.cold_mut().try_depth -= 1;
                match try_res {
                    Err(err) if err.is_attention() || err.is_local_compile_error() || matches!(err.origin,
                        ErrorOrigin::ConstraintCreation { local_binding: true, .. }
                        | ErrorOrigin::SchemaProbeTimeout { local_binding: true }) => Err(err),
                    Ok(sig) => {
                        self.rowcount = 0;
                        Ok(sig)
                    }
                    Err(err) => {
                        self.cold_mut().wrong_definition = false;
                        // CATCH observes the final diagnostic in an
                        // error chain. Uncaught failures retain the entire chain.
                        let keeps_transaction = err.number == 1752 && !err.xact_abort.unwrap_or(self.xact_abort);
                        let err = err.caught();
                        // The inner list has set the number of a RAISERROR that failed.
                        if !(err.origin == ErrorOrigin::RaiseError && matches!(err.number, 2786 | 2787 | 18054)) {
                            self.last_error = err.number;
                        }
                        if !keeps_transaction {
                            self.apply_caught_failure(&err);
                        }
                        let caught_proc = err.procedure.as_deref().map(str::to_owned);
                        let prev = self.cold_mut().last_catch_error.replace(err);
                        let prev_proc = std::mem::replace(&mut self.cold_mut().last_catch_procedure, caught_proc);
                        let res = self.exec_stmt_list(catch_body, outputs);
                        self.cold_mut().last_catch_error = prev;
                        self.cold_mut().last_catch_procedure = prev_proc;
                        if res.is_ok() {
                            self.rowcount = 0;
                        }
                        res
                    }
                }
            }
            Stmt::BeginTran { name } => {
                let resolved = match name {
                    Some(n) => self.resolve_tran_name(n)?,
                    None => None,
                };
                self.begin_named_tx(resolved.as_deref(), None)?;
                Ok(FlowSignal::None)
            }
            Stmt::CommitTran { name } => {
                if let Some(n) = name {
                    let _ = self.resolve_tran_name(n)?;
                }
                // COMMIT can end an inner level, but not the transaction of INSERT.
                if matches!(self.cold().trancount_shown, TranCount::Execute(_)) && self.transaction.depth() <= 1 {
                    return Err(SqlError::new(3916, 16, 0,
                        "Cannot use the COMMIT statement within an INSERT-EXEC statement unless BEGIN TRANSACTION is used first."));
                }
                self.commit_tx()?;
                Ok(FlowSignal::None)
            }
            Stmt::RollbackTran { name } => {
                if matches!(self.cold().trancount_shown, TranCount::Execute(_)) {
                    return Err(SqlError::new(3915, 16, 0,
                        "Cannot use the ROLLBACK statement within an INSERT-EXEC statement."));
                }
                let resolved = match name {
                    Some(n) => self.resolve_tran_name(n)?,
                    None => None,
                };
                if self.cold().in_ddl_trigger && resolved.is_none() {
                    self.cold_mut().ddl_trigger_rolled_back = true;
                    return Err(SqlError::new(
                        3609,
                        16,
                        1,
                        "The transaction ended in the trigger. The batch has been aborted.",
                    ));
                }
                self.rollback_tx(resolved.as_deref())?;
                Ok(FlowSignal::None)
            }
            Stmt::SaveTran { name } => {
                let resolved = self.resolve_tran_name(name)?;
                self.save_tx(resolved.as_deref().unwrap_or(" "))?;
                Ok(FlowSignal::None)
            }
            Stmt::Exec(exec_stmt) => {
                self.run_exec_stmt(exec_stmt, outputs).map_err(|error| {
                    // System procedures report most of their errors with RAISERROR.
                    let raised = !super::stmt_dispatch::runs_statements(exec_stmt) && super::stmt_dispatch::raised_by_procedure(error.number)
                        && !matches!(error.number, 15023 | 15135 | 15151 | 15217 | 15233);
                    let error = error.leaves_execution_scope();
                    if raised { error.with_origin(ErrorOrigin::RaiseError) } else { error }
                })?;
                Ok(FlowSignal::None)
            }
            Stmt::Return(expr) => {
                let val = if let Some(e) = expr {
                    let value = self.eval_expr_typed(e, None)?;
                    let status_of_null = |name: &str| SqlError::new(282, 0, 1,
                        format!("The '{name}' procedure attempted to return a status of NULL, which is not allowed. A status of 0 will be returned instead."));
                    if value.is_null() && let Some(name) = self.cold().proc_stack.last() {
                        outputs.push(ExecOutput::Message(Box::new(status_of_null(name))));
                    }
                    Some(coerce_value(value, &SqlType::Int).map_err(|mut error| {
                        if error.number == 8115 && let Some(name) = self.cold().proc_stack.last() {
                            error.trailing_info = Some(Box::new(status_of_null(name)));
                        }
                        error
                    })?)
                } else {
                    None
                };
                Ok(FlowSignal::Return(val))
            }
            Stmt::Kill(session) => {
                if self.transaction.depth() > 0 {
                    return Err(SqlError::new(6115, 16, 1, "KILL command cannot be used inside user transactions."));
                }
                if *session <= 0 {
                    return Err(SqlError::new(6101, 16, 1, format!("Session ID {session} is not valid.")));
                }
                let active: bool = self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM __view_sys_dm_exec_sessions WHERE session_id = ?1)",
                    params![session], |row| row.get(0)).map_err(|e| self.map_sqlite_err(e))?;
                if !active {
                    return Err(SqlError::new(6106, 16, 2, format!(
                        "Process ID {session} is not an active process ID.")));
                }
                Ok(FlowSignal::None)
            }
            Stmt::Print(expr) => {
                let val = self.eval_expr_typed(expr, Some(&SqlType::NVarChar(None))).map_err(|mut e| {
                    if e.number == 257 {
                        e.message = e.message.replace("to nvarchar(max) is", "to nvarchar is");
                    }
                    if e.number == 4121 && !e.in_function {
                        let name = e.message.split('"').nth(1).unwrap_or_default();
                        let function = e.message.split('"').nth(3).unwrap_or_default();
                        return SqlError::new(342, 16, 1, format!(
                            "Column \"{name}\" is not allowed in this context, and the user-defined function or aggregate \"{function}\" could not be found."));
                    }
                    e
                })?;
                let text = if val.is_null() { String::new() } else { val.to_display_string() };
                outputs.push(ExecOutput::message(if text.is_empty() { " ".into() } else { text }));
                Ok(FlowSignal::None)
            }
            Stmt::Throw(args) => {
                if let Some((num_e, msg_e, state_e)) = args {
                    let num_i64 = self
                        .eval_expr_typed(num_e, Some(&SqlType::BigInt))?
                        .as_i64()?
                        .unwrap_or(0);
                    if !(50_000..=2_147_483_647).contains(&num_i64) {
                        return Err(SqlError::new(
                            35100,
                            16,
                            10,
                            format!(
                                "Error number {num_i64} in the THROW statement is outside the valid range. Specify an error number in the valid range of 50000 to 2147483647."
                            ),
                        ));
                    }
                    let msg = self.eval_expr_typed(msg_e, None)?;
                    let msg = if msg.is_null() { String::new() } else { msg.to_display_string() };
                    let state = self.eval_expr_typed(state_e, Some(&SqlType::Int))?.as_i64()?.unwrap_or(0);
                    if state < 0 {
                        return Err(SqlError::new(2756, 16, 1, format!(
                            "Invalid value {state} for state. State value must not be less than 0."))
                            .with_origin(ErrorOrigin::Throw));
                    }
                    Err(SqlError::user_error(num_i64 as i32, 16, (state % 256) as u8, message::throw_text(msg))
                        .with_origin(ErrorOrigin::Throw))
                } else if let Some(err) = self.cold().last_catch_error.clone() {
                    Err(SqlError { xact_abort: None, ..err.with_origin(ErrorOrigin::Throw) })
                } else {
                    Err(SqlError::new(
                        10704,
                        15,
                        1,
                        "To rethrow an error, a THROW statement must be used inside a CATCH block. Insert the THROW statement inside a CATCH block, or add error parameters to the THROW statement.",
                    ))
                }
            }
            Stmt::RaisError {
                message,
                severity,
                state,
                args,
                set_error,
                log,
            } => {
                self.cold_mut().raised_number = None;
                let raw_val = self.eval_expr_typed(message, None)?;
                let (err_num, is_msg_id, raw_msg) = match &raw_val {
                    SqlValue::TinyInt(n) => (*n as i32, true, String::new()),
                    SqlValue::SmallInt(n) => (*n as i32, true, String::new()),
                    SqlValue::Int(n) => (*n, true, String::new()),
                    SqlValue::BigInt(n) => (*n as i32, true, String::new()),
                    SqlValue::Null if self.is_integer_variable(message) => (0, true, String::new()),
                    SqlValue::Null => (50000, false, String::new()),
                    _ => (50000, false, raw_val.to_display_string()),
                };
                let mut values = Vec::with_capacity(args.len());
                for (i, arg) in args.iter().enumerate() {
                    if let Expr::Var(name) = arg
                        && let Some((ty, _)) = self.cold().vars.get(&name.name_key())
                        && !message::accepts(ty)
                    {
                        return Err(pockettsql_binder::ddl::refused_substitution(ty, i));
                    }
                    values.push(message::Argument::from(&self.eval_expr_typed(arg, None)?));
                }
                if is_msg_id && (err_num < 13000 || err_num == 50000) {
                    return Err(SqlError::new(2732, 16, 1, format!(
                        "Error number {err_num} is invalid. The number must be from 13000 through 2147483647 and it cannot be 50000."))
                        .with_origin(ErrorOrigin::RaiseError));
                }
                let custom = is_msg_id.then(|| message::system(err_num).map(|(severity, text)| (severity, text.to_owned()))
                    .or_else(|| self.instance.lookup_custom_message(err_num))).flatten();
                let def_sev_opt = custom.as_ref().map(|(severity, _)| *severity);
                let sev_i64 = self
                    .eval_expr_typed(severity, Some(&SqlType::Int))?
                    .as_i64()?
                    .unwrap_or(0);
                if sev_i64 > 18 && !log {
                    return Err(SqlError::new(2754, 16, 1,
                        "Error severity levels greater than 18 can only be specified by members of the sysadmin role, using the WITH LOG option.")
                        .with_origin(ErrorOrigin::RaiseError));
                }
                let sev = if sev_i64 < 0 {
                    def_sev_opt.unwrap_or(if is_msg_id { 16 } else { 0 }).clamp(0, 25) as u8
                } else {
                    sev_i64.clamp(0, 25) as u8
                };
                let st_i64 = self
                    .eval_expr_typed(state, Some(&SqlType::Int))?
                    .as_i64()?
                    .unwrap_or(0);
                let st = if st_i64 < 0 {
                    1
                } else {
                    (st_i64 % 256) as u8
                };
                let text = match &custom {
                    Some((_, template)) => message::format(template, &values),
                    None if !is_msg_id => message::format(&raw_msg, &values),
                    None if err_num > 50000 => Err(SqlError::new(18054, 16, 1, format!(
                        "Error {err_num}, severity {sev}, state {st} was raised, but no message with that error number was found in sys.messages. If error is larger than 50000, make sure the user-defined message is added using sp_addmessage."))),
                    None => Ok(format!("Error {err_num}")),
                };
                let msg = match text {
                    Ok(text) => text,
                    // A TRY block only sees what has the severity of an error.
                    Err(_) if sev < 11 && self.cold().try_depth > 0 => return Ok(FlowSignal::None),
                    Err(error) => {
                        self.cold_mut().raised_number = (sev >= 11).then_some(err_num);
                        return Err(error.with_origin(ErrorOrigin::RaiseError));
                    }
                };
                if sev >= 11 {
                    Err(SqlError::user_error(err_num, sev, st, msg).with_origin(ErrorOrigin::RaiseError))
                } else {
                    // The client sees severity 10 as 0.
                    outputs.push(ExecOutput::info(err_num, if sev == 10 { 0 } else { sev }, st, msg));
                    if *set_error {
                        self.last_error = err_num;
                    }
                    Ok(FlowSignal::None)
                }
            }

            _ => unreachable!("handled in exec_stmt_inner"),
        }
    }

    fn is_integer_variable(&self, value: &Expr) -> bool {
        matches!(value, Expr::Var(name) if self.cold().vars.get(&name.name_key()).is_some_and(|(ty, _)| ty.is_integer()))
    }

    fn resolve_tran_name(&self, name: &pockettsql_parser::TransactionName) -> Result<Option<String>, SqlError> {
        use pockettsql_parser::TransactionName;
        match name {
            TransactionName::Identifier(id) => Ok(Some(id.clone())),
            TransactionName::Variable(var) => {
                let (ty, val) = self.cold().vars.get(&var.name_key())
                    .ok_or_else(|| SqlError::undeclared_variable(&format!("@{var}")))?;
                if !ty.is_string() {
                    return Err(SqlError::new(3914, 16, 0, format!(
                        "The data type \"{}\" is invalid for transaction names or savepoint names. Allowed data types are char, varchar, nchar, varchar(max), nvarchar, and nvarchar(max).",
                        ty.sql_server_name()
                    )));
                }
                if val.is_null() {
                    return Ok(None);
                }
                let raw = val.to_display_string();
                let mut units = 0;
                Ok(Some(raw.chars().take_while(|ch| {
                    units += ch.len_utf16();
                    units <= 32
                }).collect()))
            }
        }
    }

    pub(super) fn run_bound_query(&mut self, bound: &pockettsql_binder::BoundQuery) -> Result<ResultSet, SqlError> {
        let (rs, error) = self.read_bound_query(bound)?;
        match error {
            Some(error) => Err(error),
            None => Ok(rs),
        }
    }

    // Preparation failures precede metadata. Once stepping starts, the client
    // can observe the schema and every complete row before a runtime error.
    pub(super) fn read_bound_query(
        &mut self,
        bound: &pockettsql_binder::BoundQuery,
    ) -> Result<(ResultSet, Option<SqlError>), SqlError> {
        self.read_bound_query_on(bound, None)
    }

    /// Evaluate the constants of a statement before it reads a row. An error
    /// in one of them ends the statement also if no row matches.
    pub(crate) fn evaluate_constants(
        &self, startup: Option<&str>, params: &[SqlValue], conn: &Connection,
    ) -> Result<(), SqlError> {
        let Some(sql) = startup else { return Ok(()) };
        let mut stmt = conn.prepare_cached(sql).map_err(|e| self.map_sqlite_err(e))?;
        let used = stmt.parameter_count();
        let values = params.iter().take(used).map(sql_value_to_sqlite_param);
        let mut rows = stmt.query(rusqlite::params_from_iter(values)).map_err(|e| self.map_sqlite_err(e))?;
        rows.next().map_err(|e| { self.failed_at_start.set(true); self.map_sqlite_err(e) })?;
        Ok(())
    }

    /// Whether a plan can be kept without evaluating its constants each time.
    pub(super) fn constants_hold(
        &self, startup: Option<&str>, params: &[SqlValue], origins: &[pockettsql_binder::BoundParamOrigin],
    ) -> bool {
        startup.is_none_or(|sql| !pockettsql_binder::depends_on_variables(sql, origins)
            && self.evaluate_constants(Some(sql), params, &self.conn).is_ok())
    }

    pub(super) fn read_bound_query_on(
        &mut self,
        bound: &pockettsql_binder::BoundQuery,
        reader: Option<&Connection>,
    ) -> Result<(ResultSet, Option<SqlError>), SqlError> {
        if self.has_staged_ops() {
            self.materialize_tx_to_sqlite()?;
        }
        if let Err(error) = self.evaluate_constants(bound.startup.as_deref(), &bound.params, reader.unwrap_or(&self.conn)) {
            // The client gets the columns before the error.
            return Ok((ResultSet { columns: bound.columns.clone(), rows: Vec::new() }, Some(error)));
        }
        {
            let scratch = &mut self.cold_mut().param_scratch;
            scratch.clear();
            for p in &bound.params {
                scratch.push(sql_value_to_sqlite_param(p));
            }
        }
        let mut stmt = reader.unwrap_or(&self.conn)
            .prepare_cached(&bound.sql)
            .map_err(|e| self.map_sqlite_err(e))?;

        let mut rows_iter = stmt
            .query(rusqlite::params_from_iter(self.cold().param_scratch.iter()))
            .map_err(|e| self.map_sqlite_err(e))?;

        let mut rows = Vec::new();
        let read = (|| -> Result<(), SqlError> {
            while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err(e))? {
                let mut vals = Vec::with_capacity(bound.columns.len());
                for (idx, col) in bound.columns.iter().enumerate() {
                    let raw = row.get_ref(idx).map_err(|e| self.map_sqlite_err(e))?;
                    let extract_ty = if col.crypto_meta.is_some() {
                        &SqlType::VarBinary(Some(8000))
                    } else {
                        &col.sql_type
                    };
                    vals.push(sqlite_value_to_sql_value(raw, extract_ty)?);
                }
                rows.push(vals);
            }

            Ok(())
        })();
        Ok((ResultSet { columns: bound.columns.clone(), rows }, read.err()))
    }

    pub(super) fn run_bound_write(
        &mut self,
        bound: &pockettsql_binder::BoundWrite,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        self.execute_bound_write(bound, outputs, None)
    }

    pub(super) fn run_bound_write_capturing_identity(
        &mut self,
        bound: &pockettsql_binder::BoundWrite,
        outputs: &mut Vec<ExecOutput>,
        explicit: Option<&ColumnCatalogMeta>,
    ) -> Result<(), SqlError> {
        // Hidden RETURNING performs a write followed by fallible decoding
        // even when the public statement has no OUTPUT. Enter the same
        // transaction/savepoint boundary before SQLite takes its first step.
        if explicit.is_some() && bound.output_columns.is_empty() {
            return self.with_write_scope(true, outputs, |session, out| {
                session.execute_bound_write(bound, out, explicit)
            });
        }
        self.execute_bound_write(bound, outputs, explicit)
    }

    fn execute_bound_write(
        &mut self,
        bound: &pockettsql_binder::BoundWrite,
        outputs: &mut Vec<ExecOutput>,
        explicit: Option<&ColumnCatalogMeta>,
    ) -> Result<(), SqlError> {
        let sqlite_params: Vec<rusqlite::types::Value> = bound
            .params
            .iter()
            .map(sql_value_to_sqlite_param)
            .collect();

        self.evaluate_constants(bound.startup.as_deref(), &bound.params, &self.conn)?;
        let autocommit = self.transaction.depth() == 0;
        let touched = std::mem::take(&mut self.cold_mut().statement_rows);
        if self.cancel_flag.load(Ordering::Acquire) {
            return Err(SqlError::cancelled());
        }
        if let Some(dest) = &bound.output_into
            && let Some(flow) = &dest.insert_flow
        {
            self.execute_insert_flow(bound, dest, flow, &sqlite_params, explicit, outputs)?;
        } else if !bound.output_columns.is_empty() || explicit.is_some() {
            // An OUTPUT destination can replace last_insert_rowid. Capture
            // the actual source identity as a private RETURNING column.
            let sql = explicit.map(|id| {
                let separator = if bound.output_columns.is_empty() { " RETURNING " } else { ", " };
                format!("{}{separator}{}", bound.sql, sqlite_ident(&id.name))
            });
            let mut identity = None;
            let mut stmt = self
                .conn
                .prepare_cached(sql.as_deref().unwrap_or(&bound.sql))
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut rows_iter = stmt
                .query(rusqlite::params_from_iter(sqlite_params.iter()))
                .map_err(|e| self.map_sqlite_err(e))?;

            let mut rows = Vec::new();
            let mut count = 0u64;
            while let Some(row) = rows_iter.next().map_err(|e| self.map_sqlite_err_for_write(e, bound))? {
                count += 1;
                if let Some(id) = explicit {
                    let raw = row.get_ref(bound.output_columns.len()).map_err(|e| self.map_sqlite_err(e))?;
                    identity = Some(sqlite_value_to_sql_value(raw, &id.sql_type)?.as_i64()?
                        .ok_or_else(|| SqlError::internal("Missing explicit identity."))?);
                    if bound.output_columns.is_empty() {
                        continue;
                    }
                }
                let mut vals = Vec::with_capacity(bound.output_columns.len());
                for (idx, col) in bound.output_columns.iter().enumerate() {
                    let raw = row.get_ref(idx).map_err(|e| self.map_sqlite_err(e))?;
                    let extract_ty = if col.crypto_meta.is_some() {
                        &SqlType::VarBinary(Some(8000))
                    } else {
                        &col.sql_type
                    };
                    vals.push(sqlite_value_to_sql_value(raw, extract_ty)?);
                }
                rows.push(vals);
            }
            self.rowcount = i32::try_from(count).map_err(|_| SqlError::arithmetic_overflow("Write row count exceeds INT."))?;
            drop(rows_iter);
            drop(stmt);
            let source_id = (bound.track_identity && count > 0)
                .then(|| identity.unwrap_or_else(|| self.conn.last_insert_rowid()));
            if let Some(target) = &bound.output_into {
                let destination_id = self.insert_output_rows(target, &rows)?;
                if let Some(id) = source_id {
                    self.set_last_identity(destination_id.unwrap_or(id));
                }
            } else {
                if let Some(id) = source_id {
                    self.set_last_identity(id);
                }
                if !bound.output_columns.is_empty() {
                    outputs.push(ExecOutput::ResultSet(ResultSet {
                        columns: bound.output_columns.clone(),
                        rows,
                    }));
                }
            }
            if !self.nocount {
                outputs.push(ExecOutput::RowCount {
                    count,
                    is_select: false,
                });
            }
        } else {
            let (affected, lid_opt) = if let Some(coord_res) =
                self.try_execute_via_write_coordinator(bound, &sqlite_params)
            {
                coord_res?
            } else {
                if let Some((oid, phys)) = self.can_stage_tx_write(bound) {
                    let count_affected = self.try_count_staged_affected(&phys, bound, &sqlite_params)?;
                    self.stage_write(StagedWrite {
                        target_oid: oid,
                        bound: bound.clone(),
                        params: sqlite_params,
                    });
                    self.rowcount = count_affected as i32;
                    if !self.nocount {
                        outputs.push(ExecOutput::RowCount {
                            count: count_affected as u64,
                            is_select: false,
                        });
                    }
                    return Ok(());
                }
                if self.transaction.depth() > 0 && !self.transaction.storage_active() {
                    self.materialize_tx_to_sqlite()?;
                }
                let exec_write = |conn: &rusqlite::Connection| {
                    if bound.sql.len() > 4096 {
                        conn.prepare(&bound.sql)
                            .and_then(|mut s| s.execute(rusqlite::params_from_iter(sqlite_params.iter())))
                    } else {
                        conn.prepare_cached(&bound.sql)
                            .and_then(|mut s| s.execute(rusqlite::params_from_iter(sqlite_params.iter())))
                    }
                };
                let mut exec_res = if self.can_retry_as_writer()
                {
                    // Single non-blocking attempt to upgrade DEFERRED -> write; on busy/snapshot conflict,
                    // roll back the empty read snapshot immediately and acquire BEGIN IMMEDIATE.
                    exec_write(&self.conn)
                } else {
                    retry_busy(|| exec_write(&self.conn))
                };
                if let Err(rusqlite::Error::SqliteFailure(f, _)) = &exec_res
                    && self.can_retry_as_writer()
                    && (f.code == rusqlite::ErrorCode::DatabaseBusy
                        || f.code == rusqlite::ErrorCode::DatabaseLocked)
                {
                    self.retry_as_writer()?;
                    exec_res = retry_busy(|| exec_write(&self.conn));
                }
                let n = exec_res.map_err(|e| self.map_sqlite_err_for_write(e, bound))?;
                if self.transaction.depth() > 0 {
                    self.transaction.mark_write();
                }
                let lid = if bound.track_identity && n > 0 {
                    Some(self.conn.last_insert_rowid())
                } else {
                    None
                };
                (n, lid)
            };
            self.rowcount = affected as i32;
            if let Some(lid) = lid_opt {
                self.set_last_identity(lid);
            }
            if !self.nocount {
                outputs.push(ExecOutput::RowCount {
                    count: affected as u64,
                    is_select: false,
                });
            }
        }

        if autocommit && self.rowcount > 0 && let Some(oid) = self.cold().current_dml_target_oid {
            let touched = if touched.is_empty() { vec![(oid, "__table__".into())] } else { touched };
            self.instance.snapshot_manager.record_commit(&self.current_db(), &touched);
        }
        Ok(())
    }

    pub(super) fn try_execute_via_write_coordinator(
        &self,
        bound: &pockettsql_binder::BoundWrite,
        sqlite_params: &[rusqlite::types::Value],
    ) -> Option<Result<(usize, Option<i64>), SqlError>> {
        // The writer thread does not know the collation of the request.
        if self.transaction.depth() != 0
            || pockettsql_types::collation::other_database_collation().is_some()
            || !self.conn.is_autocommit()
            || self.cold().trigger_depth > 0
            || self.cold().identity_insert_table.is_some()
            || !bound.output_columns.is_empty()
            || bound.sql.contains(" RETURNING ")
            || self.instance.storage_config().group_commit_window_us == 0
            || !super::shared_writer::is_independent(&bound.sql)
            || !self.has_writer_settings()
        {
            return None;
        }
        let oid = self.cold().current_dml_target_oid?;
        // Skip writes that reference temp tables, attached cross-DB tables, stateful sequences, or session vars.
        if bound.sql.contains("\"__temp_")
            || bound.sql.contains("\"__tmp_")
            || bound.sql.contains("\"#")
            || self.has_attached_dbs()
            || bound.sql.contains("tsql_next_seq")
            || bound.sql.contains("tsql_get_var")
        {
            return None;
        }
        let target = match self.simple_write_target(oid) {
            Ok(Some(target)) if !target.has_foreign_keys => target,
            Ok(_) => return None,
            Err(e) => return Some(Err(e)),
        };
        let filegroup = target.filegroup;

        let cur_db = self.current_db();
        if !bound.sql.starts_with("INSERT ")
            && self.instance.snapshot_manager.has_snapshot_activity()
        {
            let (allow_snap, _) = self.instance.snapshot_manager.db_flags(&cur_db);
            if allow_snap {
                return None;
            }
        }
        let (alias, shard_path) = self.instance.shard_db_spec(&cur_db, &filegroup)?;
        let exec_sql = if alias != "main" {
            let prefix = format!("{}.", sqlite_ident(&alias));
            bound.sql.replace(&prefix, "")
        } else {
            bound.sql.clone()
        };
        let coord = Arc::clone(&self.instance.write_coordinator);
        let res = coord.execute_on_shard(
            &cur_db,
            &filegroup,
            shard_path,
            self.instance.storage_config(),
            exec_sql,
            sqlite_params.to_vec(),
        );
        self.shared.metrics.group_commit_batches.fetch_max(
            self.instance.write_coordinator.batches_committed.load(Ordering::Acquire),
            Ordering::AcqRel,
        );
        self.shared.metrics.group_commit_ops.fetch_max(
            self.instance.write_coordinator.ops_committed.load(Ordering::Acquire),
            Ordering::AcqRel,
        );
        Some(match res {
            Ok(Ok((affected, lid))) => {
                self.db_write_epoch.fetch_add(1, Ordering::Release);
                Ok((affected, (bound.track_identity && affected > 0).then_some(lid)))
            }
            Ok(Err(busy)) if super::fast_path::is_storage_lock(&busy) => return None,
            Ok(Err(sqlite_err)) => Err(self.map_sqlite_err_for_write(sqlite_err, bound)),
            Err(sql_err) => Err(sql_err),
        })
    }

    pub(crate) fn eval_expr_typed(
        &self,
        expr: &Expr,
        expected: Option<&SqlType>,
    ) -> Result<SqlValue, SqlError> {
        let bound = bind_with_target(expr, expected, |e| self.bind_scalar_expression(e))?;
        self.eval_bound_scalar(&bound, expected)
    }

    pub(super) fn bind_scalar_expression(&self, expr: &Expr) -> Result<pockettsql_binder::BoundQuery, SqlError> {
        let sel = SelectStmt {
            ctes: Vec::new(),
            xml_namespaces: Vec::new(),
            body: SetExpr::Query(QuerySpec {
                distinct: false,
                top: None,
                projection: vec![SelectItem::Expr {
                    expr: expr.clone(),
                    alias: None,
                }],
                into: None,
                from: Vec::new(),
                where_clause: None,
                group_by: Vec::new(),
                group_by_sets: None,
                group_all: false,
                having: None,
                window_defs: Vec::new(),
            }),
            order_by: Vec::new(),
            offset: None,
            fetch: None,
            for_json: None,
            for_xml: None,
            max_recursion: None,
            query_hints: Default::default(),
        };
        self.maybe_sync_dynamic_sys_views(&sel)?;
        bind_select(&sel, &self.conn, self)
    }

    fn eval_bound_scalar(
        &self,
        bound: &pockettsql_binder::BoundQuery,
        expected: Option<&SqlType>,
    ) -> Result<SqlValue, SqlError> {
        if matches!(expected, Some(SqlType::SqlVariant)) {
            pockettsql_types::variant::validate_source(&bound.columns[0].sql_type, false)?;
        }
        // The server stops at the first row of a condition, and finds no error there.
        if expected.is_some_and(|ty| *ty != SqlType::Bit) {
            self.evaluate_constants(bound.startup.as_deref(), &bound.params, &self.conn)?;
        }
        let mut stmt = self
            .conn
            .prepare_cached(&bound.sql)
            .map_err(|e| self.map_sqlite_err(e))?;
        let sqlite_params: Vec<rusqlite::types::Value> = bound
            .params
            .iter()
            .map(sql_value_to_sqlite_param)
            .collect();
        let mut rows = stmt
            .query(rusqlite::params_from_iter(sqlite_params.iter()))
            .map_err(|e| self.map_sqlite_err(e))?;
        let Some(row) = rows.next().map_err(|e| self.map_sqlite_err(e))? else {
            return Ok(SqlValue::Null);
        };
        let raw = row.get_ref(0).map_err(|e| self.map_sqlite_err(e))?;
        if matches!(expected, Some(SqlType::SqlVariant))
            && !matches!(bound.columns[0].sql_type, SqlType::SqlVariant | SqlType::Null)
        {
            let v = sqlite_value_to_sql_value(raw, &bound.columns[0].sql_type)?;
            return Ok(SqlValue::Variant {
                base_type: Box::new(bound.columns[0].sql_type.clone()),
                value: Box::new(v),
            });
        }
        let source = &bound.columns[0].sql_type;
        if let Some(target) = expected
            && *source == SqlType::SqlVariant
            && *target != SqlType::SqlVariant
        {
            return Err(SqlError::implicit_variant(target.sql_server_name()));
        }
        if source.is_clr() && let Some(target) = expected && target.is_string() {
            return Err(SqlError::implicit_conversion(source.sql_server_name(), "nvarchar"));
        }
        if let Some(target) = expected
            && target.is_string()
            && source.renders_as_text()
        {
            let value = sqlite_value_to_sql_value(raw, source)?;
            if value.is_null() {
                return Ok(value);
            }
            return pockettsql_types::text::convert(&value, source, pockettsql_types::text::NO_STYLE, target)
                .map(SqlValue::String);
        }
        let target_ty = expected.unwrap_or(source);
        if self.numeric_roundabort
            && let Some(SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale }) = expected
        {
            let orig_str = match raw {
                rusqlite::types::ValueRef::Text(t) => Some(pockettsql_binder::lower::storage_text(t, target_ty)?.trim().to_string()),
                rusqlite::types::ValueRef::Real(f) => Some(format!("{f}")),
                rusqlite::types::ValueRef::Integer(i) => Some(i.to_string()),
                _ => None,
            };
            if let Some(s) = orig_str
                && let Ok(orig) = SqlDecimal::parse(&s)
            {
                let res = orig.rescale(*scale)?;
                let int_digits = res
                    .unscaled
                    .abs()
                    .checked_div(10_i128.pow(*scale as u32))
                    .unwrap_or(0);
                let max_int = 10_i128
                    .checked_pow((precision.saturating_sub(*scale)) as u32)
                    .unwrap_or(i128::MAX);
                if int_digits >= max_int
                    || (*scale < orig.scale
                        && res.rescale(orig.scale).map(|r| r.unscaled != orig.unscaled).unwrap_or(true))
                {
                    return Err(SqlError::new(
                        8115,
                        16,
                        8,
                        "Arithmetic overflow error converting expression to data type numeric.",
                    ));
                }
            }
        }
        if let Some(exp @ (SqlType::TinyInt | SqlType::SmallInt | SqlType::Int)) = expected {
            let decoded = match raw {
                rusqlite::types::ValueRef::Null => SqlValue::Null,
                rusqlite::types::ValueRef::Integer(i) => SqlValue::BigInt(i),
                _ => sqlite_value_to_sql_value(raw, &bound.columns[0].sql_type)?,
            };
            return coerce_value(decoded, exp);
        }
        sqlite_value_to_sql_value(raw, target_ty)
    }

    /// The warning of a condition comes before the output of its statements.
    fn note_condition(&self, outputs: &mut Vec<ExecOutput>) {
        let seen = self.runtime.read().null_eliminated.swap(false, std::sync::atomic::Ordering::Relaxed);
        if seen && self.ansi_warnings {
            outputs.push(ExecOutput::null_eliminated());
        }
        if !self.ansi_warnings {
            let seen = std::mem::take(&mut self.runtime.write().arithmetic_notice);
            outputs.extend(ExecOutput::arithmetic_notices(seen));
        }
    }

    pub(super) fn eval_condition(&self, cond: &Expr) -> Result<bool, SqlError> {
        let val = self.eval_expr_typed(cond, Some(&SqlType::Bit))?;
        Ok(val.as_bool()?.unwrap_or(false))
    }



    /// The query of `SELECT @a = …` with each value in the type of its variable,
    /// as SET gives it. None is a query that needs no conversion.
    fn with_variable_types(
        &self, assign: &SelectAssignStmt, select: &SelectStmt, columns: &[ColumnMeta],
    ) -> Option<SelectStmt> {
        // DISTINCT compares the values before the conversion.
        if assign.distinct {
            return None;
        }
        let mut typed = select.clone();
        let SetExpr::Query(query) = &mut typed.body else { return None };
        let mut changed = false;
        for (((name, _), column), item) in assign.assignments.iter().zip(columns).zip(&mut query.projection) {
            if let Some((ty, _)) = self.cold().vars.get(&name.name_key())
                && takes_type(&column.sql_type, ty)
                && let SelectItem::Expr { expr, .. } = item
            {
                *expr = Expr::Cast { expr: Box::new(std::mem::replace(expr, Expr::Null)), sql_type: ty.clone(), is_try: false };
                changed = true;
            }
        }
        changed.then_some(typed)
    }

    fn exec_select_assign_stmt(&mut self, sa: &SelectAssignStmt) -> Result<FlowSignal, SqlError> {
        let assigned_names: Vec<String> = sa
            .assignments
            .iter()
            .map(|(n, _)| n.name_key())
            .collect();
        // Later assignments see the values of earlier ones.
        let is_self_ref = (!sa.from.is_empty() || sa.assignments.len() > 1)
            && sa
                .assignments
                .iter()
                .any(|(_, e)| expr_references_any_var(e, &assigned_names));
        if is_self_ref {
            for (var_name, _) in &sa.assignments {
                if !self.cold().vars.contains_key(&var_name.name_key()) {
                    return Err(undeclared_target(var_name));
                }
            }
            let mut col_proj: Vec<Expr> = Vec::new();
            let rewritten_rhs: Vec<Expr> = sa
                .assignments
                .iter()
                .map(|(_, e)| {
                    extract_col_exprs_for_select_assign(e, &assigned_names, &mut col_proj)
                })
                .collect();
            if col_proj.is_empty() {
                col_proj.push(Expr::Int("1".into()));
            }
            let temp_count = col_proj.len();
            let projection: Vec<SelectItem> = col_proj
                .into_iter()
                .map(|e| SelectItem::Expr {
                    expr: e,
                    alias: None,
                })
                .collect();
            let sel = SelectStmt {
                ctes: sa.ctes.clone(),
                xml_namespaces: Vec::new(),
                body: SetExpr::Query(QuerySpec {
                    distinct: sa.distinct,
                    top: sa.top.clone(),
                    projection,
                    into: None,
                    from: sa.from.clone(),
                    where_clause: sa.where_clause.clone(),
                    group_by: sa.group_by.clone(),
                    group_by_sets: sa.group_by_sets.clone(),
                    group_all: false,
                    having: sa.having.clone(),
                    window_defs: Vec::new(),
                }),
                order_by: sa.order_by.clone(),
                offset: sa.offset.clone(),
                fetch: sa.fetch.clone(),
                for_json: None,
                for_xml: None,
                max_recursion: sa.max_recursion,
                query_hints: Default::default(),
            };
            let (sel_rewritten, mstvf_temps) = self.materialize_mstvfs_in_select(&sel)?;
            let eff_sel = sel_rewritten.as_ref().unwrap_or(&sel);
            let bound = bind_select(eff_sel, &self.conn, self);
            let rs_res = bound.and_then(|b| self.run_bound_query(&b));
            self.drop_mstvf_temps(&mstvf_temps);
            let rs = rs_res?;
            self.rowcount = rs.rows.len() as i32;
            let loop_res: Result<(), SqlError> = (|| {
                for row in rs.rows {
                    for (idx, val) in row.into_iter().enumerate() {
                        let tk = format!("__sa_{idx}");
                        let ty = match &rs.columns[idx].sql_type {
                            SqlType::Null => val.default_type(),
                            ty => ty.clone(),
                        };
                        self.cold_mut().vars.insert(tk, (ty, val));
                    }
                    for ((var_name, _), rw_e) in
                        sa.assignments.iter().zip(rewritten_rhs.iter())
                    {
                        let key = var_name.name_key();
                        let Some((ty, _)) = self.cold().vars.get(&key).cloned() else {
                            return Err(undeclared_target(var_name));
                        };
                        let next = self.eval_expr_typed(rw_e, Some(&ty))?;
                        self.cold_mut().vars.insert(key, (ty, next));
                    }
                }
                Ok(())
            })();
            for idx in 0..temp_count {
                self.cold_mut().vars.remove(&format!("__sa_{idx}"));
            }
            loop_res?;
            return Ok(FlowSignal::None);
        }

        let sel = super::compile_check::assigned_select(sa);
        let (sel_rewritten, mstvf_temps) = self.materialize_mstvfs_in_select(&sel)?;
        let eff_sel = sel_rewritten.as_ref().unwrap_or(&sel);
        let bound = bind_select(eff_sel, &self.conn, self).and_then(|bound| {
            for ((name, _), column) in sa.assignments.iter().zip(&bound.columns) {
                if let Some((ty, _)) = self.cold().vars.get(&name.name_key()) {
                    column.sql_type.validate_assignment_pair(ty)?;
                }
            }
            match self.with_variable_types(sa, eff_sel, &bound.columns) {
                Some(typed) => bind_select(&typed, &self.conn, self),
                None => Ok(bound),
            }
        });
        let rs_res = bound.and_then(|b| self.run_bound_query(&b));
        self.drop_mstvf_temps(&mstvf_temps);
        let rs = rs_res?;
        self.rowcount = rs.rows.len() as i32;
        for row in rs.rows {
            for (((var_name, _), val), column) in sa.assignments.iter().zip(row).zip(&rs.columns) {
                let key = var_name.name_key();
                let Some((ty, _)) = self.cold().vars.get(&key).cloned() else {
                    return Err(undeclared_target(var_name));
                };
                let next = assigned_value(val, &column.sql_type, &ty)?;
                self.cold_mut().vars.insert(key, (ty, next));
            }
        }
        Ok(FlowSignal::None)
    }

    fn exec_set_option_stmt(&mut self, opt: &SetOptionStmt) -> Result<FlowSignal, SqlError> {
        let on = opt.value.eq_ignore_ascii_case("ON");
        if self.set_execution_mode(&opt.option, on) {
            return Ok(FlowSignal::None);
        }
        if opt.option.eq_ignore_ascii_case("NOCOUNT") {
            self.nocount = on;
        } else if opt.option.eq_ignore_ascii_case("XACT_ABORT") {
            self.xact_abort = on;
        } else if opt.option.eq_ignore_ascii_case("FMTONLY") {
            self.fmtonly = on;
        } else if opt.option.eq_ignore_ascii_case("IMPLICIT_TRANSACTIONS") {
            self.implicit_transactions = on;
        } else if opt.option.eq_ignore_ascii_case("ANSI_NULLS") {
            self.ansi_nulls = on;
            self.sync_runtime_set_options();
        } else if opt.option.eq_ignore_ascii_case("CONCAT_NULL_YIELDS_NULL") {
            self.concat_null_yields_null = on;
            self.sync_runtime_set_options();
        } else if opt.option.eq_ignore_ascii_case("QUOTED_IDENTIFIER") {
            self.quoted_identifier = on;
            self.sync_runtime_set_options();
        } else if opt.option.eq_ignore_ascii_case("ARITHABORT") {
            self.arithabort = on;
            self.sync_runtime_set_options();
        } else if opt.option.eq_ignore_ascii_case("ARITHIGNORE") {
            self.arithignore = on;
            self.sync_runtime_set_options();
        } else if opt.option.eq_ignore_ascii_case("ANSI_WARNINGS") {
            self.ansi_warnings = on;
            self.sync_runtime_set_options();
        } else if opt.option.eq_ignore_ascii_case("ANSI_PADDING") {
            self.ansi_padding = on;
            self.sync_runtime_set_options();
        } else if opt.option.eq_ignore_ascii_case("ANSI_NULL_DFLT_ON") {
            self.ansi_null_dflt_on = on;
        } else if opt.option.eq_ignore_ascii_case("ANSI_NULL_DFLT_OFF") {
            self.ansi_null_dflt_on = !on;
        } else if opt.option.eq_ignore_ascii_case("CURSOR_CLOSE_ON_COMMIT") {
            self.cursor_close_on_commit = on;
        } else if opt.option.eq_ignore_ascii_case("NUMERIC_ROUNDABORT") {
            self.numeric_roundabort = on;
            self.sync_runtime_set_options();
        } else if opt.option.eq_ignore_ascii_case("ANSI_DEFAULTS") {
            self.ansi_nulls = on;
            self.ansi_null_dflt_on = on;
            self.ansi_padding = on;
            self.ansi_warnings = on;
            self.cursor_close_on_commit = on;
            self.implicit_transactions = on;
            self.quoted_identifier = on;
            self.sync_runtime_set_options();
        } else if opt.option.eq_ignore_ascii_case("ROWCOUNT") {
            let n = if let Some(expr) = &opt.value_expr {
                let v = self.eval_expr_typed(expr, Some(&SqlType::BigInt))?;
                sql_value_as_i64(&v).ok_or_else(|| {
                    SqlError::invalid_syntax("Incorrect syntax near SET ROWCOUNT.")
                })?
            } else {
                opt.value.trim().parse::<i64>().map_err(|_| SqlError::invalid_syntax("Invalid SET ROWCOUNT value."))?
            };
            if n < 0 {
                return Err(SqlError::new(
                    195,
                    15,
                    10,
                    "SET ROWCOUNT value must be >= 0.",
                ));
            }
            self.rowcount_limit = n;
        } else if opt.option.eq_ignore_ascii_case("DATEFIRST") {
            let df = if let Some(expr) = &opt.value_expr {
                if matches!(expr, Expr::Null | Expr::Ident(_) | Expr::QuotedIdent(_)) {
                    return Err(SqlError::new(2743, 16, 3, "SET DATEFIRST option requires integer parameter."));
                }
                let bound = self.bind_scalar_expression(expr)?;
                if !bound.columns.first().is_some_and(|column| column.sql_type.is_integer()) {
                    return Err(SqlError::new(2743, 16, 3, "SET DATEFIRST option requires integer parameter."));
                }
                let v = self.eval_expr_typed(expr, Some(&SqlType::Int))?;
                sql_value_as_i64(&v).unwrap_or(0) as i32
            } else {
                opt.value.trim().parse::<i32>().unwrap_or(0)
            };
            if !(1..=7).contains(&df) {
                return Err(SqlError::new(2742, 16, 1, format!("SET DATEFIRST {df} is out of range.")));
            }
            self.datefirst = df;
        } else if opt.option.eq_ignore_ascii_case("DATEFORMAT") {
            let resolved = if let Some(var_name) = opt.value.strip_prefix('@') {
                self.cold().vars
                    .get(&var_name.name_key())
                    .filter(|(_, v)| !v.is_null())
                    .map(|(_, v)| v.to_display_string())
                    .unwrap_or_default()
            } else {
                opt.value.clone()
            }
            .trim()
            .name_key();
            if !matches!(
                resolved.as_str(),
                "mdy" | "dmy" | "ymd" | "ydm" | "myd" | "dym"
            ) {
                return Err(SqlError::new(
                    2931,
                    16,
                    1,
                    format!("The dateformat value '{resolved}' is invalid."),
                ));
            }
            self.cold_mut().dateformat = resolved;
        } else if opt.option.eq_ignore_ascii_case("CONTEXT_INFO") {
            let expr = opt.value_expr.as_ref().ok_or_else(|| SqlError::invalid_syntax("Missing CONTEXT_INFO value."))?;
            let bound = self.bind_scalar_expression(expr)?;
            let value = self.eval_bound_scalar(&bound, None)?;
            self.cold_mut().context_info = value.into_context_info(&bound.columns[0].sql_type)?;
        } else if opt.option.eq_ignore_ascii_case("STATISTICS IO") {
            self.stats_io = on;
        } else if opt.option.eq_ignore_ascii_case("STATISTICS TIME") {
            self.stats_time = on;
        } else if opt.option.eq_ignore_ascii_case("TEXTSIZE") {
            let n = if let Some(expr) = &opt.value_expr {
                let v = self.eval_expr_typed(expr, Some(&SqlType::BigInt))?;
                sql_value_as_i64(&v).unwrap_or(-1)
            } else {
                opt.value.trim().parse::<i64>().unwrap_or(-1)
            };
            self.textsize = if n <= 0 { 2_147_483_647 } else { n.min(2_147_483_647) };
            self.sync_runtime_set_options();
        } else if opt.option.eq_ignore_ascii_case("IDENTITY_INSERT") {
            let Some(ref tbl_name) = opt.target_table else {
                return Err(SqlError::invalid_syntax("SET IDENTITY_INSERT requires a table name."));
            };
            let target = pockettsql_binder::binder::BindContext::new(&self.conn, self).resolve_insert_target(tbl_name).map_err(|_| {
                SqlError::new(
                    1088,
                    16,
                    11,
                    format!(
                        "Cannot find the object \"{}\" because it does not exist or you do not have permissions.",
                        tbl_name.display()
                    ),
                )
            })?;
            let tm = &target.table;
            if !tm.columns.iter().any(|c| c.is_identity) {
                return Err(SqlError::new(
                    8106,
                    16,
                    1,
                    format!(
                        "Table '{}' does not have the identity property. Cannot perform SET operation.",
                        tbl_name.display()
                    ),
                ));
            }
            let canon_key = self.identity_insert_key(tm, target.attached_catalog.as_deref())?;
            if on {
                if let Some(ref existing) = self.cold().identity_insert_table
                    && existing != &canon_key
                {
                    return Err(SqlError::new(
                        8107,
                        16,
                        1,
                        format!(
                            "IDENTITY_INSERT is already ON for table '{existing}'. Cannot perform SET operation for table '{canon_key}'."
                        ),
                    ));
                }
                self.cold_mut().identity_insert_table = Some(canon_key);
            } else if self.cold().identity_insert_table.as_deref() == Some(canon_key.as_str()) {
                self.cold_mut().identity_insert_table = None;
            }
        } else if opt.option.eq_ignore_ascii_case("MAX_CONNECTIONS") {
            return Err(SqlError::new(
                195,
                15,
                1,
                "'MAX_CONNECTIONS' is not a recognized SET option.",
            ));
        } else if opt.option.eq_ignore_ascii_case("DEADLOCK_PRIORITY") {
            let prio: i8 = if let Some(expr) = &opt.value_expr {
                match expr {
                    Expr::Ident(s) => match s.to_ascii_uppercase().as_str() {
                        "LOW" => -5,
                        "NORMAL" => 0,
                        "HIGH" => 5,
                        _ => {
                            return Err(SqlError::new(
                                1018,
                                15,
                                1,
                                format!("Incorrect syntax near '{s}'."),
                            ));
                        }
                    },
                    _ => {
                        let v = self.eval_expr_typed(expr, Some(&SqlType::SqlVariant))?;
                        match v {
                            SqlValue::String(s) => match s.trim().to_ascii_uppercase().as_str() {
                                "LOW" => -5,
                                "NORMAL" => 0,
                                "HIGH" => 5,
                                other => {
                                    return Err(SqlError::new(
                                        1018,
                                        15,
                                        1,
                                        format!("The value '{other}' is not valid for SET DEADLOCK_PRIORITY."),
                                    ));
                                }
                            },
                            other => {
                                let n = sql_value_as_i64(&other).ok_or_else(|| {
                                    SqlError::new(1018, 15, 1, "Invalid DEADLOCK_PRIORITY value.")
                                })?;
                                if !(-10..=10).contains(&n) {
                                    return Err(SqlError::new(
                                        1018,
                                        15,
                                        1,
                                        "DEADLOCK_PRIORITY integer value must be between -10 and 10.",
                                    ));
                                }
                                n as i8
                            }
                        }
                    }
                }
            } else {
                match opt.value.trim().to_ascii_uppercase().as_str() {
                    "LOW" => -5,
                    "NORMAL" => 0,
                    "HIGH" => 5,
                    s => {
                        let n = s.parse::<i64>().map_err(|_| {
                            SqlError::new(1018, 15, 1, "Invalid DEADLOCK_PRIORITY value.")
                        })?;
                        if !(-10..=10).contains(&n) {
                            return Err(SqlError::new(
                                1018,
                                15,
                                1,
                                "DEADLOCK_PRIORITY integer value must be between -10 and 10.",
                            ));
                        }
                        n as i8
                    }
                }
            };
            self.deadlock_priority = prio;
            self.instance
                .lock_manager
                .set_session_priority(self.session_id, prio);
        } else if opt.option.eq_ignore_ascii_case("TRANSACTION ISOLATION LEVEL") {
            if let Some(lvl) = IsolationLevel::parse_tsql(&opt.value) {
                self.isolation_level = lvl;
            }
        } else if opt.option.eq_ignore_ascii_case("LOCK_TIMEOUT") {
            let ms = if let Some(expr) = &opt.value_expr {
                let v = self.eval_expr_typed(expr, Some(&SqlType::Int))?;
                sql_value_as_i64(&v).unwrap_or(-1)
            } else {
                opt.value.trim().parse::<i64>().unwrap_or(-1)
            };
            self.lock_timeout_ms = ms;
        } else if opt.option.eq_ignore_ascii_case("LANGUAGE") {
            let resolved = if let Some(var_name) = opt.value.strip_prefix('@') {
                self.cold().vars
                    .get(&var_name.name_key())
                    .filter(|(_, v)| !v.is_null())
                    .map(|(_, v)| v.to_display_string())
                    .unwrap_or_default()
            } else {
                opt.value.clone()
            };
            if !resolved.trim().is_empty() {
                let found = self.conn.query_row(
                    "SELECT name, datefirst, dateformat FROM __view_sys_syslanguages
                     WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                        OR alias = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![resolved.trim()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .optional().map_err(|e| self.map_sqlite_err(e))?;
                let Some(language) = found else {
                    // TRY hides this error, but CATCH does not run.
                    if self.cold().try_depth > 0 {
                        return Ok(FlowSignal::None);
                    }
                    return Err(SqlError::new(2740, 16, 1, format!(
                        "SET LANGUAGE failed because '{resolved}' is not an official language name or a language alias on this SQL Server.")));
                };
                let (lang, df, dfmt) = language;
                self.datefirst = df;
                let c = self.cold_mut();
                c.language = lang;
                c.dateformat = dfmt;
            }
        }
        self.sync_runtime_set_options();
        Ok(FlowSignal::None)
    }


    fn exec_backup_restore_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::BackupDatabase { .. } if self.transaction.depth() > 0 => {
                Err(SqlError::new(3021, 16, 0, "Cannot perform a backup or restore operation within a transaction.")
                    .followed_by(SqlError::new(3013, 16, 1, "BACKUP DATABASE is terminating abnormally.")))
            }
            Stmt::BackupDatabase { name, disk_path } => {
                self.instance.backup_database(name, disk_path).map_err(|mut err| {
                    if err.number == 911 {
                        err.state = 11;
                        return err.followed_by(SqlError::new(
                            3013,
                            16,
                            1,
                            "BACKUP DATABASE is terminating abnormally.",
                        ));
                    }
                    err
                })?;
                outputs.push(ExecOutput::message(format!(
                    "Processed database '{name}' backup to '{disk_path}'."
                )));
                Ok(FlowSignal::None)
            }
            Stmt::BackupLog { name, disk_path } => {
                let entries = self.instance.backup_log(name, disk_path)?;
                outputs.push(ExecOutput::message(format!(
                    "BACKUP LOG successfully processed {entries} log record(s) for database '{name}' to '{disk_path}'."
                )));
                Ok(FlowSignal::None)
            }
            Stmt::RestoreDatabase {
                name,
                disk_path,
                replace,
                stop_at,
                recovery,
            } => {
                let instance = Arc::clone(&self.instance);
                let _restore = instance.acquire_restore()?;
                let canonical = self
                    .instance
                    .resolve_database_name(name)?
                    .unwrap_or_else(|| name.clone());
                if disk_path.is_empty() && *recovery {
                    self.instance.check_restore_ready(&canonical)?;
                    self.instance.finish_restore(&canonical, true)?;
                    outputs.push(ExecOutput::message(format!(
                        "RESTORE DATABASE successfully recovered database '{name}'."
                    )));
                    return Ok(FlowSignal::None);
                }
                // Validate and snapshot the replay source before replacing the destination.
                let stop_at_ms = stop_at.as_deref().map(pockettsql_catalog::parse_stop_at_utc_ms).transpose()?;
                let replay_entries = if let Some(stop_ms) = stop_at_ms {
                    let archive = self.instance.wal_archiver();
                    if !archive.is_enabled() {
                        return Err(SqlError::internal("STOPAT requires WAL archiving"));
                    }
                    archive.entries_between(&canonical, i64::MIN, stop_ms)?
                } else {
                    Vec::new()
                };
                let (_, position) = self.instance.restore_snapshot(name, disk_path, *replace, stop_at_ms)?;
                let canonical = self
                    .instance
                    .resolve_database_name(name)?
                    .unwrap_or(canonical);
                self.replay_archive(&canonical, replay_entries.into_iter().filter(|entry| entry.seq > position))?;
                self.instance.finish_restore(&canonical, *recovery)?;
                if *recovery && self.current_db().same_name(&canonical) {
                    let slot = RuntimeSlot::new(Arc::clone(&self.runtime));
                    let (_, new_conn) = self
                        .instance
                        .open_database_connection_with_slot(&canonical, slot.clone())?;
                    self.conn.clear_fast_stmts();
                    self.conn.replace(new_conn, slot);
                    self.attach_scalar_udf_hook();
                    self.refresh_db_schema_handle(&canonical);
                }
                outputs.push(ExecOutput::message(format!(
                    "RESTORE DATABASE successfully processed database '{name}' from '{disk_path}'."
                )));
                Ok(FlowSignal::None)
            }
            Stmt::RestoreLog {
                name,
                disk_path,
                stop_at,
                recovery,
            } => {
                let instance = Arc::clone(&self.instance);
                let _restore = instance.acquire_restore()?;
                let canonical = self
                    .instance
                    .resolve_database_name(name)?
                    .unwrap_or_else(|| name.clone());
                let stop_ms = match stop_at {
                    Some(s) => Some(pockettsql_catalog::parse_stop_at_utc_ms(s)?),
                    None => None,
                };
                let entries = self
                    .instance
                    .read_log_backup(&canonical, disk_path, stop_ms)?;
                if !entries.is_empty() {
                    self.instance.mark_restore_in_progress(&canonical)?;
                    self.replay_archive(&canonical, entries)?;
                }
                self.instance.finish_restore(&canonical, *recovery)?;
                if *recovery && self.current_db().same_name(&canonical) {
                    let slot = RuntimeSlot::new(Arc::clone(&self.runtime));
                    let (_, new_conn) = self
                        .instance
                        .open_database_connection_with_slot(&canonical, slot.clone())?;
                    self.conn.clear_fast_stmts();
                    self.conn.replace(new_conn, slot);
                    self.attach_scalar_udf_hook();
                    self.refresh_db_schema_handle(&canonical);
                }
                outputs.push(ExecOutput::message(format!(
                    "RESTORE LOG successfully processed database '{name}' from '{disk_path}'."
                )));
                Ok(FlowSignal::None)
            }
            _ => unreachable!(),
        }
    }

    fn exec_dbcc_checkident_stmt(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        let Stmt::DbccCheckIdent { table, reseed, noreseed, no_infomsgs, last_value } = stmt else { unreachable!() };
        let table = match table.parts.as_slice() {
            [name] if name.starts_with('@') => {
                let value = self.cold().vars.get(&name[1..].name_key()).map(|(_, v)| v.to_display_string()).unwrap_or_default();
                let parts: Vec<String> = value
                    .split('.')
                    .map(|p| p.trim().trim_matches(|c| matches!(c, '[' | ']' | '"')).to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if parts.is_empty() {
                    return Err(SqlError::invalid_object(&value));
                }
                ObjectName::from(parts)
            }
            _ => table.clone(),
        };
        let tm = self.resolve_user_table(&table).map_err(|e| if e.number == 208 {
            SqlError::new(2501, 16, 45, format!(
                "Cannot find a table or object with the name \"{}\". Check the system catalog.", table.display()))
        } else {
            e
        })?;
        let Some(column) = tm.columns.iter().find(|c| c.is_identity) else {
            return Err(SqlError::new(7997, 16, 1, format!("'{}' does not contain an identity column.", tm.table_name)));
        };
        let current: Option<i64> = if tm.custom_identity().is_some() {
            let state = pockettsql_catalog::schema::identity_state_table(tm.object_id);
            self.conn.query_row(&format!("SELECT last_value FROM {state} WHERE object_id=?1"), [tm.object_id], |r| r.get(0))
        } else {
            self.conn.query_row("SELECT MAX(seq) FROM main.sqlite_sequence WHERE name=?1", [&tm.physical_name], |r| r.get(0))
        }.map_err(|e| self.map_sqlite_err(e))?;
        // RESEED of a table that has used no value only changes its first value.
        let start = pockettsql_catalog::schema::identity_start(tm.object_id);
        let started: Option<i64> = self.conn.query_row(
            "SELECT MAX(seq) FROM main.sqlite_sequence WHERE name=?1", [&start], |r| r.get(0)).map_err(|e| self.map_sqlite_err(e))?;
        let unused = current.is_none() || current == started;
        let falling = column.identity_increment < 0;
        // The value that is furthest along in the direction of the counter.
        let used: Option<i64> = self.conn.query_row(
            &format!("SELECT CAST({}({}) AS INTEGER) FROM {}", if falling { "MIN" } else { "MAX" },
                sqlite_ident(&column.name), sqlite_ident(&tm.physical_name)),
            [], |r| r.get(0),
        ).map_err(|e| self.map_sqlite_err(e))?;
        let current = current.filter(|_| !unused);
        let shown = |value: Option<i64>| value.map_or("NULL".to_owned(), |v| v.to_string());
        let message = if let Some(value) = reseed {
            let SqlValue::BigInt(value) = self.eval_expr_typed(value, Some(&SqlType::BigInt))? else {
                return Err(SqlError::syntax("Incorrect syntax near 'RESEED'.", 1));
            };
            // A table that has used no value yet gives this one to its next row.
            let last = if !unused || *last_value { Some(value) } else { value.checked_sub(column.identity_increment) };
            let last = last.ok_or_else(|| SqlError::arithmetic_overflow("bigint"))?;
            self.reset_identity_counter(&tm, last, used)?;
            self.conn.execute("DELETE FROM main.sqlite_sequence WHERE name=?1", [&start]).map_err(|e| self.map_sqlite_err(e))?;
            if unused && !last_value {
                self.conn.execute("INSERT INTO main.sqlite_sequence(name,seq) VALUES(?1,?2)", params![start, last])
                    .map_err(|e| self.map_sqlite_err(e))?;
            }
            ExecOutput::info(7989, 0, 3, format!("Checking identity information: current identity value '{}'.", shown(current)))
        } else {
            if let (false, Some(last), Some(used)) = (noreseed, current, used)
                && (if falling { used < last } else { used > last })
            {
                self.reset_identity_counter(&tm, used, Some(used))?;
            }
            ExecOutput::info(7998, 0, 3, format!(
                "Checking identity information: current identity value '{}', current column value '{}'.", shown(current), shown(used)))
        };
        if !no_infomsgs {
            outputs.push(message);
            outputs.push(ExecOutput::info(
                2528, 0, 1, "DBCC execution completed. If DBCC printed error messages, contact your system administrator."));
        }
        Ok(FlowSignal::None)
    }

    /// `used` is the largest value in the table. SQLite never counts from a
    /// smaller one or from below zero, so such a table gets its own counter.
    fn reset_identity_counter(&mut self, tm: &TableMeta, last: i64, used: Option<i64>) -> Result<(), SqlError> {
        let mut own = tm.custom_identity().is_some();
        if !own && last < used.unwrap_or(0).max(0) {
            let mut counted = tm.clone();
            counted.counts_identity = true;
            pockettsql_binder::ddl::atomic_ddl(&self.conn, || {
                pockettsql_catalog::schema::install_identity_state(&self.conn, &counted)
            })?;
            self.invalidate_db_schema();
            own = true;
        }
        if own {
            let state = pockettsql_catalog::schema::identity_state_table(tm.object_id);
            let changed = self.conn.execute(
                &format!("UPDATE {state} SET last_value=?1 WHERE object_id=?2"), params![last, tm.object_id],
            ).map_err(|e| self.map_sqlite_err(e))?;
            if changed != 1 {
                return Err(SqlError::internal("Missing custom identity counter."));
            }
        } else {
            self.conn.execute(
                "INSERT OR REPLACE INTO main.sqlite_sequence(rowid,name,seq)
                 VALUES((SELECT rowid FROM main.sqlite_sequence WHERE name=?1),?1,?2)",
                params![tm.physical_name, last],
            ).map_err(|e| self.map_sqlite_err(e))?;
        }
        Ok(())
    }

}

/// Whether a declaration reads the name as a type of the server.
fn is_system_type(name: &str) -> bool {
    parse_batch(&format!("DECLARE @x {}", sqlite_ident(name))).is_ok_and(|batch|
        matches!(batch.statements.first(), Some(Stmt::Declare(variables)) if variables[0].table_type.is_none() && !matches!(variables[0].sql_type, SqlType::UserDefined(_))))
}
