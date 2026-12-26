use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use pockettsql_types::{SqlError, sqlite_ident};
use rusqlite::Connection;

const RAW_VIEWS_SQL: &str = include_str!("views.sql");

/// Views referenced directly by internal `pockettsql-engine` SQL queries (and
/// their transitive view dependencies) that remain persisted in `main.sqlite_schema`.
/// All other ~184 catalog views (~84% of `views.sql`, ~800+ KiB of SQLite schema
/// memory per connection) are materialized on demand as `TEMP VIEW`s or expanded
/// inline for cross-database / `query_only = ON` queries.
const CORE_PERSISTENT_VIEWS: &[&str] = &[
    "__view_sys_schemas",
    "__view_sys_objects",
    "__view_sys_types",
    "__view_sys_columns",
    "__view_sys_indexes",
    "__view_sys_index_columns",
    "__view_sys_default_constraints",
    "__view_sys_triggers",
    "__view_sys_parameters",
    "__view_sys_filegroups",
    "__view_sys_dm_exec_sessions",
    "__view_sys_syslanguages",
    "__pql_property_targets",
];

#[inline]
pub fn is_core_persistent_view(name: &str) -> bool {
    CORE_PERSISTENT_VIEWS.contains(&name)
}

struct CatalogViewDef {
    name: &'static str,
    body_sql: &'static str,
    deps: Vec<&'static str>,
}

struct CatalogViewRegistry {
    views: Vec<CatalogViewDef>,
    by_name: HashMap<&'static str, usize>,
}

