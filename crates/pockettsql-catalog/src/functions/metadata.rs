//! SQLite metadata helper UDFs for `OBJECTPROPERTY(EX)` and
//! `IDENT_SEED`/`IDENT_INCR`/`IDENT_CURRENT` over views.

use std::collections::HashSet;

use pockettsql_parser::definition::{called_functions, calls_nondeterministic, has_option};
use pockettsql_parser::{Expr, SelectItem, SetExpr, Stmt, TableFactor, TableRef};
use pockettsql_types::collation::Name;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OptionalExtension, params};

use super::reg_volatile;

/// Recursively determine whether a module definition (`WITH SCHEMABINDING`) is deterministic.
fn is_deterministic_def(conn: &Connection, def: &str, visited: &mut HashSet<String>) -> bool {
    if !has_option(def, "SCHEMABINDING") || calls_nondeterministic(def) {
        return false;
    }
    for (schema, name) in called_functions(def) {
        let key = format!("{}.{}", schema.name_key(), name.name_key());
        if !visited.insert(key) {
            continue;
        }
        let sub_def: Option<String> = conn
            .query_row(
                "SELECT m.definition
                 FROM main.__sys_modules m
                 JOIN main.__sys_schemas s ON s.schema_id = m.schema_id
                 WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                   AND m.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                 LIMIT 1",
                params![schema, name],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        if let Some(sub) = sub_def
            && !is_deterministic_def(conn, &sub, visited)
        {
            return false;
        }
    }
    true
}

/// Resolve a synonym `object_id` (1 hop, no chaining) to its target's 2-char padded `type`.
fn synonym_base_type(conn: &Connection, object_id: i64) -> Option<String> {
    let base_name: String = conn
        .query_row(
            "SELECT base_object_name FROM main.__sys_synonyms WHERE object_id = ?1 LIMIT 1",
            [object_id],
            |r| r.get(0),
        )
        .optional()
        .ok()??;
    let parsed = pockettsql_parser::parse_object_name(&base_name).ok()?;
    let schema = parsed.schema_name().unwrap_or("dbo");
    let target = parsed.table_name();
    let all_objects = {
        static SQL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        SQL.get_or_init(|| {
            crate::schema::inline_catalog_view_sql("__view_sys_all_objects", None)
                .unwrap_or_else(|| "main.__view_sys_all_objects".to_string())
        })
    };
    let ty: Option<String> = conn
        .query_row(
            &format!(
                "SELECT RTRIM(o.type)
                 FROM {all_objects} o
                 JOIN main.__sys_schemas s ON s.schema_id = o.schema_id
                 WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                   AND o.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                   AND RTRIM(o.type) <> 'SN'
                 LIMIT 1"
            ),
            params![schema, target],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    ty.map(|t| format!("{t:<2}"))
}

/// Resolve a user table or single-table view (possibly nested) to the underlying
/// base table `object_id` iff the view exposes the base table's identity column.
fn view_identity_table(conn: &Connection, object_id: i64) -> Option<i64> {
    let is_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM main.__sys_tables WHERE object_id = ?1)",
            [object_id],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if is_table {
        return Some(object_id);
    }

    let mut current_id = object_id;
    let mut chains: Vec<Option<Vec<(String, String)>>> = Vec::new();
    let mut visited = HashSet::new();

    for _ in 0..32 {
        if !visited.insert(current_id) {
            return None;
        }
        let view_row: Option<(String, String)> = conn
            .query_row(
                "SELECT s.name, m.definition
                 FROM main.__sys_modules m
                 JOIN main.__sys_schemas s ON s.schema_id = m.schema_id
                 WHERE m.object_id = ?1 AND RTRIM(m.object_type) = 'V'
                 LIMIT 1",
                [current_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let (view_schema, def) = view_row?;
        let batch = pockettsql_parser::parse_batch(&def).ok()?;
        let Some(Stmt::CreateView(cv)) = batch.statements.first() else {
            return None;
        };
        let SetExpr::Query(q) = &cv.query.body else {
            return None;
        };
        if q.distinct || !q.group_by.is_empty() || q.having.is_some() || q.from.len() != 1 {
            return None;
        }
        let TableRef { factor: TableFactor::Table { name: target_name, .. }, joins } = &q.from[0] else {
            return None;
        };
        if !joins.is_empty() {
            return None;
        }

        let mut wildcard = false;
        let mut mapping: Vec<(String, String)> = Vec::new();
        for (idx, item) in q.projection.iter().enumerate() {
            match item {
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) => {
                    wildcard = true;
                    break;
                }
                SelectItem::Expr { expr, alias } => {
                    let src_col = match expr {
                        Expr::Ident(n) | Expr::QuotedIdent(n) => Some(n.clone()),
                        Expr::CompoundIdent(parts) => parts.last().cloned(),
                        _ => None,
                    };
                    if let Some(src) = src_col {
                        let out = cv
                            .columns
                            .get(idx)
                            .cloned()
                            .or_else(|| alias.clone())
                            .unwrap_or_else(|| src.clone());
                        mapping.push((out, src));
                    }
                }
            }
        }
        chains.push(if wildcard { None } else { Some(mapping) });

        let tgt_schema = target_name.schema_name().unwrap_or(&view_schema);
        let tgt_name = target_name.table_name();
        let find_table = |sch: &str| -> Option<i64> {
            conn.query_row(
                "SELECT t.object_id FROM main.__sys_tables t
                 JOIN main.__sys_schemas s ON s.schema_id = t.schema_id
                 WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                   AND t.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                 LIMIT 1",
                params![sch, tgt_name],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
        };
        let table_oid = find_table(tgt_schema)
            .or_else(|| target_name.schema_name().is_none().then(|| find_table("dbo")).flatten());
        if let Some(tid) = table_oid {
            let ident_col: Option<String> = conn
                .query_row(
                    "SELECT name FROM main.__sys_columns WHERE object_id = ?1 AND is_identity = 1 LIMIT 1",
                    [tid],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten();
            let mut needed = ident_col?;
            for pairs in chains.iter().rev().flatten() {
                let (out, _) = pairs.iter().find(|(_, src)| src.same_name(&needed))?;
                needed = out.clone();
            }
            return Some(tid);
        }

        let find_view = |sch: &str| -> Option<i64> {
            conn.query_row(
                "SELECT m.object_id FROM main.__sys_modules m
                 JOIN main.__sys_schemas s ON s.schema_id = m.schema_id
                 WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                   AND m.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                   AND RTRIM(m.object_type) = 'V'
                 LIMIT 1",
                params![sch, tgt_name],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
        };
        current_id = find_view(tgt_schema)
            .or_else(|| target_name.schema_name().is_none().then(|| find_view("dbo")).flatten())?;
    }
    None
}

pub(super) fn register_metadata_udfs(conn: &Connection) -> rusqlite::Result<()> {
    reg_volatile(conn, "tsql_module_is_deterministic", 1, |ctx| {
        let ValueRef::Integer(oid) = ctx.get_raw(0) else {
            return Ok(Value::Null);
        };
        // SAFETY: `ctx.get_connection()` returns a read-only handle scoped strictly to this synchronous callback.
        let conn = unsafe { ctx.get_connection()? };
        let def: Option<String> = conn
            .query_row(
                "SELECT definition FROM main.__sys_modules WHERE object_id = ?1 LIMIT 1",
                [oid],
                |r| r.get(0),
            )
            .optional()?;
        let Some(def) = def else {
            return Ok(Value::Null);
        };
        let mut visited = HashSet::new();
        Ok(Value::Integer(i64::from(is_deterministic_def(&conn, &def, &mut visited))))
    })?;

    reg_volatile(conn, "tsql_synonym_base_type", 1, |ctx| {
        let ValueRef::Integer(oid) = ctx.get_raw(0) else {
            return Ok(Value::Null);
        };
        // SAFETY: `ctx.get_connection()` returns a read-only handle scoped strictly to this synchronous callback.
        let conn = unsafe { ctx.get_connection()? };
        Ok(match synonym_base_type(&conn, oid) {
            Some(ty) => Value::Text(ty),
            None => Value::Null,
        })
    })?;

    reg_volatile(conn, "tsql_view_identity_table", 1, |ctx| {
        let ValueRef::Integer(oid) = ctx.get_raw(0) else {
            return Ok(Value::Null);
        };
        // SAFETY: `ctx.get_connection()` returns a read-only handle scoped strictly to this synchronous callback.
        let conn = unsafe { ctx.get_connection()? };
        Ok(match view_identity_table(&conn, oid) {
            Some(tid) => Value::Integer(tid),
            None => Value::Null,
        })
    })?;

    Ok(())
}
