//! What the current user may read and write. Objects of the schema of the
//! running module need no permission of their own.

use std::collections::BTreeSet;

use pockettsql_parser::{ReadScope, Reads};

use super::*;
use crate::security::{Columns, check_columns};

/// One object that a statement reads, with the ids of its columns.
pub(super) struct ReadObject {
    pub(super) id: i64,
    all: bool,
    pub(super) columns: BTreeSet<i64>,
}

/// The place of a table among the objects read, and its columns.
type ScopeTable = (usize, Vec<(i64, String)>);

impl Session {
    fn needs_permissions(&self) -> bool {
        let user = self.current_user_name();
        !user.eq_ignore_ascii_case("dbo") && !user.eq_ignore_ascii_case("sa") && !self.is_current_principal_sysadmin()
    }

    fn require(&self, object_id: i64, permission: &str, columns: Columns<'_>) -> Result<(), SqlError> {
        check_columns(&self.conn, &self.current_db(), self.current_user_name(), object_id, permission, columns,
            self.cold().ownership_chain_schema.as_deref())
    }

    /// Check everything that the statement reads. A write also reports the
    /// permission that it lacks on its target.
    pub(super) fn check_statement_permissions(&self, stmt: &Stmt) -> Result<(), SqlError> {
        if !self.needs_permissions() {
            return Ok(());
        }
        let Err(error) = self.check_reads(&stmt.reads()) else { return Ok(()) };
        let write = match stmt {
            Stmt::Update(u) if u.from.is_empty() && u.ctes.is_empty() => Some((&u.target, "UPDATE")),
            Stmt::Delete(d) if d.from.is_empty() && d.ctes.is_empty() => Some((&d.target, "DELETE")),
            _ => None,
        };
        let written = write.and_then(|(name, permission)| {
            let id = self.readable_object(name).ok()??;
            let columns = match stmt {
                Stmt::Update(u) => u.assignments.iter().map(|(name, _)| name.clone()).collect(),
                _ => Vec::new(),
            };
            self.require_named(id, permission, &columns).err()
        });
        Err(match written {
            Some(next) => error.followed_by(next),
            None => error,
        })
    }

    /// Check a permission on the columns with these names, or on all of them.
    pub(crate) fn require_named(&self, object_id: i64, permission: &str, names: &[String]) -> Result<(), SqlError> {
        if !self.needs_permissions() {
            return Ok(());
        }
        let known = self.column_names(object_id)?;
        let ids: BTreeSet<i64> = known.iter().filter(|(_, name)| names.iter().any(|n| n.same_name(name))).map(|(id, _)| *id).collect();
        self.require(object_id, permission, if ids.is_empty() { Columns::All } else { Columns::Some(&ids) })
    }

    /// The objects of this database that the queries read.
    pub(super) fn read_objects(&self, reads: &Reads<'_>) -> Result<Vec<ReadObject>, SqlError> {
        let mut objects: Vec<ReadObject> = Vec::new();
        // The object of each table of each scope, with its columns.
        let mut scopes: Vec<Vec<Option<ScopeTable>>> = Vec::with_capacity(reads.scopes.len());
        for scope in &reads.scopes {
            let mut tables = Vec::with_capacity(scope.tables.len());
            for table in &scope.tables {
                let Some(id) = self.readable_object(table.name)? else {
                    tables.push(None);
                    continue;
                };
                let at = objects.iter().position(|o| o.id == id).unwrap_or_else(|| {
                    objects.push(ReadObject { id, all: false, columns: BTreeSet::new() });
                    objects.len() - 1
                });
                tables.push(Some((at, self.column_names(id)?)));
            }
            scopes.push(tables);
        }
        for (index, scope) in reads.scopes.iter().enumerate() {
            let mut named = vec![false; scope.tables.len()];
            for parts in &scope.columns {
                let mut at = Some(index);
                while let Some(i) = at {
                    let found = find_column(&reads.scopes[i], &scopes[i], parts);
                    for (table, object, id) in &found {
                        objects[*object].columns.insert(*id);
                        if i == index {
                            named[*table] = true;
                        }
                    }
                    at = if found.is_empty() { reads.scopes[i].parent } else { None };
                }
            }
            for (i, table) in scope.tables.iter().enumerate() {
                let Some((object, _)) = &scopes[index][i] else { continue };
                let star = scope.stars.iter().any(|star| star.is_none_or(|name| answers(table, name)));
                // A query without any column of a table still reads its rows.
                objects[*object].all |= star || !named[i] && !table.written && !read_below(reads, &scopes, index, i);
            }
        }
        Ok(objects)
    }

