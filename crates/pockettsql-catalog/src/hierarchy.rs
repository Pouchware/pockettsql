//! The functions behind the methods of `hierarchyid`.

use pockettsql_types::{SqlError, hierarchy};
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, Result};
use std::borrow::Cow;

fn raise(error: SqlError) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(error.storage_function_text().into())
}

/// The value of an argument. Files of older versions hold the text of a node.
fn node<'a>(ctx: &'a Context<'_>, i: usize) -> Result<Option<Cow<'a, [u8]>>> {
    match ctx.get_raw(i) {
        ValueRef::Null => Ok(None),
        ValueRef::Blob(bytes) => Ok(Some(Cow::Borrowed(bytes))),
        ValueRef::Text(text) => hierarchy::parse(&String::from_utf8_lossy(text)).map(|bytes| Some(Cow::Owned(bytes))).map_err(raise),
        other => Err(rusqlite::Error::InvalidParameterType(i, other.data_type())),
    }
}

/// Files of older versions compare the texts of nodes with this collation.
fn compare_text(a: &str, b: &str) -> std::cmp::Ordering {
    match (hierarchy::parse(a), hierarchy::parse(b)) {
        (Ok(a), Ok(b)) => a.cmp(&b),
        _ => a.cmp(b),
    }
}

pub fn register_hierarchy_udfs(conn: &Connection) -> Result<()> {
    conn.create_collation("TSQL_HIERARCHYID", compare_text)?;
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("tsql_hid_root", 0, flags, |_| Ok(Value::Blob(Vec::new())))?;
    conn.create_scalar_function("tsql_hid_to_string", 1, flags, |ctx| {
        let Some(bytes) = node(ctx, 0)? else { return Ok(Value::Null) };
        hierarchy::to_text(&bytes).map(Value::Text).map_err(raise)
    })?;
    conn.create_scalar_function("tsql_hid_get_level", 1, flags, |ctx| {
        let Some(bytes) = node(ctx, 0)? else { return Ok(Value::Null) };
        hierarchy::level(&bytes).map(|level| Value::Integer(i64::try_from(level).unwrap_or(i64::MAX))).map_err(raise)
    })?;
    conn.create_scalar_function("tsql_hid_get_ancestor", 2, flags, |ctx| {
        let (Some(bytes), Some(levels)) = (node(ctx, 0)?, ctx.get::<Option<i64>>(1)?) else { return Ok(Value::Null) };
        hierarchy::ancestor(&bytes, levels).map(|found| found.map_or(Value::Null, Value::Blob)).map_err(raise)
    })?;
    conn.create_scalar_function("tsql_hid_is_descendant_of", 2, flags, |ctx| {
        let (Some(bytes), Some(parent)) = (node(ctx, 0)?, node(ctx, 1)?) else { return Ok(Value::Null) };
        Ok(Value::Integer(hierarchy::is_descendant(&bytes, &parent).into()))
    })?;
    conn.create_scalar_function("tsql_hid_get_descendant", 3, flags, |ctx| {
        let Some(parent) = node(ctx, 0)? else { return Ok(Value::Null) };
        let (child1, child2) = (node(ctx, 1)?, node(ctx, 2)?);
        hierarchy::descendant(&parent, child1.as_deref(), child2.as_deref()).map(Value::Blob).map_err(raise)
    })?;
    conn.create_scalar_function("tsql_hid_get_reparented", 3, flags, |ctx| {
        let (Some(bytes), Some(old), Some(new)) = (node(ctx, 0)?, node(ctx, 1)?, node(ctx, 2)?) else { return Ok(Value::Null) };
        hierarchy::reparented(&bytes, &old, &new).map(Value::Blob).map_err(raise)
    })?;
    Ok(())
}
