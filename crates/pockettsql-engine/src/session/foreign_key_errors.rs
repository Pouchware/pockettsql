//! The constraint that a failed write broke.
use super::*;
use rusqlite::types::Value;

struct Reference {
    name: String,
    child: Side,
    parent: Side,
    /// ON UPDATE has an action.
    cascades: bool,
    /// ON DELETE and ON UPDATE with SET DEFAULT.
    defaults: (bool, bool),
}

struct Side {
    oid: i64,
    /// The name with its schema.
    name: String,
    storage: String,
    columns: Vec<String>,
    /// The columns of type varbinary.
    binary: Vec<bool>,
}

impl Reference {
    /// The row `c` refers to the values that `parent` gives for the key.
    fn equal(&self, parent: impl Fn(&String) -> String) -> String {
        self.child.columns.iter().zip(&self.parent.columns).enumerate().map(|(i, (c, p))| pockettsql_binder::ddl::reference_equal(
            self.child.binary.get(i) == Some(&true), &parent(p), &format!("c.{}", sqlite_ident(c)))).collect::<Vec<_>>().join(" AND ")
    }

    /// Count the rows of the referencing table that have no parent.
    fn orphans(&self, conn: &rusqlite::Connection) -> rusqlite::Result<i64> {
        let present = self.child.columns.iter().map(|c| format!("c.{} IS NOT NULL", sqlite_ident(c))).collect::<Vec<_>>().join(" AND ");
        let equal = self.equal(|parent| format!("p.{}", sqlite_ident(parent)));
        conn.query_row(&format!(
            "SELECT COUNT(*) FROM {} c WHERE {present} AND NOT EXISTS(SELECT 1 FROM {} p WHERE {equal})",
            sqlite_table_ref(&self.child.storage), sqlite_table_ref(&self.parent.storage),
        ), [], |r| r.get(0))
    }

    fn error(&self, verb: &str, database: &str, written: Option<i64>, stored: bool) -> SqlError {
        let itself = self.child.oid == self.parent.oid;
        // A table that references itself can break on either side.
        // The default of a referencing row is a value that it stores.
        let default = !itself && written == Some(self.parent.oid) && match verb {
            "DELETE" => self.defaults.0,
            "UPDATE" => self.defaults.1,
            _ => false,
        };
        let outgoing = default || written == Some(self.child.oid) && (!itself || stored);
        let (kind, side) = match (outgoing, itself) {
            (true, false) => ("FOREIGN KEY", &self.parent),
            (true, true) => ("FOREIGN KEY SAME TABLE", &self.parent),
            (false, false) => ("REFERENCE", &self.child),
            (false, true) => ("SAME TABLE REFERENCE", &self.child),
        };
        let column = match side.columns.as_slice() {
            [column] => format!(", column '{column}'"),
            _ => String::new(),
        };
        SqlError::fk_violation(format!(
            "The {verb} statement conflicted with the {kind} constraint \"{}\". The conflict occurred in database \"{database}\", table \"{}\"{column}.",
            self.name, side.name))
    }
}

pub(super) fn is_foreign_key_failure(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(f, _) if i32::from(f.extended_code) == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY)
}

impl Session {
    /// SQLite does not name the foreign key that a statement breaks. Repeat the
    /// write with deferred checks, look for new orphans and undo it.
    pub(super) fn foreign_key_conflict(&self, sql: &str, params: &[Value]) -> Option<SqlError> {
        self.broken_reference(sql, params, &self.references(self.cold().current_dml_target_oid).ok()?)
    }

