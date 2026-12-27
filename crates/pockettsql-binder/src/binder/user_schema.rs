//! Names without a schema in a batch of a user whose default schema is not
//! `dbo`. The server looks for an object in the default schema first and then
//! in `dbo`, and it creates objects in the default schema.
use pockettsql_parser::{AlterTableAction, InsertSource, ObjectName, SetExpr, Stmt, TableConstraint, TriggerScope};
use pockettsql_types::{SqlError, SqlType};
use rusqlite::Connection;

use super::module_names::ModuleNames;
use super::{BindContext, SessionVarsView};

fn resolve_user_type_name(conn: &Connection, schema: &str, name: &mut ObjectName) {
    if name.parts.len() == 1 && !schema.eq_ignore_ascii_case("dbo") {
        let tname = name.table_name();
        let in_schema = pockettsql_catalog::schema::find_alias_type(conn, schema, tname).is_ok_and(|t| t.is_some())
            || pockettsql_catalog::schema::find_table_type(conn, schema, tname).is_ok_and(|t| t.is_some());
        if in_schema {
            name.parts.insert(0, schema.to_owned());
        }
    }
}

fn resolve_user_sql_type(conn: &Connection, schema: &str, ty: &mut SqlType) {
    if !schema.eq_ignore_ascii_case("dbo")
        && let SqlType::UserDefined(name) = ty
        && !name.contains('.')
    {
        let in_schema = pockettsql_catalog::schema::find_alias_type(conn, schema, name).is_ok_and(|t| t.is_some())
            || pockettsql_catalog::schema::find_table_type(conn, schema, name).is_ok_and(|t| t.is_some());
        if in_schema {
            **name = format!("{schema}.{name}");
        }
    }
}

/// The statement of a batch with the names that it has for `schema`.
/// `exists` is false if the user has a default schema that nobody created.
pub fn user_statement(
    stmt: &Stmt, schema: &str, exists: bool, conn: &Connection, vars: &dyn SessionVarsView,
) -> Result<Stmt, SqlError> {
    let ctx = BindContext::new(conn, vars);
    let mut names = ModuleNames::of_schema(&ctx, schema);
    let mut stmt = stmt.clone();
    if let Some(name) = created(&mut stmt).filter(|name| name.parts.len() == 1 && !name.table_name().starts_with(['#', '@'])) {
        if !exists {
            return Err(SqlError::new(2797, 16, 1, "The default schema does not exist."));
        }
        name.parts.insert(0, schema.to_owned());
    }
    for name in used(&mut stmt) {
        names.sequence(name);
    }
    match &mut stmt {
        Stmt::Declare(items) => {
            for item in items {
                if let Some(tt) = &mut item.table_type {
                    resolve_user_type_name(conn, schema, tt);
                }
                resolve_user_sql_type(conn, schema, &mut item.sql_type);
            }
        }
        Stmt::CreateTable(create) => {
            for col in &mut create.columns {
                resolve_user_sql_type(conn, schema, &mut col.sql_type);
            }
        }
        Stmt::AlterTable(alter) => {
            for action in &mut alter.actions {
                if let AlterTableAction::AddColumn(col) = action {
                    resolve_user_sql_type(conn, schema, &mut col.sql_type);
                }
            }
        }
        Stmt::CreateTypeTable { columns, .. } => {
            for col in columns {
                resolve_user_sql_type(conn, schema, &mut col.sql_type);
            }
        }
        _ => {}
    }
    if let Stmt::CreateTrigger(trigger) = &mut stmt
        && trigger.name.parts.len() == 1 && let Some(schema) = trigger.table.schema_name().map(str::to_owned)
    {
        trigger.name.parts.insert(0, schema);
    }
    names.statement(&mut stmt);
    Ok(stmt)
}

/// The object that the statement makes.
fn created(stmt: &mut Stmt) -> Option<&mut ObjectName> {
    Some(match stmt {
        Stmt::CreateTable(create) => &mut create.name,
        Stmt::CreateView(create) => &mut create.name,
        Stmt::CreateProcedure(create) => &mut create.name,
        Stmt::CreateFunction(create) => &mut create.name,
        Stmt::CreateSequence { name, .. } | Stmt::CreateSynonym { name, .. } | Stmt::CreateTypeTable { name, .. }
        | Stmt::CreateTypeAlias { name, .. } | Stmt::CreateQueue { name, .. }
        | Stmt::CreateDefault { name, .. } | Stmt::CreateRule { name, .. } => name,
        Stmt::Select(query) => {
            let mut body = &mut query.body;
            loop {
                match body {
                    SetExpr::Query(query) => return query.into.as_mut(),
                    SetExpr::SetOp { left, .. } => body = left,
                    SetExpr::Parenthesized(_) => return None,
                }
            }
        }
        _ => return None,
    })
}

/// The objects that must be there already, except those of a query.
fn used(stmt: &mut Stmt) -> Vec<&mut ObjectName> {
    let constraint = |constraint| match constraint {
        &mut TableConstraint::ForeignKey { ref mut references, .. } => Some(&mut references.table),
        _ => None,
    };
    match stmt {
        Stmt::CreateTable(create) => create.columns.iter_mut().filter_map(|c| c.references.as_mut().map(|r| &mut r.table))
            .chain(create.constraints.iter_mut().filter_map(constraint)).collect(),
        Stmt::AlterTable(alter) => std::iter::once(&mut alter.name).chain(alter.actions.iter_mut().filter_map(|action| match action {
            AlterTableAction::AddColumn(column) => column.references.as_mut().map(|r| &mut r.table),
            AlterTableAction::AddConstraint(added) => constraint(added),
            AlterTableAction::SwitchPartition { target, .. } => Some(target),
            _ => None,
        })).collect(),
        Stmt::CreateIndex(create) => vec![&mut create.table],
        Stmt::CreateTrigger(create) => vec![&mut create.table],
        Stmt::ToggleTrigger { scope: TriggerScope::Table(table), .. } => vec![table],
        Stmt::DropTables { names, .. } => names.iter_mut().collect(),
        Stmt::DropStatistics { targets, .. } => targets.iter_mut().map(|(name, _)| name).collect(),
        Stmt::DropIndex { table: Some(name), .. } | Stmt::AlterIndex { table: name, .. } | Stmt::CreateStatistics { table: name, .. }
        | Stmt::DbccCheckIdent { table: name, .. } | Stmt::UpdateStatistics { target: name, .. }
        | Stmt::DropTable { name, .. } | Stmt::DropView { name, .. } | Stmt::DropProcedure { name, .. } | Stmt::DropFunction { name, .. }
        | Stmt::DropTrigger { name, .. } | Stmt::DropSequence { name, .. } | Stmt::AlterSequence { name, .. }
        | Stmt::DropSynonym { name, .. } | Stmt::DropDefault { name, .. } | Stmt::DropRule { name, .. }
        | Stmt::TruncateTable { name, .. } | Stmt::BulkInsert { table: name, .. }
        | Stmt::AlterSchemaTransfer { object: name, .. } | Stmt::DropQueue { name, .. } | Stmt::AlterQueue { name, .. } => vec![name],
        Stmt::Exec(call) => vec![&mut call.proc_name],
        Stmt::Insert(insert) => match &mut insert.source {
            InsertSource::Exec(call) => vec![&mut call.proc_name],
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}
