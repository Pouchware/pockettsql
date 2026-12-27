//! EXECUTE AS of modules: the user that runs a module in place of its caller.

use std::sync::Arc;

use parking_lot::RwLock;
use pockettsql_catalog::SessionRuntimeInfo;
use pockettsql_parser::ExecuteAs;
use pockettsql_types::SqlError;
use rusqlite::{Connection, OptionalExtension, params};

use super::Session;

/// `execute_as_principal_id` of a module that runs as its owner.
const OWNER: i64 = -2;

/// Where the users of the running module start in the user stack.
#[derive(Debug, Clone, Default)]
pub(crate) struct ModuleUsers {
    base: usize,
    /// The user of EXECUTE AS CALLER.
    caller: Option<String>,
}

/// The users of the caller, restored when a module ends.
pub(super) struct CallerUsers {
    stack: Vec<String>,
    module: ModuleUsers,
}

fn module_user(conn: &Connection, module: i64, execute_as: Option<&ExecuteAs>) -> Result<Option<String>, SqlError> {
    let Some(execute_as) = execute_as else { return Ok(None) };
    if *execute_as == ExecuteAs::Owner {
        return Ok(Some("dbo".into()));
    }
    let saved: Option<String> = conn.query_row(
        "SELECT p.name FROM main.__sys_modules m JOIN main.__sys_principals p ON p.principal_id = m.execute_as WHERE m.object_id = ?1",
        [module], |row| row.get(0)).optional().map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(saved.or_else(|| match execute_as {
        ExecuteAs::User(name) => Some(name.clone()),
        _ => Some("dbo".into()),
    }))
}

/// Runs the body of a function with its object id and its user.
pub(super) fn inside_function<T>(
    conn: &Connection, runtime: &Arc<RwLock<SessionRuntimeInfo>>, function: i64, execute_as: Option<&ExecuteAs>,
    run: impl FnOnce() -> Result<T, SqlError>,
) -> Result<T, SqlError> {
    let user = module_user(conn, function, execute_as)?;
    let (caller, caller_user, caller_imp) = {
        let mut rt = runtime.write();
        let caller_imp = rt.impersonating_db_user;
        let caller_user = user.map(|user| {
            rt.impersonating_db_user = true;
            std::mem::replace(&mut rt.current_user_name, user)
        });
        (std::mem::replace(&mut rt.proc_id, function), caller_user, caller_imp)
    };
    let result = run();
    let mut rt = runtime.write();
    rt.proc_id = caller;
    if let Some(user) = caller_user {
        rt.current_user_name = user;
        rt.impersonating_db_user = caller_imp;
    }
    result
}

impl Session {
    /// Starts the scope of a module or of dynamic SQL: users set inside end with it.
    pub(super) fn enter_module_users(
        &mut self, module: i64, execute_as: Option<&ExecuteAs>,
    ) -> Result<CallerUsers, SqlError> {
        let user = module_user(&self.conn, module, execute_as)?;
        if let Some(ref target) = user && target.eq_ignore_ascii_case("guest") {
            let can_connect: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.__sys_permissions
                 WHERE grantee_principal_id = 2 AND class_desc = 'DATABASE'
                   AND permission_name = 'CONNECT' COLLATE SQL_Latin1_General_CP1_CI_AS AND state = 'G')",
                [], |r| r.get(0),
            ).unwrap_or(false);
            if !can_connect {
                return Err(SqlError::new(916, 14, 4, format!(
                    "The server principal \"public\" is not able to access the database \"{}\" under the current security context.",
                    self.current_db())));
            }
        }
        let caller = self.current_user_name().to_owned();
        let stack = self.cold().user_stack.clone();
        self.cold_mut().user_stack.extend(user);
        let inside = ModuleUsers { base: self.cold().user_stack.len(), caller: Some(caller) };
        let module = std::mem::replace(&mut self.cold_mut().module_users, inside);
        self.follow_user(&stack);
        Ok(CallerUsers { stack, module })
    }

    pub(super) fn leave_module_users(&mut self, users: CallerUsers) {
        let inside = std::mem::replace(&mut self.cold_mut().user_stack, users.stack);
        self.cold_mut().module_users = users.module;
        self.follow_user(&inside);
    }

    fn follow_user(&mut self, before: &[String]) {
        if self.cold().user_stack != before {
            self.sync_runtime_user();
        }
    }

    /// EXECUTE AS CALLER: the user that called the running module.
    pub(super) fn execute_as_caller(&mut self) {
        if let Some(caller) = self.cold().module_users.caller.clone() {
            self.cold_mut().user_stack.push(caller);
            self.sync_runtime_user();
        }
    }

    /// REVERT ends only what the running module has set itself.
    pub(super) fn revert_user(&mut self) {
        if self.cold().user_stack.len() > self.cold().module_users.base {
            self.cold_mut().user_stack.pop();
            self.sync_runtime_user();
        }
    }

    /// The user of EXECUTE AS has to exist when the module is created.
    pub(super) fn module_principal(&self, execute_as: Option<&ExecuteAs>) -> Result<Option<i64>, SqlError> {
        let name = match execute_as {
            None => return Ok(None),
            Some(ExecuteAs::Owner) => return Ok(Some(OWNER)),
            Some(ExecuteAs::Creator) => self.current_user_name(),
            Some(ExecuteAs::User(name)) => name,
        };
        let found: Option<(i64, String)> = self.conn.query_row(
            "SELECT principal_id, type FROM main.__sys_principals WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            [name], |row| Ok((row.get(0)?, row.get(1)?))).optional().map_err(|e| self.map_sqlite_err(e))?;
        match found {
            Some((_, kind)) if kind == "R" => Err(SqlError::new(15517, 16, 1, format!(
                "Cannot execute as the database principal because the principal \"{name}\" does not exist, this type of principal cannot be impersonated, or you do not have permission."))),
            Some((id, _)) => Ok(Some(id)),
            None if name.eq_ignore_ascii_case("dbo") => Ok(Some(1)),
            None => Err(SqlError::new(15151, 16, 1, format!(
                "Cannot execute as the user '{name}', because it does not exist or you do not have permission."))),
        }
    }
}

pub(super) fn save_module_principal(conn: &Connection, module: i64, principal: Option<i64>) -> Result<(), SqlError> {
    conn.execute("UPDATE __sys_modules SET execute_as = ?2 WHERE object_id = ?1 AND execute_as IS NOT ?2", params![module, principal])
        .map(drop).map_err(|e| SqlError::internal(e.to_string()))
}
