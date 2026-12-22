use pockettsql_types::collation::Name;
use chrono::Utc;
use pockettsql_catalog::{ensure_schema, find_module, find_table};
use pockettsql_parser::{ObjectName, PermKind, SecurableClass};
use pockettsql_types::SqlError;
use rusqlite::{Connection, OptionalExtension, params};

fn next_principal_id(conn: &Connection) -> Result<i64, SqlError> {
    conn.query_row(
        "SELECT COALESCE(MAX(CASE WHEN principal_id >= 5 AND principal_id < 16384 THEN principal_id ELSE 4 END), 4) + 1 FROM __sys_principals",
        [],
        |r| r.get(0),
    )
    .map_err(|e| SqlError::internal(e.to_string()))
}

fn find_principal_id(conn: &Connection, name: &str, req_type: Option<&str>) -> Result<Option<i64>, SqlError> {
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT principal_id, type FROM __sys_principals WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
            params![name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    match (row, req_type) {
        (Some((pid, ty)), Some(req)) if ty.same_name(req) => Ok(Some(pid)),
        (Some((pid, _)), None) => Ok(Some(pid)),
        _ => Ok(None),
    }
}

pub(crate) fn exec_create_user(
    conn: &Connection,
    name: &str,
    login: Option<&str>,
) -> Result<(), SqlError> {
    if find_principal_id(conn, name, None)?.is_some() {
        return Err(SqlError::new(
            15023,
            16,
            1,
            format!("User, group, or role '{name}' already exists in the current database."),
        ));
    }
    let pid = next_principal_id(conn)?;
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    conn.execute(
        "INSERT INTO __sys_principals (principal_id, name, type, type_desc, default_schema_name, create_date, is_fixed_role, login_name) VALUES (?1, ?2, 'S', 'SQL_USER', 'dbo', ?3, 0, ?4)",
        params![pid, name, now, login],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "INSERT OR REPLACE INTO __sys_permissions (class_desc, major_id, grantee_principal_id, permission_name, state)
         VALUES ('DATABASE', 0, ?1, 'CONNECT', 'G')",
        params![pid],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub(crate) fn exec_drop_user(
    conn: &Connection,
    name: &str,
    if_exists: bool,
) -> Result<(), SqlError> {
    let Some(pid) = find_principal_id(conn, name, Some("S"))? else {
        if if_exists {
            return Ok(());
        }
        return Err(SqlError::new(
            15151,
            16,
            1,
            format!("Cannot drop the user '{name}', because it does not exist or you do not have permission."),
        ));
    };
    conn.execute(
        "DELETE FROM __sys_role_members WHERE member_principal_id = ?1",
        params![pid],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "DELETE FROM __sys_permissions WHERE grantee_principal_id = ?1",
        params![pid],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "DELETE FROM __sys_principals WHERE principal_id = ?1",
        params![pid],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub(crate) fn exec_alter_user(
    conn: &Connection,
    name: &str,
    new_name: Option<&str>,
    default_schema: Option<Option<&str>>,
) -> Result<(), SqlError> {
    let Some(pid) = find_principal_id(conn, name, Some("S"))? else {
        return Err(SqlError::new(
            15151,
            16,
            1,
            format!(
                "Cannot alter the user '{name}', because it does not exist or you do not have permission."
            ),
        ));
    };
    if let Some(nn) = new_name {
        if let Some(other) = find_principal_id(conn, nn, None)?
            && other != pid
        {
            return Err(SqlError::new(
                15023,
                16,
                1,
                format!("User, group, or role '{nn}' already exists in the current database."),
            ));
        }
        conn.execute(
            "UPDATE __sys_principals SET name = ?1 WHERE principal_id = ?2",
            params![nn, pid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    if let Some(ds_opt) = default_schema {
        conn.execute(
            "UPDATE __sys_principals SET default_schema_name = ?1 WHERE principal_id = ?2",
            params![ds_opt, pid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub(crate) fn exec_create_role(conn: &Connection, name: &str) -> Result<(), SqlError> {
    if find_principal_id(conn, name, None)?.is_some() {
        return Err(SqlError::new(
            15023,
            16,
            1,
            format!("User, group, or role '{name}' already exists in the current database."),
        ));
    }
    let pid = next_principal_id(conn)?;
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    conn.execute(
        "INSERT INTO __sys_principals (principal_id, name, type, type_desc, default_schema_name, create_date, is_fixed_role) VALUES (?1, ?2, 'R', 'DATABASE_ROLE', NULL, ?3, 0)",
        params![pid, name, now],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub(crate) fn exec_drop_role(
    conn: &Connection,
    name: &str,
    if_exists: bool,
) -> Result<(), SqlError> {
    let Some(pid) = find_principal_id(conn, name, Some("R"))? else {
        if if_exists {
            return Ok(());
        }
        return Err(SqlError::new(
            15151,
            16,
            1,
            format!("Cannot drop the role '{name}', because it does not exist or you do not have permission."),
        ));
    };
    let has_members: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM __sys_role_members WHERE role_principal_id = ?1)", params![pid], |r| r.get(0))
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if has_members {
        return Err(SqlError::new(15144, 16, 1, "The role has members. It must be empty before it can be dropped."));
    }
    conn.execute(
        "DELETE FROM __sys_role_members WHERE role_principal_id = ?1 OR member_principal_id = ?1",
        params![pid],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "DELETE FROM __sys_permissions WHERE grantee_principal_id = ?1",
        params![pid],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "DELETE FROM __sys_principals WHERE principal_id = ?1",
        params![pid],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub(crate) fn exec_alter_role(
    conn: &Connection,
    role: &str,
    add: bool,
    member: &str,
) -> Result<(), SqlError> {
    let role_id = find_principal_id(conn, role, Some("R"))?
        .ok_or_else(|| SqlError::invalid_object(role))?;
    let member_id = find_principal_id(conn, member, None)?
        .ok_or_else(|| SqlError::invalid_object(member))?;
    if add {
        conn.execute(
            "INSERT OR IGNORE INTO __sys_role_members (role_principal_id, member_principal_id) VALUES (?1, ?2)",
            params![role_id, member_id],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    } else {
        conn.execute(
            "DELETE FROM __sys_role_members WHERE role_principal_id = ?1 AND member_principal_id = ?2",
            params![role_id, member_id],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub(crate) fn exec_permission_stmt(
    conn: &Connection,
    kind: &PermKind,
    db_name: &str,
    permissions: &[String],
    class: SecurableClass,
    target: Option<&ObjectName>,
    principal: &str,
) -> Result<(), SqlError> {
    let (class_desc, major_id) = if let Some(obj) = target {
        let name = obj.table_name();
        let missing = |kind: &str| SqlError::new(15151, 16, 1, format!(
            "Cannot find the {kind} '{name}', because it does not exist or you do not have permission."));
        let lookup = |sql: &str, params: &[&dyn rusqlite::ToSql]| conn.query_row(sql, params, |row| row.get::<_, i64>(0))
            .optional().map_err(|e| SqlError::internal(e.to_string()));
        match class {
            SecurableClass::Object | SecurableClass::Other => {
                let schema = obj.schema_name().unwrap_or("dbo");
                let id = if let Some(table) = find_table(conn, schema, name)? {
                    table.object_id
                } else if let Some(module) = find_module(conn, schema, name, None)? {
                    module.object_id
                } else {
                    return Err(missing("object"));
                };
                ("OBJECT_OR_COLUMN", id)
            }
            SecurableClass::Schema => ("SCHEMA", lookup(
                "SELECT schema_id FROM __sys_schemas WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name])?.ok_or_else(|| missing("schema"))?),
            SecurableClass::Database if name.same_name(db_name) => ("DATABASE", 0),
            SecurableClass::Database => return Err(missing("database")),
            SecurableClass::Type => ("TYPE", lookup(
                "SELECT t.id FROM (SELECT user_type_id AS id, schema_id, name FROM __sys_alias_types
                                   UNION ALL SELECT type_table_object_id, schema_id, name FROM __sys_table_types) t
                 JOIN __sys_schemas s ON s.schema_id = t.schema_id
                 WHERE t.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                   AND s.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS",
                params![name, obj.schema_name().unwrap_or("dbo")])?.ok_or_else(|| missing("type"))?),
            SecurableClass::User => ("DATABASE_PRINCIPAL",
                find_principal_id(conn, name, Some("S"))?.ok_or_else(|| missing("user"))?),
            SecurableClass::Role => ("DATABASE_PRINCIPAL",
                find_principal_id(conn, name, Some("R"))?.ok_or_else(|| missing("role"))?),
        }
    } else {
        ("DATABASE", 0)
    };
    let pid = find_principal_id(conn, principal, None)?
        .ok_or_else(|| SqlError::new(15151, 16, 1, format!(
            "Cannot find the user '{principal}', because it does not exist or you do not have permission.")))?;

    for perm in permissions {
        let perm_up = perm.to_ascii_uppercase();
        match kind {
            PermKind::Grant => {
                conn.execute(
                    "INSERT OR REPLACE INTO __sys_permissions (class_desc, major_id, grantee_principal_id, permission_name, state) VALUES (?1, ?2, ?3, ?4, 'G')",
                    params![class_desc, major_id, pid, perm_up],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
            PermKind::Deny => {
                conn.execute(
                    "INSERT OR REPLACE INTO __sys_permissions (class_desc, major_id, grantee_principal_id, permission_name, state) VALUES (?1, ?2, ?3, ?4, 'D')",
                    params![class_desc, major_id, pid, perm_up],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
            PermKind::Revoke => {
                conn.execute(
                    "DELETE FROM __sys_permissions WHERE class_desc = ?1 AND major_id = ?2 AND grantee_principal_id = ?3 AND permission_name = ?4 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![class_desc, major_id, pid, perm_up],
                )
                .map_err(|e| SqlError::internal(e.to_string()))?;
            }
        }
    }
    Ok(())
}

pub(crate) fn exec_create_security_policy(
    conn: &Connection,
    name: &ObjectName,
    predicate_func: &ObjectName,
    predicate_arg_col: &str,
    target: &ObjectName,
    enabled: bool,
) -> Result<(), SqlError> {
    let pol_schema = name.schema_name().unwrap_or("dbo");
    let pol_name = name.table_name();
    let sid = ensure_schema(conn, pol_schema)?;

    let tgt_schema = target.schema_name().unwrap_or("dbo");
    let tgt_name = target.table_name();
    let tgt_meta = find_table(conn, tgt_schema, tgt_name)?
        .ok_or_else(|| SqlError::invalid_object(&target.display()))?;

    let pred_display = if predicate_func.schema_name().is_some() {
        predicate_func.display()
    } else {
        format!("dbo.{}", predicate_func.table_name())
    };

    conn.execute(
        "INSERT OR REPLACE INTO __sys_security_policies (schema_id, name, predicate_func, predicate_arg_col, target_object_id, is_enabled) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            sid,
            pol_name,
            pred_display,
            predicate_arg_col,
            tgt_meta.object_id,
            if enabled { 1 } else { 0 },
        ],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub(crate) fn exec_drop_security_policy(
    conn: &Connection,
    name: &ObjectName,
    if_exists: bool,
) -> Result<(), SqlError> {
    let pol_schema = name.schema_name().unwrap_or("dbo");
    let pol_name = name.table_name();
    let n = conn
        .execute(
            r#"
            DELETE FROM __sys_security_policies
            WHERE schema_id = (SELECT schema_id FROM __sys_schemas WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1)
              AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
            "#,
            params![pol_schema, pol_name],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    if n == 0 && !if_exists {
        return Err(SqlError::invalid_object(&name.display()));
    }
    Ok(())
}

pub(crate) fn user_exists(conn: &Connection, name: &str) -> Result<bool, SqlError> {
    if name.eq_ignore_ascii_case("dbo") || name.eq_ignore_ascii_case("sa") {
        return Ok(true);
    }
    Ok(find_principal_id(conn, name, Some("S"))?.is_some())
}

fn collect_principal_and_roles(conn: &Connection, user: &str) -> Vec<(i64, String)> {
    let Some(uid) = find_principal_id(conn, user, None).ok().flatten() else {
        return Vec::new();
    };
    let mut out = vec![(uid, user.to_string()), (0, "public".to_string())];
    if let Ok(mut stmt) = conn.prepare(
        r#"
        SELECT r.principal_id, r.name
        FROM __sys_role_members rm
        JOIN __sys_principals r ON r.principal_id = rm.role_principal_id
        WHERE rm.member_principal_id = ?1
        "#,
    ) && let Ok(mut rows) = stmt.query(params![uid])
    {
        while let Ok(Some(r)) = rows.next() {
            if let (Ok(rid), Ok(rname)) = (r.get::<_, i64>(0), r.get::<_, String>(1)) {
                out.push((rid, rname));
            }
        }
    }
    out
}

pub(crate) fn has_unmask_permission(conn: &Connection, user: &str) -> bool {
    if user.eq_ignore_ascii_case("dbo") || user.eq_ignore_ascii_case("sa") {
        return true;
    }
    let principals = collect_principal_and_roles(conn, user);
    if principals.is_empty() {
        return false;
    }
    if principals
        .iter()
        .any(|(_, name)| name.eq_ignore_ascii_case("db_owner"))
    {
        return true;
    }
    let mut granted = false;
    for (pid, _) in &principals {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT state FROM __sys_permissions WHERE grantee_principal_id = ?1 AND permission_name = 'UNMASK' COLLATE SQL_Latin1_General_CP1_CI_AS",
        ) && let Ok(mut rows) = stmt.query(params![pid])
        {
            while let Ok(Some(r)) = rows.next() {
                if let Ok(st) = r.get::<_, String>(0) {
                    if st == "D" {
                        return false;
                    }
                    if st == "G" {
                        granted = true;
                    }
                }
            }
        }
    }
    granted
}

pub(crate) fn check_object_permission_with_chain(
    conn: &Connection,
    db_name: &str,
    user: &str,
    object_id: i64,
    perm: &str,
    ownership_chain_schema: Option<&str>,
) -> Result<(), SqlError> {
    if user.eq_ignore_ascii_case("dbo") || user.eq_ignore_ascii_case("sa") {
        return Ok(());
    }
    let (schema_name, obj_name): (String, String) = conn
        .query_row(
            r#"
            SELECT s.name, t.name FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE t.object_id = ?1
            UNION ALL
            SELECT s.name, m.name FROM __sys_modules m JOIN __sys_schemas s ON s.schema_id = m.schema_id WHERE m.object_id = ?1
            LIMIT 1
            "#,
            params![object_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or_else(|_| ("dbo".to_string(), object_id.to_string()));
    if ownership_chain_schema.is_some_and(|cs| cs.same_name(&schema_name)) {
        return Ok(());
    }
    let principals = collect_principal_and_roles(conn, user);
    if principals
        .iter()
        .any(|(_, name)| name.eq_ignore_ascii_case("db_owner"))
    {
        return Ok(());
    }

    let perm_up = perm.to_ascii_uppercase();
    let is_fixed_denied = principals.iter().any(|(_, role)| {
        (role.eq_ignore_ascii_case("db_denydatareader") && perm_up == "SELECT")
            || (role.eq_ignore_ascii_case("db_denydatawriter")
                && matches!(perm_up.as_str(), "INSERT" | "UPDATE" | "DELETE"))
    });
    if is_fixed_denied {
        return Err(SqlError::new(
            229,
            14,
            5,
            format!(
                "The {perm_up} permission was denied on the object '{obj_name}', database '{db_name}', schema '{schema_name}'."
            ),
        ));
    }

    let mut granted = false;
    for (pid, _) in &principals {
        let mut stmt = conn
            .prepare(
                "SELECT state FROM __sys_permissions WHERE grantee_principal_id = ?1
                   AND permission_name COLLATE SQL_Latin1_General_CP1_CI_AS IN (?3, 'CONTROL')
                   AND (class_desc = 'DATABASE' OR class_desc = 'OBJECT_OR_COLUMN' AND major_id = ?2
                     OR class_desc = 'SCHEMA' AND major_id =
                        (SELECT schema_id FROM __sys_schemas WHERE name = ?4 COLLATE SQL_Latin1_General_CP1_CI_AS))",
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let mut rows = stmt
            .query(params![pid, object_id, perm, schema_name])
            .map_err(|e| SqlError::internal(e.to_string()))?;
        while let Some(r) = rows.next().map_err(|e| SqlError::internal(e.to_string()))? {
            let st: String = r.get(0).map_err(|e| SqlError::internal(e.to_string()))?;
            if st == "D" {
                return Err(SqlError::new(
                    229,
                    14,
                    5,
                    format!(
                        "The {} permission was denied on the object '{obj_name}', database '{db_name}', schema '{schema_name}'.",
                        perm.to_ascii_uppercase()
                    ),
                ));
            }
            if st == "G" {
                granted = true;
            }
        }
    }

    if granted {
        return Ok(());
    }

    let is_fixed_covered = principals.iter().any(|(_, role)| {
        (role.eq_ignore_ascii_case("db_datareader") && perm_up == "SELECT")
            || (role.eq_ignore_ascii_case("db_datawriter")
                && matches!(perm_up.as_str(), "INSERT" | "UPDATE" | "DELETE"))
    });
    if is_fixed_covered {
        return Ok(());
    }

    Err(SqlError::new(
        229,
        14,
        5,
        format!(
            "The {perm_up} permission was denied on the object '{obj_name}', database '{db_name}', schema '{schema_name}'."
        ),
    ))
}

pub(crate) fn has_impersonate_permission(conn: &Connection, caller: &str, target: &str) -> bool {
    let principals = collect_principal_and_roles(conn, caller);
    if principals
        .iter()
        .any(|(_, r)| r.eq_ignore_ascii_case("db_owner"))
    {
        return true;
    }
    let target_pid: Option<i64> = conn
        .query_row(
            "SELECT principal_id FROM __sys_principals WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
            params![target],
            |r| r.get(0),
        )
        .ok();
    for (pid, _) in &principals {
        let granted: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM __sys_permissions WHERE grantee_principal_id = ?1 AND state = 'G' AND permission_name IN ('IMPERSONATE', 'CONTROL') AND (major_id = 0 OR major_id = ?2))",
                params![pid, target_pid.unwrap_or(-1)],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if granted {
            return true;
        }
    }
    false
}

pub(crate) fn check_ddl_permission(
    conn: &Connection,
    db_name: &str,
    user: &str,
    required_perm: Option<&str>,
) -> Result<(), SqlError> {
    if user.eq_ignore_ascii_case("dbo") || user.eq_ignore_ascii_case("sa") {
        return Ok(());
    }
    let principals = collect_principal_and_roles(conn, user);
    if principals.iter().any(|(_, role)| {
        role.eq_ignore_ascii_case("db_owner") || role.eq_ignore_ascii_case("db_ddladmin")
    }) {
        return Ok(());
    }
    let perm_needed = required_perm.unwrap_or("ALTER");
    for (pid, _) in &principals {
        let has_perm: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM __sys_permissions WHERE grantee_principal_id = ?1 AND state = 'G' AND major_id = 0 AND permission_name IN ('CONTROL', 'ALTER', ?2))",
                params![pid, perm_needed],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if has_perm {
            return Ok(());
        }
    }
    Err(SqlError::new(
        262,
        14,
        1,
        format!("{perm_needed} permission denied in database '{db_name}'."),
    ))
}

pub(crate) fn check_access_admin(
    conn: &Connection,
    user: &str,
    is_sysadmin: bool,
) -> Result<(), SqlError> {
    if is_sysadmin || user.eq_ignore_ascii_case("dbo") || user.eq_ignore_ascii_case("sa") {
        return Ok(());
    }
    let principals = collect_principal_and_roles(conn, user);
    if principals.iter().any(|(_, role)| {
        role.eq_ignore_ascii_case("db_owner")
            || role.eq_ignore_ascii_case("db_accessadmin")
            || role.eq_ignore_ascii_case("db_securityadmin")
    }) {
        return Ok(());
    }
    Err(SqlError::new(
        15247,
        16,
        1,
        "User does not have permission to perform this action.",
    ))
}

pub(crate) fn exec_create_application_role(
    conn: &Connection,
    name: &str,
    password: &str,
    default_schema: Option<&str>,
) -> Result<(), SqlError> {
    if find_principal_id(conn, name, None)?.is_some() {
        return Err(SqlError::new(
            15023,
            16,
            1,
            format!("User, group, or role '{name}' already exists in the current database."),
        ));
    }
    let ds = default_schema.unwrap_or("dbo");
    let pid = next_principal_id(conn)?;
    let now = Utc::now().naive_utc().format("%Y-%m-%d %H:%M:%S%.3f").to_string();
    let pw_hash = pockettsql_catalog::tde::sha256_hex(password.as_bytes());
    conn.execute(
        "INSERT INTO __sys_principals (principal_id, name, type, type_desc, default_schema_name, create_date, is_fixed_role) VALUES (?1, ?2, 'A', 'APPLICATION_ROLE', ?3, ?4, 0)",
        params![pid, name, ds, now],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "INSERT INTO __sys_app_roles (principal_id, name, password_hash, default_schema_name, create_date) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![pid, name, pw_hash, ds, now],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub(crate) fn exec_alter_application_role(
    conn: &Connection,
    name: &str,
    new_name: Option<&str>,
    password: Option<&str>,
    default_schema: Option<&str>,
) -> Result<(), SqlError> {
    let Some(pid) = find_principal_id(conn, name, Some("A"))? else {
        return Err(SqlError::new(
            15151,
            16,
            1,
            format!("Cannot alter the application role '{name}', because it does not exist or you do not have permission."),
        ));
    };
    if let Some(nn) = new_name {
        if let Some(other) = find_principal_id(conn, nn, None)?
            && other != pid
        {
            return Err(SqlError::new(
                15023,
                16,
                1,
                format!("User, group, or role '{nn}' already exists in the current database."),
            ));
        }
        conn.execute(
            "UPDATE __sys_principals SET name = ?1 WHERE principal_id = ?2",
            params![nn, pid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        conn.execute(
            "UPDATE __sys_app_roles SET name = ?1 WHERE principal_id = ?2",
            params![nn, pid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    if let Some(pw) = password {
        let pw_hash = pockettsql_catalog::tde::sha256_hex(pw.as_bytes());
        conn.execute(
            "UPDATE __sys_app_roles SET password_hash = ?1 WHERE principal_id = ?2",
            params![pw_hash, pid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    if let Some(ds) = default_schema {
        conn.execute(
            "UPDATE __sys_principals SET default_schema_name = ?1 WHERE principal_id = ?2",
            params![ds, pid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
        conn.execute(
            "UPDATE __sys_app_roles SET default_schema_name = ?1 WHERE principal_id = ?2",
            params![ds, pid],
        )
        .map_err(|e| SqlError::internal(e.to_string()))?;
    }
    Ok(())
}

pub(crate) fn exec_drop_application_role(
    conn: &Connection,
    name: &str,
    if_exists: bool,
) -> Result<(), SqlError> {
    let Some(pid) = find_principal_id(conn, name, Some("A"))? else {
        if if_exists {
            return Ok(());
        }
        return Err(SqlError::new(
            15151,
            16,
            1,
            format!("Cannot drop the application role '{name}', because it does not exist or you do not have permission."),
        ));
    };
    conn.execute(
        "DELETE FROM __sys_permissions WHERE grantee_principal_id = ?1",
        params![pid],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "DELETE FROM __sys_app_roles WHERE principal_id = ?1",
        params![pid],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    conn.execute(
        "DELETE FROM __sys_principals WHERE principal_id = ?1",
        params![pid],
    )
    .map_err(|e| SqlError::internal(e.to_string()))?;
    Ok(())
}

pub(crate) fn verify_application_role_password(
    conn: &Connection,
    name: &str,
    password: &str,
) -> Result<(), SqlError> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT password_hash FROM __sys_app_roles WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
            params![name],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| SqlError::internal(e.to_string()))?;
    let expected = pockettsql_catalog::tde::sha256_hex(password.as_bytes());
    match stored {
        Some(h) if h == expected => Ok(()),
        _ => Err(SqlError::new(
            15421,
            16,
            1,
            format!("Invalid parameter(s) or password passed for application role '{name}'."),
        )),
    }
}

pub(crate) fn check_security_admin(
    conn: &Connection,
    user: &str,
    is_sysadmin: bool,
) -> Result<(), SqlError> {
    if is_sysadmin || user.eq_ignore_ascii_case("dbo") || user.eq_ignore_ascii_case("sa") {
        return Ok(());
    }
    let principals = collect_principal_and_roles(conn, user);
    if principals.iter().any(|(_, role)| {
        role.eq_ignore_ascii_case("db_owner") || role.eq_ignore_ascii_case("db_securityadmin")
    }) {
        return Ok(());
    }
    Err(SqlError::new(
        15247,
        16,
        1,
        "User does not have permission to perform this action.",
    ))
}