static VIEW_REGISTRY: LazyLock<CatalogViewRegistry> = LazyLock::new(parse_views_sql);

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn split_sql_statements(sql: &'static str) -> Vec<&'static str> {
    let bytes = sql.as_bytes();
    let mut out = Vec::with_capacity(400);
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            i += 1;
        } else if b == b'"' {
            in_double = true;
            i += 1;
        } else if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b';' {
            let stmt = sql[start..i].trim();
            if !stmt.is_empty() {
                out.push(stmt);
            }
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    let tail = sql[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn scan_view_deps(self_name: &str, body: &'static str) -> Vec<&'static str> {
    let bytes = body.as_bytes();
    let mut deps = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'_' && (i == 0 || !is_ident_char(bytes[i - 1])) {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let tok = &body[start..i];
            if tok != self_name
                && (tok.starts_with("__view_") || tok == "__pql_property_targets")
                && !deps.contains(&tok)
            {
                deps.push(tok);
            }
            continue;
        }
        i += 1;
    }
    deps
}

fn parse_views_sql() -> CatalogViewRegistry {
    let mut views = Vec::with_capacity(200);
    let mut by_name = HashMap::with_capacity(200);
    for stmt in split_sql_statements(RAW_VIEWS_SQL) {
        let Some(rest) = stmt.strip_prefix("CREATE VIEW ") else {
            continue;
        };
        let rest = rest.trim_start();
        let name_end = rest
            .bytes()
            .position(|b| !is_ident_char(b))
            .unwrap_or(rest.len());
        let name = &rest[..name_end];
        let after_name = rest[name_end..].trim_start();
        let Some(body_raw) = after_name
            .strip_prefix("AS")
            .or_else(|| after_name.strip_prefix("as"))
        else {
            continue;
        };
        let body_sql = body_raw.trim();
        let deps = scan_view_deps(name, body_sql);
        let idx = views.len();
        views.push(CatalogViewDef {
            name,
            body_sql,
            deps,
        });
        by_name.insert(name, idx);
    }
    CatalogViewRegistry { views, by_name }
}

/// Create only the minimal core persistent views in `main.sqlite_schema`.
/// When `drop_legacy` is true (upgrading a pre-v3 database), drops any legacy
/// non-core `__view_*` entries from `main.sqlite_schema` so reopened databases
/// also reclaim the ~800+ KiB per-connection schema memory.
pub(super) fn create_core_catalog_views(
    conn: &Connection,
    drop_legacy: bool,
) -> Result<(), SqlError> {
    if drop_legacy {
        let legacy: Vec<String> = conn
            .prepare(
                "SELECT name FROM main.sqlite_schema WHERE type = 'view' AND name LIKE '\\_\\_view\\_%' ESCAPE '\\'",
            )
            .and_then(|mut stmt| {
                stmt.query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|e| SqlError::internal(format!("Failed to inspect legacy catalog views: {e}")))?;
        for name in legacy {
            if !is_core_persistent_view(&name) {
                conn.execute_batch(&format!("DROP VIEW IF EXISTS main.{};", sqlite_ident(&name)))
                    .map_err(|e| {
                        SqlError::internal(format!("Failed to drop legacy view '{name}': {e}"))
                    })?;
            }
        }
    }

    let reg = &*VIEW_REGISTRY;
    let mut batch = String::with_capacity(32 * 1024);
    for &name in CORE_PERSISTENT_VIEWS {
        if let Some(&idx) = reg.by_name.get(name) {
            let def = &reg.views[idx];
            batch.push_str("DROP VIEW IF EXISTS ");
            batch.push_str(def.name);
            batch.push_str(";\nCREATE VIEW ");
            batch.push_str(def.name);
            batch.push_str(" AS\n");
            batch.push_str(def.body_sql);
            batch.push_str(";\n");
        }
    }
    conn.execute_batch(&batch)
        .map_err(|e| SqlError::internal(format!("Failed to initialize core catalog views: {e}")))
}

fn collect_postorder<'a>(
    reg: &'a CatalogViewRegistry,
    name: &'static str,
    visited: &mut HashSet<&'static str>,
    order: &mut Vec<&'a CatalogViewDef>,
) {
    if is_core_persistent_view(name) || !visited.insert(name) {
        return;
    }
    let Some(&idx) = reg.by_name.get(name) else {
        return;
    };
    let def = &reg.views[idx];
    for &dep in &def.deps {
        collect_postorder(reg, dep, visited, order);
    }
    order.push(def);
}

/// Materialize `view_name` and any transitive non-core dependencies as
/// `CREATE TEMP VIEW IF NOT EXISTS` on `conn`.
pub fn ensure_catalog_view(conn: &Connection, view_name: &str) -> Result<(), SqlError> {
    if is_core_persistent_view(view_name) {
        return Ok(());
    }
    let reg = &*VIEW_REGISTRY;
    let Some(&idx) = reg.by_name.get(view_name) else {
        return Ok(());
    };
    let root = reg.views[idx].name;
    let mut visited = HashSet::with_capacity(4);
    let mut order = Vec::with_capacity(4);
    collect_postorder(reg, root, &mut visited, &mut order);
    if order.is_empty() {
        return Ok(());
    }
    let mut sql = String::new();
    for def in order {
        sql.push_str("CREATE TEMP VIEW IF NOT EXISTS ");
        sql.push_str(def.name);
        sql.push_str(" AS\n");
        sql.push_str(def.body_sql);
        sql.push_str(";\n");
    }
    conn.execute_batch(&sql)
        .map_err(|e| SqlError::internal(format!("Failed to materialize catalog view '{view_name}': {e}")))
}

/// Materialize all non-core catalog views as `CREATE TEMP VIEW IF NOT EXISTS` on `conn`.
pub fn ensure_catalog_views(conn: &Connection) -> Result<(), SqlError> {
    let reg = &*VIEW_REGISTRY;
    let mut visited = HashSet::with_capacity(reg.views.len());
    let mut order = Vec::with_capacity(reg.views.len());
    for def in &reg.views {
        collect_postorder(reg, def.name, &mut visited, &mut order);
    }
    if order.is_empty() {
        return Ok(());
    }
    let mut sql = String::with_capacity(160 * 1024);
    for def in order {
        sql.push_str("CREATE TEMP VIEW IF NOT EXISTS ");
        sql.push_str(def.name);
        sql.push_str(" AS\n");
        sql.push_str(def.body_sql);
        sql.push_str(";\n");
    }
    conn.execute_batch(&sql)
        .map_err(|e| SqlError::internal(format!("Failed to materialize catalog views: {e}")))
}

fn expand_view_body(
    reg: &CatalogViewRegistry,
    def: &CatalogViewDef,
    db_prefix: Option<&str>,
    depth: u8,
    out: &mut String,
) {
    if depth > 8 {
        out.push_str(def.body_sql);
        return;
    }
    let body = def.body_sql;
    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut chunk_start = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\'' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if bytes.get(i + 1) == Some(&b'"') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if is_ident_char(b) && (i == 0 || !is_ident_char(bytes[i - 1])) {
            let tok_start = i;
            let preceded_by_dot = tok_start > 0 && bytes[tok_start - 1] == b'.';
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let tok = &body[tok_start..i];
            if !preceded_by_dot {
                if tok != def.name
                    && (tok.starts_with("__view_") || tok == "__pql_property_targets")
                    && let Some(&sub_idx) = reg.by_name.get(tok)
                {
                    out.push_str(&body[chunk_start..tok_start]);
                    out.push('(');
                    expand_view_body(reg, &reg.views[sub_idx], db_prefix, depth + 1, out);
                    out.push(')');
                    chunk_start = i;
                    continue;
                }
                if let Some(prefix) = db_prefix
                    && (tok.starts_with("__sys_") || tok == "sqlite_sequence")
                {
                    out.push_str(&body[chunk_start..tok_start]);
                    out.push_str(prefix);
                    out.push('.');
                    out.push_str(tok);
                    chunk_start = i;
                    continue;
                }
            }
            continue;
        }
        i += 1;
    }
    out.push_str(&body[chunk_start..]);
}

/// Expand `view_name` into a self-contained parenthesized subquery `(SELECT ...)`,
/// optionally qualifying all `__sys_*` and `sqlite_sequence` references with `db_alias`.
/// Works on any attached database and under `PRAGMA query_only = ON`.
pub fn inline_catalog_view_sql(view_name: &str, db_alias: Option<&str>) -> Option<String> {
    let reg = &*VIEW_REGISTRY;
    let &idx = reg.by_name.get(view_name)?;
    let def = &reg.views[idx];
    let prefix = db_alias
        .filter(|a| !a.is_empty() && !a.eq_ignore_ascii_case("main"))
        .map(sqlite_ident);
    let mut out = String::with_capacity(def.body_sql.len() + 64);
    out.push('(');
    expand_view_body(reg, def, prefix.as_deref(), 0, &mut out);
    out.push(')');
    Some(out)
}

/// Return a SQLite table-source expression for `view_name` on `conn`:
/// - For attached databases (`db_alias != None && != "main"`), expands the view inline
///   with `{alias}.` table qualification so no views are required in the attached schema.
/// - For `main`, returns the quoted view identifier after ensuring the view exists as a
///   core persistent view or on-demand `TEMP VIEW` (falling back to inline expansion on
///   `PRAGMA query_only = ON` connections).
pub fn catalog_view_sql_for_conn(
    conn: &Connection,
    view_name: &str,
    db_alias: Option<&str>,
) -> Result<String, SqlError> {
    if let Some(alias) = db_alias
        && !alias.is_empty()
        && !alias.eq_ignore_ascii_case("main")
    {
        if is_core_persistent_view(view_name) {
            return Ok(format!("{}.{}", sqlite_ident(alias), sqlite_ident(view_name)));
        }
        if let Some(inlined) = inline_catalog_view_sql(view_name, Some(alias)) {
            return Ok(inlined);
        }
        return Ok(format!("{}.{}", sqlite_ident(alias), sqlite_ident(view_name)));
    }
    if is_core_persistent_view(view_name) {
        return Ok(sqlite_ident(view_name));
    }
    match ensure_catalog_view(conn, view_name) {
        Ok(()) => Ok(sqlite_ident(view_name)),
        Err(err) => {
            if let Some(inlined) = inline_catalog_view_sql(view_name, None) {
                Ok(inlined)
            } else {
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_parses_all_views_and_inlines_cleanly() {
        let reg = &*VIEW_REGISTRY;
        assert!(reg.views.len() >= 190, "parsed {} views", reg.views.len());
        for &core in CORE_PERSISTENT_VIEWS {
            assert!(reg.by_name.contains_key(core), "missing core view {core}");
        }
        let inlined = inline_catalog_view_sql("__view_sys_tables", Some("otherdb")).unwrap();
        assert!(inlined.contains("\"otherdb\".__sys_tables"));
        assert!(!inlined.contains("__view_"));
    }
}