    fn broken_reference(&self, sql: &str, params: &[Value], references: &[Reference]) -> Option<SqlError> {
        self.conn.execute_batch("SAVEPOINT __pql_references").ok()?;
        let count = || references.iter().map(|r| r.orphans(&self.conn)).collect::<rusqlite::Result<Vec<_>>>();
        let found = (|| {
            let before = count()?;
            self.conn.pragma_update(None, "defer_foreign_keys", true)?;
            let mut stmt = self.conn.prepare(sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(params))?;
            loop {
                match rows.next() {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) if sql.contains(" OR FAIL ") && e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) => break,
                    Err(e) => return Err(e),
                }
            }
            drop(rows);
            let after = count()?;
            Ok::<_, rusqlite::Error>(before.iter().zip(&after).position(|(before, after)| after > before))
        })();
        self.conn.execute_batch("ROLLBACK TO __pql_references; RELEASE __pql_references")
            .and(self.conn.pragma_update(None, "defer_foreign_keys", false)).ok()?;
        let reference = &references[found.ok()??];
        let stored = match self.cold().current_dml_verb {
            "DELETE" => false,
            "UPDATE" => reference.child.columns.iter().any(|c| sql.contains(&format!("{} =", sqlite_ident(c)))),
            _ => true,
        };
        Some(reference.error(self.cold().current_dml_verb, &self.current_db(), self.cold().current_dml_target_oid, stored))
    }

    pub(super) fn has_foreign_key(&self, table: &TableMeta) -> Result<bool, SqlError> {
        self.conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM __sys_fks WHERE parent_object_id = ?1 AND is_disabled = 0)")
            .and_then(|mut stmt| stmt.query_row([table.object_id], |row| row.get(0))).map_err(|e| self.map_sqlite_err(e))
    }

    /// Whether a row can break a constraint of the table.
    pub(super) fn has_constraint(&self, table: &TableMeta) -> Result<bool, SqlError> {
        // The catalog does not list the constraints of temporary tables.
        Ok(table.object_id <= 0 || self.has_foreign_key(table)? || self.conn.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM __sys_check_constraints WHERE parent_object_id = ?1 AND is_disabled = 0)
                 OR EXISTS(SELECT 1 FROM __sys_indexes WHERE object_id = ?1 AND is_unique = 1 AND is_disabled = 0)")
            .and_then(|mut stmt| stmt.query_row([table.object_id], |row| row.get(0))).map_err(|e| self.map_sqlite_err(e))?)
    }

    /// The server checks each row completely before it writes the next one, and
    /// SQLite checks foreign keys at the end. After another broken constraint,
    /// look for a foreign key that a row before the failed one breaks. The
    /// references of the table to itself wait for all rows on the server too.
    pub(super) fn earlier_foreign_key(&self, sql: &str, params: &[Value]) -> Option<SqlError> {
        let target = self.cold().current_dml_target_oid?;
        let mut references = self.references(Some(target)).ok()?;
        references.retain(|r| r.child.oid == target && r.parent.oid != target);
        if references.is_empty() { return None }
        // OR FAIL keeps the rows before the failed one.
        let sql = ["INSERT", "UPDATE"].iter().find_map(|verb| {
            let at = sql.find(&format!("{verb} "))? + verb.len();
            Some(format!("{} OR FAIL{}", &sql[..at], &sql[at..]))
        })?;
        let candidates = self.runtime.read().write_candidates.clone();
        let found = self.broken_reference(&sql, params, &references);
        self.runtime.write().write_candidates = candidates;
        found
    }

    /// An UPDATE of several rows checks the references to its old keys before
    /// it writes the new keys. `temp.<capture>` has the new values of `columns`.
    pub(super) fn lost_reference(&self, table: &TableMeta, columns: &[String], capture: &str) -> Option<SqlError> {
        let key = table.storage_rowid().ok()?;
        let written = sqlite_table_ref(&table.physical_name);
        self.references(Some(table.object_id)).ok()?.iter()
            .filter(|r| r.parent.oid == table.object_id && !r.cascades)
            .find(|r| {
                let new = |name: &String| {
                    let name = sqlite_ident(name);
                    columns.iter().rposition(|c| *c == name).map_or_else(|| format!("n.{name}"), |i| format!("b.c{i}"))
                };
                if !r.parent.columns.iter().any(|name| columns.contains(&sqlite_ident(name))) { return false }
                let old = r.equal(|p| format!("o.{}", sqlite_ident(p)));
                let kept = r.equal(new);
                self.conn.query_row(&format!(
                    "SELECT EXISTS(SELECT 1 FROM temp.{capture} a JOIN {written} o ON o.{key} = a.rid JOIN {} c ON {old}
                     WHERE NOT EXISTS(SELECT 1 FROM temp.{capture} b JOIN {written} n ON n.{key} = b.rid WHERE {kept}))",
                    sqlite_table_ref(&r.child.storage)), [], |row| row.get(0)).unwrap_or(false)
            })
            .map(|r| r.error("UPDATE", &self.current_db(), Some(table.object_id), false))
    }

    /// Leave the checks of a statement that writes row by row to its end.
    pub(crate) fn defer_foreign_keys(&self, defer: bool) -> Result<(), SqlError> {
        self.conn.pragma_update(None, "defer_foreign_keys", defer).map_err(|e| self.map_sqlite_err(e))
    }

    /// `stored` tells whether the statement inserted or updated a row.
    pub(crate) fn check_deferred_foreign_keys(&self, stored: bool) -> Result<(), SqlError> {
        let (mut open, mut peak) = (0, 0);
        // SAFETY: The connection outlives the call and both outputs are valid.
        let rc = unsafe {
            rusqlite::ffi::sqlite3_db_status(
                self.conn.handle(), rusqlite::ffi::SQLITE_DBSTATUS_DEFERRED_FKS, &mut open, &mut peak, 0)
        };
        if rc != rusqlite::ffi::SQLITE_OK {
            return Err(SqlError::internal("Cannot read the state of the foreign keys."));
        }
        if open == 0 {
            return Ok(());
        }
        let references = self.references(self.cold().current_dml_target_oid).map_err(|e| self.map_sqlite_err(e))?;
        for reference in &references {
            if reference.orphans(&self.conn).map_err(|e| self.map_sqlite_err(e))? > 0 {
                return Err(reference.error(self.cold().current_dml_verb, &self.current_db(), self.cold().current_dml_target_oid, stored));
            }
        }
        Err(SqlError::fk_violation("The statement conflicted with a FOREIGN KEY constraint."))
    }

    /// The foreign keys of the written table come first, then those that refer
    /// to it, then those that a cascade can reach.
    fn references(&self, written: Option<i64>) -> rusqlite::Result<Vec<Reference>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT f.name, f.parent_object_id, cs.name||'.'||c.name, c.physical_name, f.parent_columns,
                    f.referenced_object_id, ps.name||'.'||p.name, p.physical_name, f.referenced_columns, f.update_referential_action<>0,
                    (SELECT group_concat(b, '') FROM (SELECT k.system_type_id=165 b FROM __sys_fk_columns x JOIN __sys_columns k
                        ON k.object_id=x.parent_object_id AND k.column_id=x.parent_column_id
                        WHERE x.constraint_object_id=f.object_id ORDER BY x.constraint_column_id)),
                    f.delete_referential_action=3, f.update_referential_action=3
             FROM __sys_fks f
             JOIN __sys_tables c ON c.object_id=f.parent_object_id JOIN __sys_schemas cs ON cs.schema_id=c.schema_id
             JOIN __sys_tables p ON p.object_id=f.referenced_object_id JOIN __sys_schemas ps ON ps.schema_id=p.schema_id
             WHERE f.is_disabled=0
             ORDER BY CASE ?1 WHEN f.parent_object_id THEN 0 WHEN f.referenced_object_id THEN 1 ELSE 2 END, f.object_id")?;
        let side = |r: &rusqlite::Row<'_>, at: usize| Ok::<_, rusqlite::Error>(Side {
            oid: r.get(at)?, name: r.get(at + 1)?, storage: r.get(at + 2)?,
            columns: r.get::<_, String>(at + 3)?.split(',').map(|c| c.trim().to_owned()).collect(),
            binary: r.get::<_, Option<String>>(10)?.unwrap_or_default().chars().map(|b| b == '1').collect(),
        });
        stmt.query_map([written], |r| Ok(Reference { name: r.get(0)?, child: side(r, 1)?, parent: side(r, 5)?, cascades: r.get(9)?, defaults: (r.get(11)?, r.get(12)?) }))?.collect()
    }
}