    fn check_reads(&self, reads: &Reads<'_>) -> Result<(), SqlError> {
        let objects = self.read_objects(reads)?;
        let mut denied: Option<SqlError> = None;
        let mut add = |result: Result<(), SqlError>| if let Err(e) = result {
            denied = Some(match denied.take() {
                Some(first) => first.followed_by(e),
                None => e,
            });
        };
        for object in &objects {
            if object.all {
                add(self.require(object.id, "SELECT", Columns::All));
            } else if !object.columns.is_empty() {
                add(self.require(object.id, "SELECT", Columns::Some(&object.columns)));
            }
        }
        for (name, rows) in &reads.calls {
            let schema = name.schema_name().unwrap_or("dbo");
            if schema.eq_ignore_ascii_case("sys") || schema.starts_with('$') || name.parts.len() > 2 {
                continue;
            }
            if let Some(function) = self.find_module_cached(schema, name.table_name(), None)? {
                add(self.require(function.object_id, if *rows { "SELECT" } else { "EXECUTE" }, Columns::All));
            }
        }
        for seq_name in &reads.sequences {
            if self.is_foreign(seq_name) {
                continue;
            }
            let sch = seq_name.schema_name().unwrap_or("dbo");
            let seq_oid: Option<i64> = self.conn.query_row(
                "SELECT sq.object_id FROM __sys_sequences sq JOIN __sys_schemas s ON s.schema_id = sq.schema_id
                 WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS AND sq.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                rusqlite::params![sch, seq_name.table_name()],
                |r| r.get(0),
            ).optional().map_err(|e| self.map_sqlite_err(e))?;
            let seq_oid = match seq_oid {
                Some(id) => Some(id),
                None if seq_name.schema_name().is_none() && !sch.eq_ignore_ascii_case("dbo") => {
                    self.conn.query_row(
                        "SELECT sq.object_id FROM __sys_sequences sq JOIN __sys_schemas s ON s.schema_id = sq.schema_id
                         WHERE s.name = 'dbo' COLLATE SQL_Latin1_General_CP1_CI_AS AND sq.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                        rusqlite::params![seq_name.table_name()],
                        |r| r.get(0),
                    ).optional().map_err(|e| self.map_sqlite_err(e))?
                }
                None => None,
            };
            if let Some(oid) = seq_oid {
                add(self.require(oid, "UPDATE", Columns::All));
            }
        }
        denied.map_or(Ok(()), Err)
    }

    /// The table, view, or synonym behind a name of this database.
    fn readable_object(&self, name: &ObjectName) -> Result<Option<i64>, SqlError> {
        let schema = name.schema_name().unwrap_or("dbo");
        if is_temp_or_var_obj(name) || self.is_foreign(name)
            || schema.eq_ignore_ascii_case("sys") || schema.eq_ignore_ascii_case("INFORMATION_SCHEMA")
        {
            return Ok(None);
        }
        // Check synonym first: SQL Server checks SELECT on the synonym itself
        // (and chains ownership to its underlying object).
        if let Some(sy_oid) = self.conn.query_row(
            "SELECT sy.object_id FROM __sys_synonyms sy JOIN __sys_schemas s ON s.schema_id = sy.schema_id
             WHERE s.name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS AND sy.name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
            rusqlite::params![schema, name.table_name()],
            |r| r.get::<_, i64>(0),
        ).optional().map_err(|e| self.map_sqlite_err(e))? {
            return Ok(Some(sy_oid));
        }
        if let Some(table) = self.find_table_cached(schema, name.table_name())? {
            return Ok((table.object_id > 0).then_some(table.object_id));
        }
        Ok(self.find_module_cached(schema, name.table_name(), Some("V"))?.map(|view| view.object_id))
    }

    fn column_names(&self, object_id: i64) -> Result<Vec<(i64, String)>, SqlError> {
        self.conn.prepare_cached("SELECT column_id, name FROM __sys_columns WHERE object_id = ?1 ORDER BY column_id")
            .and_then(|mut st| st.query_map([object_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .map_err(|e| self.map_sqlite_err(e))
    }
}

type Resolved = Option<(usize, Vec<(i64, String)>)>;

fn answers(table: &pockettsql_parser::ReadTable<'_>, qualifier: &str) -> bool {
    table.alias.unwrap_or(table.name.table_name()).same_name(qualifier)
}

/// The tables of a scope that have the column, as (table, object, column id).
fn find_column(scope: &ReadScope<'_>, resolved: &[Resolved], parts: &[&str]) -> Vec<(usize, usize, i64)> {
    // A value of an XML or CLR column ends with a method.
    let (qualifier, name) = match parts {
        [name] => (None, *name),
        [.., table, name] => (Some(*table), *name),
        [] => return Vec::new(),
    };
    scope.tables.iter().zip(resolved).enumerate().filter_map(|(i, (table, resolved))| {
        let (object, columns) = resolved.as_ref()?;
        let by = |name: &str| columns.iter().find(|(_, known)| known.same_name(name)).map(|(id, _)| (i, *object, *id));
        match qualifier {
            Some(qualifier) if answers(table, qualifier) => by(name),
            Some(qualifier) if parts.len() == 2 => by(qualifier),
            Some(_) => None,
            None => by(name),
        }
    }).collect()
}

/// Whether a query inside this one names a column of the table.
fn read_below(reads: &Reads<'_>, resolved: &[Vec<Resolved>], scope: usize, table: usize) -> bool {
    let inside = |mut i: usize| {
        while let Some(parent) = reads.scopes[i].parent {
            if parent == scope {
                return true;
            }
            i = parent;
        }
        false
    };
    (scope + 1..reads.scopes.len()).filter(|i| inside(*i)).any(|i| reads.scopes[i].columns.iter().any(|parts|
        find_column(&reads.scopes[i], &resolved[i], parts).is_empty()
            && find_column(&reads.scopes[scope], &resolved[scope], parts).iter().any(|(t, ..)| *t == table)))
}
