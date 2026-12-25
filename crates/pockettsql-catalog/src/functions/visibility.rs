//! SQL Server 2022 metadata visibility checks for catalog views, metadata
//! functions (`OBJECT_ID`, `OBJECT_NAME`, `OBJECT_DEFINITION`, `TYPE_ID`, ...),
//! and system procedures (`sp_help`, `sp_helptext`, `sp_tables`, `sp_columns`, `sp_rename`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use parking_lot::RwLock;
use rusqlite::{Connection, OptionalExtension, params};
use rusqlite::types::ValueRef;

use super::{SessionRuntimeInfo, reg_volatile};

/// Fast path: `dbo` and `sa` see every catalog row unconditionally.
#[inline]
fn is_privileged_name(user: &str) -> bool {
    user.eq_ignore_ascii_case("dbo") || user.eq_ignore_ascii_case("sa")
}

/// All database principals active for `user`: the user itself, `public` (0),
/// and every role transitively containing it.
struct PrincipalSet {
    ids: HashSet<i64>,
    is_db_owner: bool,
    is_ddladmin: bool,
    is_datareader: bool,
    is_datawriter: bool,
    is_secadmin: bool,
}

fn collect_principals(conn: &Connection, user: &str) -> PrincipalSet {
    let mut ids = HashSet::new();
    let mut queue = VecDeque::new();
    let mut is_db_owner = false;
    let mut is_ddladmin = false;
    let mut is_datareader = false;
    let mut is_datawriter = false;
    let mut is_secadmin = false;

    // `public` (principal_id 0) applies to every database user.
    ids.insert(0);

    if let Ok(Some(pid)) = conn
        .query_row(
            "SELECT principal_id FROM main.__sys_principals WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
            [user],
            |r| r.get::<_, i64>(0),
        )
        .optional()
    {
        ids.insert(pid);
        queue.push_back(pid);
    }

    while let Some(member_id) = queue.pop_front() {
        let Ok(mut stmt) = conn.prepare_cached(
            "SELECT m.role_principal_id, p.name
             FROM main.__sys_role_members m
             JOIN main.__sys_principals p ON p.principal_id = m.role_principal_id
             WHERE m.member_principal_id = ?1",
        ) else {
            continue;
        };
        let Ok(rows) = stmt.query_map([member_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) else {
            continue;
        };
        for row in rows.flatten() {
            let (role_id, role_name) = row;
            if role_name.eq_ignore_ascii_case("db_owner") {
                is_db_owner = true;
            } else if role_name.eq_ignore_ascii_case("db_ddladmin") {
                is_ddladmin = true;
            } else if role_name.eq_ignore_ascii_case("db_datareader") {
                is_datareader = true;
            } else if role_name.eq_ignore_ascii_case("db_datawriter") {
                is_datawriter = true;
            } else if role_name.eq_ignore_ascii_case("db_securityadmin")
                || role_name.eq_ignore_ascii_case("db_accessadmin")
            {
                is_secadmin = true;
            }
            if ids.insert(role_id) {
                queue.push_back(role_id);
            }
        }
    }

    PrincipalSet {
        ids,
        is_db_owner,
        is_ddladmin,
        is_datareader,
        is_datawriter,
        is_secadmin,
    }
}

fn schema_owner(conn: &Connection, schema_id: i64) -> Option<i64> {
    conn.query_row(
        "SELECT COALESCE(principal_id, CASE WHEN schema_id IN (3, 4) THEN schema_id ELSE 1 END)
         FROM main.__sys_schemas WHERE schema_id = ?1",
        [schema_id],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
}

/// Resolve `(schema_id, object_type, parent_object_id)` for a catalog `object_id`.
fn lookup_object_info(conn: &Connection, object_id: i64) -> Option<(i64, String, i64)> {
    // Synthetic default constraint IDs: 1_000_000_000 + table_oid * 1000 + col_id
    if object_id >= 1_000_000_000 {
        let parent_id = (object_id - 1_000_000_000) / 1000;
        if let Ok(Some(schema_id)) = conn
            .query_row("SELECT schema_id FROM main.__sys_tables WHERE object_id = ?1", [parent_id], |r| r.get::<_, i64>(0))
            .optional()
        {
            return Some((schema_id, "D".into(), parent_id));
        }
    }
    // Synthetic PK/UQ constraint IDs: 500_000_000 + table_oid * 100 + index_id
    if (500_000_000..1_000_000_000).contains(&object_id) {
        let parent_id = (object_id - 500_000_000) / 100;
        if let Ok(Some(schema_id)) = conn
            .query_row("SELECT schema_id FROM main.__sys_tables WHERE object_id = ?1", [parent_id], |r| r.get::<_, i64>(0))
            .optional()
        {
            return Some((schema_id, "PK".into(), parent_id));
        }
    }
    // Base tables
    if let Ok(Some(schema_id)) = conn
        .query_row("SELECT schema_id FROM main.__sys_tables WHERE object_id = ?1", [object_id], |r| r.get::<_, i64>(0))
        .optional()
    {
        return Some((schema_id, "U".into(), 0));
    }
    // Modules (views, procedures, functions, triggers)
    if let Ok(Some((schema_id, obj_type, parent_id))) = conn
        .query_row(
            "SELECT m.schema_id, m.object_type, COALESCE(tr.parent_object_id, 0)
             FROM main.__sys_modules m
             LEFT JOIN main.__sys_triggers tr ON tr.object_id = m.object_id
             WHERE m.object_id = ?1",
            [object_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)),
        )
        .optional()
    {
        return Some((schema_id, obj_type.trim().to_ascii_uppercase(), parent_id));
    }
    // Foreign keys
    if let Ok(Some((schema_id, parent_id))) = conn
        .query_row(
            "SELECT t.schema_id, f.parent_object_id FROM main.__sys_fks f
             JOIN main.__sys_tables t ON t.object_id = f.parent_object_id
             WHERE f.object_id = ?1",
            [object_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()
    {
        return Some((schema_id, "F".into(), parent_id));
    }
    // Check constraints
    if let Ok(Some((schema_id, parent_id))) = conn
        .query_row(
            "SELECT t.schema_id, c.parent_object_id FROM main.__sys_check_constraints c
             JOIN main.__sys_tables t ON t.object_id = c.parent_object_id
             WHERE c.object_id = ?1",
            [object_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()
    {
        return Some((schema_id, "C".into(), parent_id));
    }
    // Sequences
    if let Ok(Some(schema_id)) = conn
        .query_row("SELECT schema_id FROM main.__sys_sequences WHERE object_id = ?1", [object_id], |r| r.get::<_, i64>(0))
        .optional()
    {
        return Some((schema_id, "SO".into(), 0));
    }
    // Synonyms
    if let Ok(Some(schema_id)) = conn
        .query_row("SELECT schema_id FROM main.__sys_synonyms WHERE object_id = ?1", [object_id], |r| r.get::<_, i64>(0))
        .optional()
    {
        return Some((schema_id, "SN".into(), 0));
    }
    // Service queues
    if let Ok(Some(schema_id)) = conn
        .query_row("SELECT schema_id FROM main.__sys_service_queues WHERE object_id = ?1", [object_id], |r| r.get::<_, i64>(0))
        .optional()
    {
        return Some((schema_id, "SQ".into(), 0));
    }
    // Table types
    if let Ok(Some(schema_id)) = conn
        .query_row(
            "SELECT schema_id FROM main.__sys_table_types WHERE type_table_object_id = ?1",
            [object_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()
    {
        return Some((schema_id, "TT".into(), 0));
    }
    None
}

/// Whether permission `perm` (uppercase) applies to objects of `obj_type` (uppercase trimmed).
fn perm_applies_to_object(perm: &str, obj_type: &str) -> bool {
    match perm {
        "VIEW DEFINITION" | "CONTROL" | "ALTER" | "TAKE OWNERSHIP" => true,
        "SELECT" | "INSERT" | "DELETE" => matches!(obj_type, "U" | "V" | "IF" | "TF" | "SN"),
        "UPDATE" => matches!(obj_type, "U" | "V" | "IF" | "TF" | "SN" | "SO"),
        "REFERENCES" => matches!(obj_type, "U" | "V" | "FN" | "IF" | "TF" | "SN" | "TT"),
        "EXECUTE" => matches!(obj_type, "P" | "FN" | "SN" | "TT"),
        "RECEIVE" => obj_type == "SQ",
        _ => false,
    }
}

/// Whether `user` can see the metadata row for `object_id`.
pub fn can_see_object(conn: &Connection, user: &str, object_id: i64) -> bool {
    if object_id < 0 || is_privileged_name(user) {
        return true;
    }
    // Internal SQL Server in-database system tables (`|d|` in system_objects.txt, positive IDs >= 2_139_999_000).
    if object_id >= 2_139_999_000 {
        let p = collect_principals(conn, user);
        return p.is_db_owner || p.is_ddladmin || has_db_perm(conn, &p, &["VIEW DEFINITION", "CONTROL", "ALTER"]);
    }
    let Some((schema_id, obj_type, parent_id)) = lookup_object_info(conn, object_id) else {
        // Unknown / system object not in user catalog tables
        return true;
    };
    if parent_id > 0 {
        return can_see_object(conn, user, parent_id);
    }
    if obj_type == "TT" {
        return can_see_type(conn, user, object_id, schema_id, true);
    }
    let p = collect_principals(conn, user);
    if p.is_db_owner || p.is_ddladmin {
        return true;
    }
    if schema_owner(conn, schema_id).is_some_and(|owner| p.ids.contains(&owner)) {
        return true;
    }

    // Track (granted, denied) per applicable permission name.
    let mut perms: HashMap<String, (bool, bool)> = HashMap::new();
    if p.is_datareader && perm_applies_to_object("SELECT", &obj_type) {
        perms.entry("SELECT".into()).or_default().0 = true;
    }
    if p.is_datawriter {
        for perm in ["INSERT", "UPDATE", "DELETE"] {
            if perm_applies_to_object(perm, &obj_type) {
                perms.entry(perm.into()).or_default().0 = true;
            }
        }
    }

    if let Ok(mut stmt) = conn.prepare_cached(
        "SELECT grantee_principal_id, permission_name, state
         FROM main.__sys_permissions
         WHERE (class_desc = 'DATABASE'
            OR (class_desc = 'SCHEMA' AND major_id = ?1)
            OR (class_desc = 'OBJECT_OR_COLUMN' AND major_id = ?2))",
    ) && let Ok(rows) = stmt.query_map(params![schema_id, object_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    }) {
        for (grantee, perm_name, state) in rows.flatten() {
            if !p.ids.contains(&grantee) {
                continue;
            }
            let perm_up = perm_name.trim().to_ascii_uppercase();
            if !perm_applies_to_object(&perm_up, &obj_type) {
                continue;
            }
            let entry = perms.entry(perm_up).or_default();
            if state == "G" || state == "W" {
                entry.0 = true;
            } else if state == "D" {
                entry.1 = true;
            }
        }
    }

    // Column-level GRANTs make the parent object visible unless object-level DENY overrides it.
    if let Ok(mut stmt) = conn.prepare_cached(
        "SELECT grantee_principal_id, permission_name, state
         FROM main.__sys_column_permissions
         WHERE major_id = ?1",
    ) && let Ok(rows) = stmt.query_map([object_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    }) {
        for (grantee, perm_name, state) in rows.flatten() {
            if !p.ids.contains(&grantee) {
                continue;
            }
            if state == "G" || state == "W" {
                let perm_up = perm_name.trim().to_ascii_uppercase();
                let entry = perms.entry(perm_up).or_default();
                entry.0 = true;
            }
        }
    }

    perms.values().any(|&(granted, denied)| granted && !denied)
}

fn has_db_perm(conn: &Connection, p: &PrincipalSet, wanted: &[&str]) -> bool {
    let mut perms: HashMap<String, (bool, bool)> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare_cached(
        "SELECT grantee_principal_id, permission_name, state
         FROM main.__sys_permissions WHERE class_desc = 'DATABASE'",
    ) && let Ok(rows) = stmt.query_map([], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    }) {
        for (grantee, perm_name, state) in rows.flatten() {
            if !p.ids.contains(&grantee) {
                continue;
            }
            let perm_up = perm_name.trim().to_ascii_uppercase();
            if !wanted.contains(&perm_up.as_str()) {
                continue;
            }
            let entry = perms.entry(perm_up).or_default();
            if state == "G" || state == "W" {
                entry.0 = true;
            } else if state == "D" {
                entry.1 = true;
            }
        }
    }
    perms.values().any(|&(granted, denied)| granted && !denied)
}

/// Whether `user` can read definition text (`sys.sql_modules.definition`,
/// `OBJECT_DEFINITION`, `sp_helptext`, default/check constraint definitions).
pub fn can_see_definition(conn: &Connection, user: &str, object_id: i64) -> bool {
    if object_id < 0 || is_privileged_name(user) {
        return true;
    }
    let Some((schema_id, _, parent_id)) = lookup_object_info(conn, object_id) else {
        return true;
    };
    let target_id = if parent_id > 0 { parent_id } else { object_id };
    let p = collect_principals(conn, user);
    if p.is_db_owner || p.is_ddladmin {
        return true;
    }
    if schema_owner(conn, schema_id).is_some_and(|owner| p.ids.contains(&owner)) {
        return true;
    }
    const DEF_PERMS: &[&str] = &["VIEW DEFINITION", "CONTROL", "ALTER", "TAKE OWNERSHIP"];
    let mut perms: HashMap<String, (bool, bool)> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare_cached(
        "SELECT grantee_principal_id, permission_name, state
         FROM main.__sys_permissions
         WHERE (class_desc = 'DATABASE'
            OR (class_desc = 'SCHEMA' AND major_id = ?1)
            OR (class_desc = 'OBJECT_OR_COLUMN' AND major_id = ?2))",
    ) && let Ok(rows) = stmt.query_map(params![schema_id, target_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    }) {
        for (grantee, perm_name, state) in rows.flatten() {
            if !p.ids.contains(&grantee) {
                continue;
            }
            let perm_up = perm_name.trim().to_ascii_uppercase();
            if !DEF_PERMS.contains(&perm_up.as_str()) {
                continue;
            }
            let entry = perms.entry(perm_up).or_default();
            if state == "G" || state == "W" {
                entry.0 = true;
            } else if state == "D" {
                entry.1 = true;
            }
        }
    }
    perms.values().any(|&(granted, denied)| granted && !denied)
}

/// Whether `user` can see a type row in `sys.types` or `TYPE_ID()`.
pub fn can_see_type(
    conn: &Connection,
    user: &str,
    user_type_id: i64,
    schema_id: i64,
    is_user_defined: bool,
) -> bool {
    if !is_user_defined || is_privileged_name(user) {
        return true;
    }
    let p = collect_principals(conn, user);
    if p.is_db_owner || p.is_ddladmin {
        return true;
    }
    if schema_owner(conn, schema_id).is_some_and(|owner| p.ids.contains(&owner)) {
        return true;
    }
    const TYPE_PERMS: &[&str] = &[
        "VIEW DEFINITION",
        "CONTROL",
        "ALTER",
        "TAKE OWNERSHIP",
        "EXECUTE",
        "REFERENCES",
    ];
    let mut perms: HashMap<String, (bool, bool)> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare_cached(
        "SELECT grantee_principal_id, permission_name, state
         FROM main.__sys_permissions
         WHERE (class_desc = 'DATABASE'
            OR (class_desc = 'SCHEMA' AND major_id = ?1)
            OR (class_desc = 'TYPE' AND major_id = ?2))",
    ) && let Ok(rows) = stmt.query_map(params![schema_id, user_type_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    }) {
        for (grantee, perm_name, state) in rows.flatten() {
            if !p.ids.contains(&grantee) {
                continue;
            }
            let perm_up = perm_name.trim().to_ascii_uppercase();
            if !TYPE_PERMS.contains(&perm_up.as_str()) {
                continue;
            }
            let entry = perms.entry(perm_up).or_default();
            if state == "G" || state == "W" {
                entry.0 = true;
            } else if state == "D" {
                entry.1 = true;
            }
        }
    }
    perms.values().any(|&(granted, denied)| granted && !denied)
}

/// Whether `user` can see `principal_id` in `sys.database_principals`.
pub fn can_see_principal(conn: &Connection, user: &str, principal_id: i64) -> bool {
    if principal_id <= 4 || principal_id >= 16384 || is_privileged_name(user) {
        return true;
    }
    let p = collect_principals(conn, user);
    if p.is_db_owner || p.is_secadmin || p.ids.contains(&principal_id) {
        return true;
    }
    const PRIN_PERMS: &[&str] = &["VIEW DEFINITION", "CONTROL", "ALTER", "IMPERSONATE", "TAKE OWNERSHIP"];
    let mut perms: HashMap<String, (bool, bool)> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare_cached(
        "SELECT grantee_principal_id, permission_name, state
         FROM main.__sys_permissions
         WHERE (class_desc = 'DATABASE'
            OR (class_desc = 'DATABASE_PRINCIPAL' AND major_id = ?1))",
    ) && let Ok(rows) = stmt.query_map([principal_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
    }) {
        for (grantee, perm_name, state) in rows.flatten() {
            if !p.ids.contains(&grantee) {
                continue;
            }
            let perm_up = perm_name.trim().to_ascii_uppercase();
            if !PRIN_PERMS.contains(&perm_up.as_str()) {
                continue;
            }
            let entry = perms.entry(perm_up).or_default();
            if state == "G" || state == "W" {
                entry.0 = true;
            } else if state == "D" {
                entry.1 = true;
            }
        }
    }
    perms.values().any(|&(granted, denied)| granted && !denied)
}

pub(super) fn register_visibility_udfs(
    conn: &Connection,
    runtime: Arc<RwLock<SessionRuntimeInfo>>,
) -> rusqlite::Result<()> {
    let rt_obj = Arc::clone(&runtime);
    reg_volatile(conn, "tsql_can_see_object", 1, move |ctx| {
        let ValueRef::Integer(oid) = ctx.get_raw(0) else {
            return Ok(0i64);
        };
        let user = rt_obj.read().current_user_name.clone();
        if oid < 0 || is_privileged_name(&user) {
            return Ok(1i64);
        }
        // SAFETY: `ConnectionRef` stays strictly on this synchronous SQLite callback thread.
        let conn_ref = unsafe { ctx.get_connection()? };
        Ok(i64::from(can_see_object(&conn_ref, &user, oid)))
    })?;

    let rt_def = Arc::clone(&runtime);
    reg_volatile(conn, "tsql_can_see_def", 1, move |ctx| {
        let ValueRef::Integer(oid) = ctx.get_raw(0) else {
            return Ok(0i64);
        };
        let user = rt_def.read().current_user_name.clone();
        if oid < 0 || is_privileged_name(&user) {
            return Ok(1i64);
        }
        // SAFETY: `ConnectionRef` stays strictly on this synchronous SQLite callback thread.
        let conn_ref = unsafe { ctx.get_connection()? };
        Ok(i64::from(can_see_definition(&conn_ref, &user, oid)))
    })?;

    let rt_type = Arc::clone(&runtime);
    reg_volatile(conn, "tsql_can_see_type", 3, move |ctx| {
        let ValueRef::Integer(tid) = ctx.get_raw(0) else {
            return Ok(0i64);
        };
        let ValueRef::Integer(sid) = ctx.get_raw(1) else {
            return Ok(0i64);
        };
        let is_ud = matches!(ctx.get_raw(2), ValueRef::Integer(n) if n != 0);
        if !is_ud {
            return Ok(1i64);
        }
        let user = rt_type.read().current_user_name.clone();
        if is_privileged_name(&user) {
            return Ok(1i64);
        }
        // SAFETY: `ConnectionRef` stays strictly on this synchronous SQLite callback thread.
        let conn_ref = unsafe { ctx.get_connection()? };
        Ok(i64::from(can_see_type(&conn_ref, &user, tid, sid, is_ud)))
    })?;

    let rt_prin = Arc::clone(&runtime);
    reg_volatile(conn, "tsql_can_see_principal", 1, move |ctx| {
        let ValueRef::Integer(pid) = ctx.get_raw(0) else {
            return Ok(0i64);
        };
        if pid <= 4 || pid >= 16384 {
            return Ok(1i64);
        }
        let user = rt_prin.read().current_user_name.clone();
        if is_privileged_name(&user) {
            return Ok(1i64);
        }
        // SAFETY: `ConnectionRef` stays strictly on this synchronous SQLite callback thread.
        let conn_ref = unsafe { ctx.get_connection()? };
        Ok(i64::from(can_see_principal(&conn_ref, &user, pid)))
    })?;

    Ok(())
}
