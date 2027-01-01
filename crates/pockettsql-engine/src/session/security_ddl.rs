use pockettsql_types::collation::Name;
use super::*;

use super::write_candidate::KeyValues;
use super::temp_alter::{InitialRows, TempDefinition, temp_full_name};
use pockettsql_binder::binder::SingleInsertInput;

const MISSING: &str = "NOT NULL constraint failed:";

pub(crate) type DiagnosticInput<'a> = (&'a SingleInsertInput, &'a [rusqlite::types::Value]);

pub(super) struct DuplicateKey {
    pub(super) oid: i64,
    pub(super) schema: String,
    pub(super) table: String,
    pub(super) name: String,
    pub(super) primary: bool,
    pub(super) constraint: bool,
    pub(super) columns: Vec<String>,
}

impl DuplicateKey {
    fn error(self, session: &Session, input: Option<DiagnosticInput<'_>>) -> SqlError {
        let key = self.first_repeated(session, input).unwrap_or(self);
        let values = key.values(session, input);
        key.error_with(values)
    }

    pub(super) fn error_with(self, values: Option<KeyValues>) -> SqlError {
        let key = self;
        let value = values.and_then(|values| {
            values.iter().map(|(value, ty)| {
                let value = sqlite_value_to_sql_value(value.into(), ty).ok()?;
                Some(value.key_text())
            }).collect::<Option<Vec<String>>>()
        });
        let object = format!("{}.{}", key.schema, key.table);
        let name = key.name;
        let (number, mut message) = if key.primary || key.constraint {
            let kind = if key.primary { "PRIMARY" } else { "UNIQUE" };
            (2627, format!("Violation of {kind} KEY constraint '{name}'. Cannot insert duplicate key in object '{object}'."))
        } else {
            (2601, format!("Cannot insert duplicate key row in object '{object}' with unique index '{name}'."))
        };
        if let Some(value) = value {
            message.push_str(&format!(" The duplicate key value is ({}).", value.join(", ")));
        }
        SqlError::new(number, 14, 1, message)
    }

    /// SQLite checks the newest index first, but the server reports the
    /// repeated key with the lowest index id. Only an INSERT can ask the table
    /// again, because an UPDATE finds the row that it changes.
    fn first_repeated(&self, session: &Session, input: Option<DiagnosticInput<'_>>) -> Option<DuplicateKey> {
        if self.oid <= 0 || session.cold().current_dml_verb != "INSERT" {
            return None;
        }
        let table = session.find_table_cached(&self.schema, &self.table).ok()??;
        let (db, name) = table.physical_name.split_once('.').unwrap_or(("main", &table.physical_name));
        let keys = session.conn.prepare_cached(
            "SELECT name, is_primary_key, is_unique_constraint, columns_json FROM main.__sys_indexes
             WHERE object_id=?1 AND is_unique=1 AND is_disabled=0 AND has_filter=0
               AND index_id < (SELECT index_id FROM main.__sys_indexes WHERE object_id=?1 AND name=?2 COLLATE NOCASE)
             ORDER BY index_id")
            .and_then(|mut stmt| stmt.query_map(params![self.oid, self.name], |r| Ok(DuplicateKey {
                oid: self.oid, schema: self.schema.clone(), table: self.table.clone(), name: r.get(0)?,
                primary: r.get(1)?, constraint: r.get(2)?,
                columns: r.get::<_, String>(3)?.split(',').map(str::to_owned).collect(),
            }))?.collect::<rusqlite::Result<Vec<_>>>())
            .ok()?;
        keys.into_iter().find(|key| {
            let Some(values) = key.values(session, input) else { return false };
            // The key columns have their collation in the table.
            let terms: Vec<String> = key.columns.iter().enumerate()
                .map(|(i, column)| format!("{} IS ?{}", sqlite_ident(column), i + 1)).collect();
            session.conn.prepare(&format!(
                "SELECT 1 FROM {}.{} WHERE {}", sqlite_ident(db), sqlite_ident(name), terms.join(" AND ")))
                .and_then(|mut stmt| stmt.exists(rusqlite::params_from_iter(values.iter().map(|(value, _)| value))))
                .unwrap_or(false)
        })
    }

    fn values(&self, session: &Session, input: Option<DiagnosticInput<'_>>) -> Option<KeyValues> {
        session.candidate_key(self.oid, &self.columns)
            .or_else(|| input.and_then(|(row, params)| self.project_key(session, row, params)))
    }

    // Preserve the original violation if its optional detail cannot be
    // reconstructed. Never run another INSERT or evaluate arbitrary DML.
    fn project_key(&self, session: &Session, input: &SingleInsertInput, params: &[rusqlite::types::Value]) -> Option<KeyValues> {
        if self.oid != input.object_id { return None; }
        let mut stmt = session.conn.prepare(&input.sql).ok()?;
        if !stmt.readonly() || stmt.column_count() < input.columns.len() { return None; }
        let mut rows = stmt.query(rusqlite::params_from_iter(params)).ok()?;
        let row = rows.next().ok()??;
        self.columns.iter().map(|key| {
            let i = input.columns.iter().position(|(name, _)| name.same_name(key))?;
            Some((row.get(i).ok()?, input.columns[i].1.clone()))
        }).collect()
    }
}

pub(super) fn is_check_failure(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(f, _) if i32::from(f.extended_code) == rusqlite::ffi::SQLITE_CONSTRAINT_CHECK)
}

pub(super) fn is_unique_failure(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(f, Some(text)) if f.code == rusqlite::ErrorCode::ConstraintViolation
        && text.starts_with("UNIQUE constraint failed:"))
}

impl Session {
    pub(crate) fn map_sqlite_err(&self, err: rusqlite::Error) -> SqlError {
        self.map_sqlite_err_inner(err, None)
    }

    pub(super) fn map_sqlite_err_for_write(
        &self,
        err: rusqlite::Error,
        bound: &pockettsql_binder::BoundWrite,
    ) -> SqlError {
        if foreign_key_errors::is_foreign_key_failure(&err) {
            let values = bound.params.iter().map(sql_value_to_sqlite_param).collect::<Vec<_>>();
            if let Some(error) = self.foreign_key_conflict(&bound.sql, &values) {
                return error;
            }
        }
        if err.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
            let values = bound.params.iter().map(sql_value_to_sqlite_param).collect::<Vec<_>>();
            // A sequence or a variable must not change again.
            let repeats = !["tsql_next_seq", "tsql_running_set"].iter().any(|name| bound.sql.contains(name));
            if repeats && bound.single_input.is_none() && (is_unique_failure(&err) || is_check_failure(&err))
                && let Some(error) = self.earlier_foreign_key(&bound.sql, &values)
            {
                return error;
            }
            return self.write_failure(err, repeats.then_some((bound.sql.as_str(), values.as_slice())),
                bound.single_input.as_deref().map(|input| (input, values.as_slice())));
        }
        self.map_sqlite_err(err)
    }

    /// SQLite checks the CHECK constraints of a row before its unique keys, and
    /// the server after them. `repeat` is the statement, if it can run again.
    pub(crate) fn write_failure(
        &self, err: rusqlite::Error, repeat: Option<(&str, &[rusqlite::types::Value])>, input: Option<DiagnosticInput<'_>>,
    ) -> SqlError {
        if is_check_failure(&err) && let Some((sql, params)) = repeat && let Some(first) = self.repeated_key(sql, params) {
            return self.map_sqlite_err_inner(first, input);
        }
        self.map_sqlite_err_inner(err, input)
    }

    /// Repeat a write without CHECK constraints and undo it. The result is the
    /// unique key that breaks in the same row.
    fn repeated_key(&self, sql: &str, params: &[rusqlite::types::Value]) -> Option<rusqlite::Error> {
        let failed = self.runtime.read().write_candidates.clone();
        self.conn.execute_batch("SAVEPOINT __pql_checks").ok()?;
        for row in &mut self.runtime.write().write_candidates {
            row.attempts = 0;
        }
        let result = self.conn.pragma_update(None, "ignore_check_constraints", true).and_then(|()| {
            let mut stmt = self.conn.prepare(sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(params))?;
            while rows.next()?.is_some() {}
            Ok(())
        });
        let undone = self.conn.pragma_update(None, "ignore_check_constraints", false)
            .and(self.conn.execute_batch("ROLLBACK TO __pql_checks; RELEASE __pql_checks"));
        let mut runtime = self.runtime.write();
        let same_row = runtime.write_candidates.iter().map(|row| row.attempts).eq(failed.iter().map(|row| row.attempts));
        match result {
            Err(error) if undone.is_ok() && same_row && is_unique_failure(&error) => Some(error),
            _ => {
                runtime.write_candidates = failed;
                None
            }
        }
    }

    pub(super) fn map_sqlite_err_inner(
        &self,
        err: rusqlite::Error,
        input: Option<DiagnosticInput<'_>>,
    ) -> SqlError {
        if self.cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
            return SqlError::cancelled();
        }
        // Shared-cache SQLite can reject the write before the logical table lock.
        if super::fast_path::is_storage_lock(&err) {
            return if self.lock_timeout_ms == 0 { SqlError::lock_timeout(false) } else { SqlError::storage_lock() };
        }
        let msg = err.to_string();
        if msg.contains("Recursion limit") || msg.contains("Expression tree is too large") {
            return pockettsql_types::stack::limit_reached();
        }
        if msg == "integer overflow" {
            return SqlError::arithmetic_overflow("Arithmetic overflow in integer aggregate.");
        }
        if let Some(error) = SqlError::from_storage_function(&msg) {
            return error;
        }
        if let Some(pos) = msg.find("no such function:") {
            let fname = msg[pos + "no such function:".len()..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim();
            return SqlError::new(
                195,
                15,
                10,
                format!("'{fname}' is not a recognized built-in function name."),
            );
        }
        if let rusqlite::Error::SqliteFailure(f, detail) = &err {
            if f.code == rusqlite::ErrorCode::OperationInterrupted {
                return SqlError::cancelled();
            }
            if f.code == rusqlite::ErrorCode::ConstraintViolation || msg.starts_with(MISSING) {
                let d = detail.as_deref().unwrap_or(&msg);
                let db_now = self.current_db();
                // MERGE names its insertions UPDATE as well, if a value is missing.
                let verb = if self.cold().current_dml_verb == "MERGE" { "UPDATE" } else { self.cold().current_dml_verb };
                if let Some(after) = d.strip_prefix(MISSING) {
                    let col_ref = after.trim();
                    let (phys, raw_col) = col_ref.split_once('.').unwrap_or(("", col_ref));
                    if let Some(table) = self.temp_table_by_storage(phys) {
                        return SqlError::new(515, 16, 2, format!(
                            "Cannot insert the value NULL into column '{raw_col}', table '{}'; column does not allow nulls. {verb} fails.",
                            temp_full_name(table)));
                    }
                    let (schema_name, table_name, col_name) = self
                        .resolve_physical_col_meta(phys, raw_col)
                        .unwrap_or_else(|| ("dbo".into(), phys.into(), raw_col.into()));
                    return SqlError::new(
                        515,
                        16,
                        2,
                        format!(
                            "Cannot insert the value NULL into column '{col_name}', table '{db_now}.{schema_name}.{table_name}'; column does not allow nulls. {verb} fails."
                        ),
                    );
                }
                if let Some(after) = d.strip_prefix("UNIQUE constraint failed:") {
                    if let Some(index) = after.trim().strip_prefix("index '").and_then(|s| s.strip_suffix('\''))
                        && let Some((oid, name, constraint)) = pockettsql_binder::ddl::null_guard_identity(index)
                    {
                        if oid >= 0 {
                            let key = self.conn.query_row(
                                "SELECT s.name,t.name,i.name,i.columns_json,i.is_primary_key FROM __sys_indexes i
                                 JOIN __sys_tables t ON i.object_id=t.object_id
                                 JOIN __sys_schemas s ON t.schema_id=s.schema_id
                                 WHERE i.object_id=?1 AND i.name=?2 COLLATE NOCASE
                                   AND i.is_unique=1 AND i.is_disabled=0 AND (i.is_unique_constraint OR i.is_primary_key)=?3",
                                params![oid, name, constraint], |r| Ok(DuplicateKey {
                                    oid, schema: r.get(0)?, table: r.get(1)?, name: r.get(2)?,
                                    primary: r.get(4)?, constraint,
                                    columns: r.get::<_, String>(3)?.split(',').map(str::to_owned).collect(),
                                }),
                            );
                            match key {
                                Ok(key) => return key.error(self, input),
                                // Legacy guards can carry an obsolete object ID. The
                                // guard kind still determines the error number.
                                Err(rusqlite::Error::QueryReturnedNoRows) => {}
                                Err(e) => return SqlError::internal(format!("Cannot resolve nullable key: {e}")),
                            }
                        }
                        if let Some(key) = self.temp_guard_key(oid, name, constraint) {
                            return key.error(self, input);
                        }
                        return if constraint {
                            SqlError::unique_violation("Violation of UNIQUE KEY constraint.".to_string())
                        } else {
                            SqlError::new(2601, 14, 1, "Cannot insert duplicate key row with a unique index.")
                        };
                    }
                    let items: Vec<&str> = after.split(',').map(|s| s.trim()).collect();
                    let phys = items
                        .first()
                        .and_then(|s| s.split_once('.').map(|(p, _)| p))
                        .unwrap_or("");
                    let col_names: Vec<String> = items
                        .iter()
                        .map(|s| s.split_once('.').map(|(_, c)| c).unwrap_or(s).to_string())
                        .collect();
                    let cols_joined = col_names.join(",");
                    // Local indexes live only in temp.sqlite_schema. An explicit
                    // unique index reports 2601, unlike a PK/UNIQUE constraint.
                    if let Some(key) = self.temp_duplicate_key(phys, &col_names) {
                        return key.error(self, input);
                    }
                    if self.cold().temp_tables.values().any(|t| t.physical_name == phys) {
                        let index = self.conn.query_row(
                            "SELECT i.name FROM pragma_index_list(?1,'temp') i
                             JOIN pragma_index_info(i.name,'temp') k
                             WHERE i.[unique] AND i.origin='c'
                             GROUP BY i.name HAVING count(*)=count(k.name)
                             AND group_concat(k.name, ',' ORDER BY k.seqno)=?2 COLLATE NOCASE
                             LIMIT 1",
                            params![phys, cols_joined], |row| row.get::<_,String>(0)
                        ).optional();
                        match index {
                            Ok(Some(_)) => return SqlError::new(2601,14,1,
                                "Cannot insert duplicate key row with a unique index."),
                            Err(e) => return SqlError::internal(e.to_string()),
                            Ok(None) => {}
                        }
                    }
                    let place = self.resolve_physical_table(phys).map(|table| ("main".to_owned(), table))
                        .or_else(|| self.other_catalogs().into_iter().find_map(|(_, alias)| {
                            let table = self.physical_table_in(&alias, phys)?;
                            Some((alias, table))
                        }));
                    if let Some((catalog, (oid, schema_name, table_name))) = place {
                        let idx_row: rusqlite::Result<Option<(String, i64, i64)>> = self
                            .conn
                            .query_row(
                                &format!("SELECT name, is_primary_key, is_unique_constraint FROM {}.__sys_indexes WHERE object_id = ?1 AND is_unique = 1 AND is_disabled = 0 AND columns_json = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1", sqlite_ident(&catalog)),
                                params![oid, cols_joined],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                            )
                            .optional();
                        let idx_row = match idx_row {
                            Ok(row) => row,
                            Err(e) => return SqlError::internal(e.to_string()),
                        };
                        if let Some((name, pk, constraint)) = idx_row {
                            return DuplicateKey {
                                oid, schema: schema_name, table: table_name, name,
                                primary: pk != 0, constraint: constraint != 0, columns: col_names,
                            }.error(self, input);
                        }
                    }
                    return SqlError::unique_violation(format!(
                        "Violation of PRIMARY KEY or UNIQUE constraint. ({d})"
                    ));
                }
                if let Some(after) = d.strip_prefix("CHECK constraint failed:") {
                    let ck_raw = after.trim().trim_matches('"');
                    let verb = self.cold().current_dml_verb;
                    if let Some(error) = self.temp_check_violation(ck_raw, self.cold().current_dml_verb) {
                        return error;
                    }
                    let place = self.resolve_check_constraint_meta("main", ck_raw).map(|found| (db_now.clone(), found))
                        .or_else(|| self.other_catalogs().into_iter().find_map(|(name, alias)| {
                            let found = self.resolve_check_constraint_meta(&alias, ck_raw)?;
                            Some((self.instance.resolve_database_name(&name).ok().flatten().unwrap_or(name), found))
                        }));
                    if let Some((db_now, (ck_name, schema_name, table_name, col_opt))) = place {
                        let col_suffix = match col_opt {
                            Some(col) if !col.is_empty() => format!(", column '{col}'"),
                            _ => String::new(),
                        };
                        return SqlError::new(
                            547,
                            16,
                            0,
                            format!(
                                "The {verb} statement conflicted with the CHECK constraint \"{ck_name}\". The conflict occurred in database \"{db_now}\", table \"{schema_name}.{table_name}\"{col_suffix}."
                            ),
                        );
                    }
                    return SqlError::new(
                        547,
                        16,
                        0,
                        format!(
                            "The {verb} statement conflicted with the CHECK constraint \"{ck_raw}\"."
                        ),
                    );
                }
                let upper = d.to_ascii_uppercase();
                if upper.contains("FOREIGN KEY") {
                    if let Some((fk_name, schema_name, table_name, col_name, is_ref)) =
                        self.resolve_fk_constraint_meta(verb)
                    {
                        let kind = if is_ref { "REFERENCE" } else { "FOREIGN KEY" };
                        return SqlError::new(
                            547,
                            16,
                            0,
                            format!(
                                "The {verb} statement conflicted with the {kind} constraint \"{fk_name}\". The conflict occurred in database \"{db_now}\", table \"{schema_name}.{table_name}\", column '{col_name}'."
                            ),
                        );
                    }
                    return SqlError::fk_violation(format!(
                        "The statement conflicted with the FOREIGN KEY constraint. ({d})"
                    ));
                }
            }
        }
        SqlError::internal(msg)
    }

    pub(super) fn resolve_physical_table(&self, phys: &str) -> Option<(i64, String, String)> {
        self.physical_table_in("main", phys)
    }

    /// The catalogs of the other databases that the session uses.
    fn other_catalogs(&self) -> Vec<(String, String)> {
        self.attached_dbs.borrow().as_deref().map_or_else(Vec::new, |m| m.iter().map(|(name, (alias, _))| (name.clone(), alias.clone())).collect())
    }

    fn physical_table_in(&self, catalog: &str, phys: &str) -> Option<(i64, String, String)> {
        let at = sqlite_ident(catalog);
        self.conn
            .query_row(
                // SQLite constraint diagnostics omit the attached database alias.
                // Compare the entire local name and never guess between candidates.
                &format!("WITH candidates AS (
                    SELECT t.object_id, s.name AS schema_name, t.name AS table_name
                    FROM {at}.__sys_tables t JOIN {at}.__sys_schemas s ON s.schema_id = t.schema_id
                    WHERE t.physical_name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS
                       OR (t.physical_name GLOB 'fg_*.*'
                           AND substr(t.physical_name, instr(t.physical_name, '.') + 1)
                               = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS)
                    LIMIT 2
                )
                SELECT object_id, schema_name, table_name FROM candidates
                WHERE (SELECT count(*) FROM candidates) = 1"),
                params![phys],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub(super) fn resolve_physical_col_meta(
        &self,
        phys: &str,
        raw_col: &str,
    ) -> Option<(String, String, String)> {
        let (oid, schema_name, table_name) = self.resolve_physical_table(phys)?;
        let col_name: String = self
            .conn
            .query_row(
                "SELECT name FROM __sys_columns WHERE object_id = ?1 AND name = ?2 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1",
                params![oid, raw_col],
                |r| r.get(0),
            )
            .ok()
            .unwrap_or_else(|| raw_col.to_string());
        Some((schema_name, table_name, col_name))
    }

    pub(super) fn resolve_check_constraint_meta(
        &self,
        catalog: &str,
        ck_raw: &str,
    ) -> Option<(String, String, String, Option<String>)> {
        let at = sqlite_ident(catalog);
        let (ck_name, oid, col_id, ck_def): (String, i64, i64, String) = self
            .conn
            .query_row(
                &format!("SELECT name, parent_object_id, parent_column_id, definition FROM {at}.__sys_check_constraints WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS LIMIT 1"),
                params![ck_raw],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .ok()
            .flatten()
            .or_else(|| {
                let oid = self.cold().current_dml_target_oid.filter(|_| catalog == "main")?;
                self.conn
                    .query_row(
                        &format!("SELECT name, parent_object_id, parent_column_id, definition FROM {at}.__sys_check_constraints WHERE parent_object_id = ?1 LIMIT 1"),
                        params![oid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()
                    .ok()
                    .flatten()
            })?;
        let (schema_name, table_name): (String, String) = self
            .conn
            .query_row(
                &format!("SELECT s.name, t.name FROM {at}.__sys_tables t JOIN {at}.__sys_schemas s ON s.schema_id = t.schema_id WHERE t.object_id = ?1 LIMIT 1"),
                params![oid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()?;
        let col_opt = if col_id > 0 {
            self.conn
                .query_row(
                    &format!("SELECT name FROM {at}.__sys_columns WHERE object_id = ?1 AND column_id = ?2 LIMIT 1"),
                    params![oid, col_id],
                    |r| r.get::<_, String>(0),
                )
                .ok()
        } else {
            let mut stmt = self
                .conn
                .prepare(&format!("SELECT name FROM {at}.__sys_columns WHERE object_id = ?1 ORDER BY column_id"))
                .ok()?;
            let cols: Vec<String> = stmt
                .query_map(params![oid], |r| r.get::<_, String>(0))
                .ok()?
                .filter_map(|r| r.ok())
                .collect();
            let def_low = ck_def.to_ascii_lowercase();
            let matched: Vec<String> = cols
                .into_iter()
                .filter(|c| def_low.contains(&c.to_ascii_lowercase()))
                .collect();
            if matched.len() == 1 {
                Some(matched[0].clone())
            } else {
                None
            }
        };
        Some((ck_name, schema_name, table_name, col_opt))
    }

    pub(super) fn resolve_fk_constraint_meta(
        &self,
        verb: &str,
    ) -> Option<(String, String, String, String, bool)> {
        let oid = self.cold().current_dml_target_oid?;
        let is_del = verb.eq_ignore_ascii_case("DELETE");
        let (fk_name, target_oid, cols_str): (String, i64, String) = if is_del {
            self.conn
                .query_row(
                    "SELECT name, parent_object_id, parent_columns FROM __sys_fks WHERE referenced_object_id = ?1 LIMIT 1",
                    params![oid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .ok()?
        } else {
            self.conn
                .query_row(
                    "SELECT name, referenced_object_id, referenced_columns FROM __sys_fks WHERE parent_object_id = ?1 LIMIT 1",
                    params![oid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .ok()?
        };
        let (schema_name, table_name): (String, String) = self
            .conn
            .query_row(
                "SELECT s.name, t.name FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id = t.schema_id WHERE t.object_id = ?1 LIMIT 1",
                params![target_oid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()?;
        let first_col = cols_str.split(',').next().unwrap_or("").trim().to_string();
        Some((fk_name, schema_name, table_name, first_col, is_del))
    }

    pub(super) fn create_temp_table(
        &mut self,
        name: &str,
        columns: &[ColumnDef],
        constraints: &[TableConstraint],
        if_not_exists: bool,
    ) -> Result<TableMeta, SqlError> {
        if if_not_exists && let Some(existing) = self.cold().temp_tables.get(&name.name_key()) {
            return Ok(existing.clone());
        }
        if name.starts_with('#') {
            let stored = columns.iter().filter(|c| c.computed_expr.is_none() && !c.is_sparse).map(|c| &c.sql_type);
            pockettsql_binder::ddl::check_row_size(name, stored)?;
            pockettsql_binder::ddl::check_own_columns(name, columns)?;
            // The types and sequences of a user database are not in tempdb.
            if !self.current_db().same_name("tempdb") {
                if let Some(alias) = columns.iter().find_map(|c| match &c.sql_type {
                    SqlType::UserDefined(alias) if !alias.eq_ignore_ascii_case("sysname") => Some(alias),
                    _ => None,
                }) {
                    return Err(SqlError::new(2715, 16, 6, format!("Column, parameter, or variable: Cannot find data type {alias}.")));
                }
                if let Some(seq_name) = columns.iter().find_map(|c| match &c.default {
                    Some(Expr::NextValueFor { name: seq, .. })
                        if self.instance.sequence("tempdb", seq.schema_name().unwrap_or("dbo"), seq.table_name()).is_none() =>
                    {
                        Some(seq)
                    }
                    _ => None,
                }) {
                    return Err(SqlError::new(208, 16, 211, format!("Invalid object name '{}'.", seq_name.display())));
                }
            }
        }
        self.create_temp_storage(name, columns, constraints, InitialRows::Copied(&[]))
    }

    // Transition and remote result tables already contain generated values.
    pub(super) fn create_temp_snapshot(
        &mut self, name: &str, columns: &[ColumnDef],
    ) -> Result<TableMeta, SqlError> {
        self.create_temp_storage(name, columns, &[], InitialRows::Generated)
    }

    pub(super) fn create_temp_storage(
        &mut self, name: &str, columns: &[ColumnDef], constraints: &[TableConstraint], initial: InitialRows<'_>,
    ) -> Result<TableMeta, SqlError> {
        let key = name.name_key();
        if let Some(existing) = self.cold().temp_tables.get(&key) {
            let mut error = SqlError::object_already_exists(name);
            // The compiler already sees a table of an earlier batch.
            if existing.object_id.unsigned_abs() > self.cold().batch_temp_mark {
                error.state = 1;
            }
            return Err(error);
        }

        let next = self.cold().temp_counter.checked_add(1)
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| SqlError::arithmetic_overflow("temporary object id"))?;
        self.cold_mut().temp_counter += 1;
        let clean: String = name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let phys = format!("__tmp_{}_{}", self.cold().temp_counter, clean.to_ascii_lowercase());
        let named = (!matches!(initial, InitialRows::Generated))
            .then(|| TempDefinition::named(name, i64::from(-next), columns, constraints));
        pockettsql_binder::ddl::check_indexes(&ObjectName::single(name), columns, constraints)?;
        pockettsql_binder::ddl::check_column_properties(name, columns)?;
        let (columns, constraints) = named.as_ref()
            .map_or((columns, constraints), |d| (d.columns.as_slice(), d.constraints.as_slice()));
        let (ddl, types) = build_temp_table_ddl(name, &phys, columns, constraints, &self.conn)?;
        let mut pk_cols: Vec<String> = Vec::new();
        for c in constraints {
            if let TableConstraint::PrimaryKey { columns: pkc, .. } = c {
                for pc in pkc {
                    pk_cols.push(pc.name_key());
                }
            }
        }
        for col in columns {
            if col.is_primary_key && !pk_cols.contains(&col.name.name_key()) {
                pk_cols.push(col.name.name_key());
            }
        }

        let cols_meta: Vec<ColumnCatalogMeta> = columns
            .iter()
            .enumerate()
            .map(|(i, col)| {
                let (eff_ty, alias_null) = if col.computed_expr.is_some() {
                    (types[i].0.clone(), None)
                } else {
                    resolve_sql_type_alias(&self.conn, &col.sql_type)
                        .unwrap_or_else(|_| (col.sql_type.clone(), None))
                };
                let eff_nullable = col.nullable.or(alias_null);
                let is_pk = col.is_primary_key || pk_cols.contains(&col.name.name_key());
                let col_collation = if eff_ty.is_string() {
                    Some(
                        types[i].2.unwrap_or(pockettsql_types::DEFAULT_COLLATION).to_string(),
                    )
                } else {
                    None
                };
                ColumnCatalogMeta {
                    column_id: (i + 1) as i32,
                    name: col.name.clone(),
                    sql_type: eff_ty,
                    nullable: col.identity.is_none() && eff_nullable.unwrap_or(!is_pk),
                    is_identity: col.identity.is_some(),
                    identity_seed: col.identity.map(|x| x.0).unwrap_or(1),
                    identity_increment: col.identity.map(|x| x.1).unwrap_or(1),
                    is_primary_key: is_pk,
                    is_computed: col.computed_expr.is_some(),
                    default_expr: types[i].1.clone(),
                    collation_name: col_collation,
                    masking_function: col.masking_function.clone(),
                    period: match (col.is_row_start, col.is_row_end) {
                        (true, _) => Some(PeriodEnd::RowStart),
                        (_, true) => Some(PeriodEnd::RowEnd),
                        _ => None,
                    },
                    hidden: col.is_hidden,
                    rowguid: col.is_rowguid,
                    user_type: None,
                }
            })
            .collect();

        let meta = TableMeta {
            object_id: i64::from(-next),
            schema_id: 1,
            schema_name: "tempdb".into(),
            table_name: name.to_string(),
            physical_name: phys,
            filegroup: "PRIMARY".into(),
            columns: cols_meta,
            counts_identity: false,
            versioning: Default::default(),
        };
        pockettsql_binder::ddl::atomic_ddl(&self.conn, || {
            self.conn.execute_batch(&ddl).map_err(|e| self.map_sqlite_err(e))?;
            if name.starts_with('#') {
                self.ensure_temp_stats_table()?;
            }
            // Snapshot-only tables never generate new tokens. Declared and
            // SELECT INTO tables start generating them after the initial copy.
            if let InitialRows::Copied(rows) = &initial {
                pockettsql_binder::ddl::populate_new_table(&self.conn, &meta.physical_name, columns, rows)?;
            }
            if let InitialRows::Rebuilt(copy) = &initial {
                copy(self, &meta)?;
            }
            if !matches!(initial, InitialRows::Generated) {
                pockettsql_catalog::schema::install_identity_state(&self.conn, &meta)?;
            }
            for (i, col) in columns.iter().enumerate() {
                if !matches!(initial, InitialRows::Generated) && col.sql_type == SqlType::RowVersion {
                    pockettsql_catalog::schema::install_rowversion(
                        &self.conn, &meta.physical_name, &col.name, meta.storage_rowid()?, true,
                    )?;
                    if let InitialRows::Copied(rows) = &initial {
                        pockettsql_binder::ddl::seed_copied_stamps(&self.conn, true, rows, i)?;
                    }
                }
                if col.is_unique || col.is_primary_key {
                    pockettsql_binder::ddl::create_null_guard(
                        &self.conn, &meta, &format!("col_{i}"), std::slice::from_ref(&col.name), None, true,
                    )?;
                }
            }
            for (i, constraint) in constraints.iter().enumerate() {
                if let TableConstraint::Unique { columns, .. } | TableConstraint::PrimaryKey { columns, .. } = constraint {
                    pockettsql_binder::ddl::create_null_guard(
                        &self.conn, &meta, &format!("key_{i}"), columns, None, true,
                    )?;
                }
            }
            for index in named.iter().flat_map(|definition| &definition.indexes) {
                execute_create_index_on_meta(&self.conn, &meta, index, false)?;
            }
            let ignored = pockettsql_binder::ddl::declared_ignored_keys(
                columns, constraints, named.iter().flat_map(|definition| &definition.indexes));
            pockettsql_binder::ddl::install_ignored_keys(&self.conn, &meta, &ignored)
        })?;
        if key.starts_with('#') {
            let mut runtime = self.runtime.write();
            runtime.temp_object_ids.insert(key.clone(), -next);
            runtime.temp_object_names.insert(-next, name.to_owned());
        }
        if let Some(definition) = named {
            self.cold_mut().temp_definitions.insert(meta.physical_name.clone(), definition);
        }
        self.cold_mut().temp_tables.insert(key, meta.clone());
        Ok(meta)
    }

    pub(super) fn drop_single_table(
        &mut self,
        name: &ObjectName,
        if_exists: bool,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tbl = name.table_name();
        if name.parts.len() == 1 && tbl.starts_with("##") {
            if self.drop_own_global(tbl)? {
                return Ok(());
            }
            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                "tempdb",
                &self.runtime.read().login_name,
            )));
            let (_, tconn) = self.instance.open_database_connection("tempdb", rt)?;
            execute_drop_table(&tconn, name, if_exists)
        } else if name.parts.len() == 1 && tbl.starts_with('#') {
            self.drop_temp_table(tbl, if_exists)
        } else {
            let sch = name.schema_name().unwrap_or("dbo").to_string();
            let obj = tbl.to_string();
            let cmd_txt = format!("DROP TABLE {}", name.display());
            self.run_with_ddl_trigger(
                "DROP_TABLE",
                &sch,
                &obj,
                "TABLE",
                &cmd_txt,
                outputs,
                |s| {
                    let dropped_oid = if let Some(meta) = find_table(&s.conn, &sch, &obj)? {
                        if meta.versioning != Versioning::Off {
                            return Err(pockettsql_binder::ddl::refused(13552, "Drop table", &meta.full_name(&s.current_db())));
                        }
                        Some(meta.object_id)
                    } else {
                        None
                    };
                    execute_drop_table(&s.conn, name, if_exists)?;
                    if let Some(oid) = dropped_oid {
                        s.clear_table_bindings(oid)?;
                    }
                    Ok(())
                },
            )
        }
    }

    pub(super) fn drop_temp_table(&mut self, name: &str, if_exists: bool) -> Result<(), SqlError> {
        let key = name.name_key();
        if let Some(meta) = self.cold().temp_tables.get(&key).cloned() {
            self.conn
                .execute_batch(&format!(
                    "DROP TABLE IF EXISTS {}",
                    sqlite_ident(&meta.physical_name)
                ))
                .map_err(|e| self.map_sqlite_err(e))?;
            for temp_meta_tbl in ["__pql_temp_stats", "__pql_temp_index_opts"] {
                let exists: bool = self
                    .conn
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='table' AND name=?1)",
                        params![temp_meta_tbl],
                        |r| r.get(0),
                    )
                    .map_err(|e| self.map_sqlite_err(e))?;
                if exists {
                    self.conn
                        .execute(
                            &format!("DELETE FROM temp.{temp_meta_tbl} WHERE physical = ?1"),
                            params![&meta.physical_name],
                        )
                        .map_err(|e| self.map_sqlite_err(e))?;
                }
            }
            if self.transaction.storage_active() && key.starts_with('#') {
                self.cold_mut().dropped_temps.insert(meta.physical_name.clone(), meta);
            }
            self.cold_mut().temp_tables.remove(&key);
            if key.starts_with('#') {
                self.runtime.write().temp_object_ids.remove(&key);
            }
            Ok(())
        } else if if_exists {
            Ok(())
        } else {
            Err(SqlError::invalid_object(name))
        }
    }

    pub(super) fn cleanup_table_vars(&mut self) {
        let at_keys: Vec<String> = self
            .cold()
            .temp_tables
            .keys()
            .filter(|k| k.starts_with('@'))
            .cloned()
            .collect();
        for k in at_keys {
            if let Some(meta) = self.cold_mut().temp_tables.remove(&k) {
                let _ = self.conn.execute_batch(&format!(
                    "DROP TABLE IF EXISTS {}",
                    sqlite_ident(&meta.physical_name)
                ));
                // A rollback brings back a table that was made before the
                // transaction of SQLite began. The next session on this
                // connection would use the same name.
                if self.transaction.storage_active() {
                    self.cold_mut().retired_temp_storage.push(meta.physical_name);
                }
            }
        }
    }

    pub(super) fn sync_runtime_set_options(&self) {
        let mut rt = self.runtime.write();
        rt.datefirst = self.datefirst;
        rt.dateformat = self.cold().dateformat.clone();
        rt.language = self.cold().language.clone();
        pockettsql_types::language::Language::change(&self.cold().language);
        rt.arithabort = self.arithabort;
        rt.arithignore = self.arithignore;
        rt.ansi_warnings = self.ansi_warnings;
        rt.ansi_nulls = self.ansi_nulls;
        rt.ansi_padding = self.ansi_padding;
        rt.concat_null_yields_null = self.concat_null_yields_null;
        rt.quoted_identifier = self.quoted_identifier;
        rt.numeric_roundabort = self.numeric_roundabort;
        rt.textsize = self.textsize;
        rt.context_info = self.cold().context_info.clone();
        rt.isolation_level = match self.isolation_level {
            IsolationLevel::ReadUncommitted => 1,
            IsolationLevel::ReadCommitted | IsolationLevel::ReadCommittedSnapshot => 2,
            IsolationLevel::RepeatableRead => 3,
            IsolationLevel::Serializable => 4,
            IsolationLevel::Snapshot => 5,
        };
        rt.lock_timeout_ms = self.lock_timeout_ms;
        rt.deadlock_priority = self.deadlock_priority;
        rt.row_count = self.rowcount as i64;
        rt.prev_error = self.last_error;
        rt.ansi_null_dflt_on = self.ansi_null_dflt_on;
        rt.ansi_defaults = self.ansi_warnings
            && self.ansi_nulls
            && self.ansi_padding
            && self.ansi_null_dflt_on
            && !self.quoted_identifier
            && self.implicit_transactions;
        rt.options_bitmask = self.options_bitmask();
    }

    pub(super) fn sync_cursor_status(&self) {
        let mut map = HashMap::new();
        for (name, c) in &self.cold().cursors {
            map.insert(("local".to_string(), name.clone()), c.status());
        }
        for (name, c) in &self.cold().global_cursors {
            map.insert(("global".to_string(), name.clone()), c.status());
        }
        for (name, opt_c) in &self.cold().cursor_vars {
            let code = match opt_c {
                None => -2,
                Some(c) => c.status(),
            };
            map.insert(("variable".to_string(), format!("@{name}")), code);
            map.insert(("variable".to_string(), name.clone()), code);
        }
        self.runtime.write().cursor_status = map;
    }

    pub(super) fn has_nondefault_planner_set_options(&self) -> bool {
        !self.ansi_nulls
            || !self.concat_null_yields_null
            || !self.quoted_identifier
            || self.arithignore
            || !self.ansi_warnings
            || self.rowcount_limit > 0
    }

    pub(super) fn options_bitmask(&self) -> i32 {
        let mut mask = 0i32;
        if self.implicit_transactions {
            mask |= 2;
        }
        if self.cursor_close_on_commit {
            mask |= 4;
        }
        if self.ansi_warnings {
            mask |= 8;
        }
        if self.ansi_padding {
            mask |= 16;
        }
        if self.ansi_nulls {
            mask |= 32;
        }
        if self.arithabort {
            mask |= 64;
        }
        if self.arithignore {
            mask |= 128;
        }
        if self.quoted_identifier {
            mask |= 256;
        }
        if self.nocount {
            mask |= 512;
        }
        if self.ansi_null_dflt_on {
            mask |= 1024;
        }
        if self.concat_null_yields_null {
            mask |= 4096;
        }
        if self.numeric_roundabort {
            mask |= 8192;
        }
        if self.xact_abort {
            mask |= 16384;
        }
        mask
    }

    pub(super) fn snapshot_table_vars(&self) -> Result<super::transaction::temp_copy::TempCopy, SqlError> {
        let kept = self.cold().temp_tables.iter().filter_map(|(key, meta)| {
            // After ROLLBACK a trigger finds these empty, but they exist.
            let transition = key == "inserted" || key == "deleted";
            (key.starts_with('@') || transition).then(|| (meta.physical_name.clone(), !transition))
        });
        super::transaction::temp_copy::TempCopy::of(&self.conn, kept).map_err(|e| self.map_sqlite_err(e))
    }

    pub(super) fn restore_table_vars(&self, copy: super::transaction::temp_copy::TempCopy) -> Result<(), SqlError> {
        copy.restore(&self.conn).map_err(|e| self.map_sqlite_err(e))
    }

    /// SQLite restores temporary storage on ROLLBACK TO as well as ROLLBACK.
    /// Match by physical identity because a new table may reuse the same name.
    pub(super) fn reconcile_temp_tables(&mut self) -> Result<(), SqlError> {
        if self.cold().dropped_temps.is_empty() && self.cold().temp_tables.is_empty() {
            return Ok(());
        }
        let physical = self.temp_storage_names().map_err(|e| self.map_sqlite_err(e))?;
        if let Some(c) = self.cold.as_deref_mut() {
            c.temp_tables.retain(|key, meta| key.starts_with('@') || physical.contains(&meta.physical_name));
            for (phys, meta) in &c.dropped_temps {
                if physical.contains(phys) {
                    c.temp_tables.insert(meta.table_name.name_key(), meta.clone());
                }
            }
        }
        let mut rt = self.runtime.write();
        rt.temp_object_ids.clear();
        for (name, meta) in &self.cold().temp_tables {
            if name.starts_with('#') {
                let id = i32::try_from(meta.object_id)
                    .map_err(|_| SqlError::arithmetic_overflow("temporary object id"))?;
                rt.temp_object_ids.insert(name.clone(), id);
            }
        }
        Ok(())
    }


    #[inline(never)]
    pub(super) fn exec_crypto_or_approle_stmt(
        &mut self,
        stmt: &Stmt,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        match stmt {
            Stmt::CreateSymmetricKey {
                name,
                algorithm,
                encryptor_cert,
                password,
            } => {
                pockettsql_catalog::tde::create_symmetric_key(
                    &self.conn,
                    name,
                    algorithm,
                    encryptor_cert.as_deref(),
                    password.as_deref(),
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::OpenSymmetricKey {
                name,
                decryptor_cert,
                password,
            } => {
                let (guid, key) = pockettsql_catalog::tde::open_symmetric_key(
                    &self.conn,
                    name,
                    decryptor_cert.as_deref(),
                    password.as_deref(),
                )?;
                self.runtime.write().open_symmetric_keys.insert(guid, key);
                Ok(FlowSignal::None)
            }
            Stmt::CloseSymmetricKey { name } => {
                match name {
                    None => self.runtime.write().open_symmetric_keys.clear(),
                    Some(kname) => {
                        let guid_opt: Option<Vec<u8>> = self
                            .conn
                            .query_row(
                                "SELECT key_guid FROM __sys_symmetric_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                                params![kname],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(|e| self.map_sqlite_err(e))?;
                        if let Some(gv) = guid_opt
                            && gv.len() == 16
                        {
                            let mut g = [0u8; 16];
                            g.copy_from_slice(&gv);
                            self.runtime.write().open_symmetric_keys.remove(&g);
                        }
                    }
                }
                Ok(FlowSignal::None)
            }
            Stmt::DropSymmetricKey { name, if_exists } => {
                let guid_opt: Option<Vec<u8>> = self
                    .conn
                    .query_row(
                        "SELECT key_guid FROM __sys_symmetric_keys WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                        params![name],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| self.map_sqlite_err(e))?;
                pockettsql_catalog::tde::drop_symmetric_key(&self.conn, name, *if_exists)?;
                if let Some(gv) = guid_opt
                    && gv.len() == 16
                {
                    let mut g = [0u8; 16];
                    g.copy_from_slice(&gv);
                    self.runtime.write().open_symmetric_keys.remove(&g);
                }
                Ok(FlowSignal::None)
            }
            Stmt::CreateAsymmetricKey {
                name,
                algorithm,
                password,
            } => {
                pockettsql_catalog::tde::create_asymmetric_key(
                    &self.conn,
                    name,
                    algorithm,
                    password.as_deref(),
                )?;
                Ok(FlowSignal::None)
            }
            Stmt::DropAsymmetricKey { name, if_exists } => {
                pockettsql_catalog::tde::drop_asymmetric_key(&self.conn, name, *if_exists)?;
                Ok(FlowSignal::None)
            }
            Stmt::CreateApplicationRole {
                name,
                password,
                default_schema,
            } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_create_application_role(
                    &self.conn,
                    name,
                    password,
                    default_schema.as_deref(),
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::AlterApplicationRole {
                name,
                new_name,
                password,
                default_schema,
            } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_alter_application_role(
                    &self.conn,
                    name,
                    new_name.as_deref(),
                    password.as_deref(),
                    default_schema.as_deref(),
                )?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            Stmt::DropApplicationRole { name, if_exists } => {
                crate::security::check_security_admin(
                    &self.conn,
                    self.current_user_name(),
                    self.is_current_principal_sysadmin(),
                )?;
                crate::security::exec_drop_application_role(&self.conn, name, *if_exists)?;
                outputs.push(ExecOutput::Done);
                Ok(FlowSignal::None)
            }
            _ => Ok(FlowSignal::None),
        }
    }

    pub(crate) fn current_user_name(&self) -> &str {
        self.cold().user_stack.last().map(|s| s.as_str()).unwrap_or("dbo")
    }

    pub(super) fn collect_xml_vars(&self) -> HashMap<String, String> {
        self.cold().vars
            .iter()
            .filter(|(_, (_, v))| !v.is_null())
            .map(|(k, (_, v))| (k.clone(), v.to_display_string()))
            .collect()
    }

    pub(super) fn has_any_disabled_clustered_cached(&self) -> bool {
        if self.transaction.schema_changed() {
            return self
                .conn
                .prepare_cached(
                    "SELECT 1 FROM __sys_indexes WHERE COALESCE(is_clustered,is_primary_key) = 1 AND is_disabled = 1 LIMIT 1",
                )
                .and_then(|mut s| s.exists([]))
                .unwrap_or(false);
        }
        let cur_ver = self.db_schema_ver.load(Ordering::Acquire);
        self.catalog_cache.sync_ver(cur_ver);
        {
            let guard = self.catalog_cache.inner.read();
            if let Some(flag) = guard.has_any_disabled_clustered {
                return flag;
            }
        }
        let val = self
            .conn
            .prepare_cached(
                "SELECT 1 FROM __sys_indexes WHERE COALESCE(is_clustered,is_primary_key) = 1 AND is_disabled = 1 LIMIT 1",
            )
            .and_then(|mut s| s.exists([]))
            .unwrap_or(false);
        let mut guard = self.catalog_cache.inner.write();
        if guard.schema_ver == cur_ver {
            guard.has_any_disabled_clustered = Some(val);
        }
        val
    }

    pub(super) fn has_disabled_clustered_index(&self, object_id: i64) -> bool {
        if !self.has_any_disabled_clustered_cached() {
            return false;
        }
        self.conn
            .prepare_cached(
                "SELECT 1 FROM __sys_indexes WHERE object_id = ?1 AND COALESCE(is_clustered,is_primary_key) = 1 AND is_disabled = 1 LIMIT 1",
            )
            .and_then(|mut s| s.exists(params![object_id]))
            .unwrap_or(false)
    }

    pub(super) fn check_table_clustered_index_enabled(
        &self,
        object_id: i64,
        display_name: &str,
    ) -> Result<(), SqlError> {
        if !self.has_any_disabled_clustered_cached() {
            return Ok(());
        }
        let disabled_idx: Option<String> = self
            .conn
            .prepare_cached(
                "SELECT name FROM __sys_indexes WHERE object_id = ?1 AND COALESCE(is_clustered,is_primary_key) = 1 AND is_disabled = 1 LIMIT 1",
            )
            .map_err(|e| SqlError::internal(e.to_string()))?
            .query_row(params![object_id], |r| r.get(0))
            .optional()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        if let Some(idx_name) = disabled_idx {
            let display_name = display_name.rsplit('.').next().unwrap_or(display_name);
            return Err(SqlError::new(
                8655,
                16,
                1,
                format!(
                    "The query processor is unable to produce a plan because the index '{idx_name}' on table or view '{display_name}' is disabled."
                ),
            ));
        }
        Ok(())
    }

    pub(super) fn check_select_disabled_clustered_indexes(&self, sel: &SelectStmt) -> Result<(), SqlError> {
        if !self.has_any_disabled_clustered_cached() {
            return Ok(());
        }
        for name in sel.table_references() {
            if is_temp_or_var_obj(name) {
                continue;
            }
            let schema = name.schema_name().unwrap_or("dbo");
            if let Some(tm) = self.find_table_cached(schema, name.table_name())? {
                self.check_table_clustered_index_enabled(tm.object_id, &name.display())?;
            }
        }
        Ok(())
    }

    pub(super) fn exec_alter_index(
        &mut self,
        index_name: Option<&str>,
        table: &ObjectName,
        action: AlterIndexAction,
        ignore_dup_key: Option<bool>,
    ) -> Result<Vec<ExecOutput>, SqlError> {
        if is_temp_or_var_obj(table) {
            let meta = self.resolve_user_table(table).map_err(|e| ddl_target_error(e, table, 9))?;
            self.alter_temp_index(&meta, index_name, action, ignore_dup_key)?;
            return Ok(Vec::new());
        }
        let mut warnings = Vec::new();
        pockettsql_binder::ddl::atomic_ddl(&self.conn, || {
            self.alter_index_inner(index_name, table, action, ignore_dup_key, &mut warnings)
        })?;
        Ok(warnings)
    }

    fn alter_index_inner(
        &self,
        index_name: Option<&str>,
        table: &ObjectName,
        action: AlterIndexAction,
        ignore_dup_key: Option<bool>,
        warnings: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let tm = self.resolve_user_table(table).map_err(|e| ddl_target_error(e, table, 9))?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT index_id, name, is_unique, is_disabled, columns_json, filter_definition, is_unique_constraint, is_primary_key, COALESCE(is_clustered,is_primary_key), kind IS NULL FROM __sys_indexes WHERE object_id = ?1 ORDER BY index_id",
            )
            .map_err(|e| SqlError::internal(e.to_string()))?;
        let all_idxs: Vec<_> = stmt
            .query_map(params![tm.object_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)? != 0,
                    r.get::<_, i64>(3)? != 0,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, i64>(6)? != 0,
                    r.get::<_, bool>(7)?,
                    r.get::<_, bool>(8)?,
                    r.get::<_, bool>(9)?,
                ))
            })
            .map_err(|e| SqlError::internal(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| SqlError::internal(e.to_string()))?;
        drop(stmt);

        // The other indexes depend on the clustered one.
        let whole = action == AlterIndexAction::Disable && all_idxs.iter()
            .any(|(_, nm, .., clustered, _)| *clustered && index_name.is_none_or(|target| nm.same_name(target)));
        let matching: Vec<_> = all_idxs
            .into_iter()
            .filter(|(_, nm, ..)| whole || index_name.is_none_or(|target| nm.same_name(target)))
            .collect();
        if index_name.is_some() && matching.is_empty() {
            return Err(SqlError::new(2727, 11, 1, format!("Cannot find index '{}'.", index_name.unwrap_or(""))));
        }

        if matches!(action, AlterIndexAction::Set) {
            for (_, nm, _, is_disabled, ..) in &matching {
                if *is_disabled {
                    return Err(SqlError::new(
                        1973,
                        16,
                        1,
                        format!(
                            "Cannot perform the specified operation on disabled index '{nm}' on table '{}'.",
                            table.display()
                        ),
                    ));
                }
            }
        }
        if let Some(ignore) = ignore_dup_key {
            for (id, name, unique, _, _, _, constraint, primary, _, _) in &matching {
                if *constraint || *primary {
                    return Err(SqlError::new(1979, 16, 1, format!(
                        "Cannot use index option ignore_dup_key to alter index '{name}' as it enforces a primary or unique constraint.")));
                }
                if ignore && !unique {
                    return Err(SqlError::new(1915, 16, 1, format!(
                        "Cannot alter a non-unique index with ignore_dup_key index option. Index '{name}' is non-unique.")));
                }
                self.conn.execute("UPDATE __sys_indexes SET ignore_dup_key=?3 WHERE object_id=?1 AND index_id=?2",
                    params![tm.object_id, id, ignore]).map_err(|e| self.map_sqlite_err(e))?;
            }
        }
        for (idx_id, nm, is_unique, is_disabled, cols_json, filter_def, constraint, primary, clustered, stored) in matching {
            let idx_phys = format!("{}__{}", tm.physical_name, nm.to_ascii_lowercase());
            let (idx_qual, tbl_bare) = match tm.physical_name.split_once('.') {
                Some((sch_alias, bare)) => (
                    format!("{}.{}", sqlite_ident(sch_alias), sqlite_ident(&idx_phys)),
                    sqlite_ident(bare),
                ),
                None => (sqlite_ident(&idx_phys), sqlite_ident(&tm.physical_name)),
            };
            if is_unique && !is_disabled && matches!(action, AlterIndexAction::Disable) {
                for (i, (key, child)) in pockettsql_binder::ddl::disable_references(&self.conn, tm.object_id, idx_id)?.into_iter().enumerate() {
                    warnings.push(ExecOutput::info(1992, 0, if i == 0 { 1 } else { 2 }, format!(
                        "Warning: Foreign key '{key}' on table '{child}' referencing table '{}' was disabled as a result of disabling the index '{nm}'.",
                        tm.table_name)));
                }
            }
            if whole && !clustered && !is_disabled {
                warnings.push(ExecOutput::info(3750, 0, 1, format!(
                    "Warning: Index '{nm}' on table '{}' was disabled as a result of disabling the clustered index on the table.",
                    tm.table_name)));
            }
            if (primary || constraint) && !clustered {
                match action {
                    AlterIndexAction::Disable if !is_disabled => pockettsql_binder::ddl::disable_key(&self.conn, &tm, &nm, primary)?,
                    AlterIndexAction::Rebuild if is_disabled => pockettsql_binder::ddl::enable_key(&self.conn, &tm, &nm, idx_id, primary)?,
                    _ => {}
                }
            }
            if is_unique && !constraint && !clustered && !primary && matches!(action, AlterIndexAction::Disable | AlterIndexAction::Rebuild) {
                pockettsql_binder::ddl::remove_null_guard(&self.conn, &tm, &nm, false)?;
            }
            match action {
                AlterIndexAction::Disable => {
                    self.conn
                        .execute(
                            "UPDATE __sys_indexes SET is_disabled = 1 WHERE object_id = ?1 AND index_id = ?2",
                            params![tm.object_id, idx_id],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                    if !clustered && !primary && !constraint {
                        self.conn
                            .execute_batch(&format!("DROP INDEX IF EXISTS {idx_qual}"))
                            .map_err(|e| SqlError::internal(e.to_string()))?;
                    }
                }
                AlterIndexAction::Rebuild => {
                    if !clustered && !primary && !constraint && stored {
                        self.conn
                            .execute_batch(&format!("DROP INDEX IF EXISTS {idx_qual}"))
                            .map_err(|e| SqlError::internal(e.to_string()))?;
                        let mut ic_stmt = self
                            .conn
                            .prepare(
                                r#"
                                SELECT c.name, ic.is_descending_key, ic.is_included_column
                                FROM __sys_index_columns ic
                                JOIN __sys_columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
                                WHERE ic.object_id = ?1 AND ic.index_id = ?2
                                ORDER BY ic.is_included_column ASC, ic.key_ordinal ASC, ic.index_column_id ASC
                                "#,
                            )
                            .map_err(|e| SqlError::internal(e.to_string()))?;
                        let ic_cols: Vec<(String, bool, bool)> = ic_stmt
                            .query_map(params![tm.object_id, idx_id], |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, i64>(1)? != 0,
                                    r.get::<_, i64>(2)? != 0,
                                ))
                            })
                            .map_err(|e| SqlError::internal(e.to_string()))?
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|e| SqlError::internal(e.to_string()))?;
                        let guard_keys: Vec<_> = ic_cols.iter().filter(|(_, _, inc)| !inc)
                            .map(|(name, _, _)| name.clone()).collect();
                        let mut col_exprs: Vec<String> = Vec::new();
                        if !ic_cols.is_empty() {
                            let mut key_names = Vec::new();
                            for (cname, is_desc, is_inc) in ic_cols {
                                if !is_inc {
                                    let dir = if is_desc { "DESC" } else { "ASC" };
                                    col_exprs.push(format!("{} {dir}", sqlite_ident(&cname)));
                                    key_names.push(cname);
                                } else if !is_unique
                                    && !key_names.iter().any(|k| k.same_name(&cname))
                                {
                                    col_exprs.push(format!("{} ASC", sqlite_ident(&cname)));
                                }
                            }
                        } else {
                            let parsed_cols: Vec<String> = if cols_json.trim().starts_with('[') {
                                serde_json::from_str(&cols_json).unwrap_or_default()
                            } else {
                                cols_json
                                    .split(',')
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| !s.is_empty())
                                    .collect()
                            };
                            for cname in parsed_cols {
                                col_exprs.push(format!("{} ASC", sqlite_ident(&cname)));
                            }
                        }
                        if !col_exprs.is_empty() {
                            let uniq = if is_unique { "UNIQUE " } else { "" };
                            let where_sql = filter_def
                                .as_deref()
                                .filter(|w| !w.trim().is_empty())
                                .map(|w| format!(" WHERE {w}"))
                                .unwrap_or_default();
                            let sql = format!(
                                "CREATE {uniq}INDEX {idx_qual} ON {tbl_bare} ({}){where_sql}",
                                col_exprs.join(", ")
                            );
                            if let Err(e) = self.conn.execute_batch(&sql) {
                                if matches!(
                                    e,
                                    rusqlite::Error::SqliteFailure(
                                        rusqlite::ffi::Error {
                                            code: rusqlite::ErrorCode::ConstraintViolation,
                                            ..
                                        },
                                        _
                                    )
                                ) {
                                    return Err(pockettsql_binder::ddl::duplicate_index_key(&self.conn, &tm, &nm, idx_id, filter_def.as_deref()));
                                }
                                return Err(self.map_sqlite_err(e));
                            }
                            if is_unique && !constraint {
                                pockettsql_binder::ddl::create_null_guard(&self.conn, &tm, &nm, &guard_keys, filter_def.as_deref(), false)?;
                            }
                        }
                    }
                    self.conn
                        .execute(
                            "UPDATE __sys_indexes SET is_disabled = 0 WHERE object_id = ?1 AND index_id = ?2",
                            params![tm.object_id, idx_id],
                        )
                        .map_err(|e| SqlError::internal(e.to_string()))?;
                }
                AlterIndexAction::Set => {}
                AlterIndexAction::Reorganize => {
                    if is_disabled && index_name.is_some() {
                        return Err(SqlError::new(
                            2552,
                            16,
                            1,
                            format!(
                                "The index '{nm}' on table '{}' cannot be reorganized because it is disabled.",
                                table.display()
                            ),
                        ));
                    }
                    let _ = self.conn.execute_batch("PRAGMA optimize;");
                }
            }
        }
        pockettsql_binder::ddl::refresh_ignored_keys(&self.conn, &tm)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_with_ddl_trigger<F>(
        &mut self,
        event_type: &str,
        schema_name: &str,
        object_name: &str,
        object_type: &str,
        tsql_cmd: &str,
        outputs: &mut Vec<ExecOutput>,
        ddl_op: F,
    ) -> Result<(), SqlError>
    where
        F: FnOnce(&mut Self) -> Result<(), SqlError>,
    {
        if self.cold().in_ddl_trigger {
            return ddl_op(self);
        }
        let db_trigs = find_ddl_triggers(&self.conn, 0)?;
        let srv_trigs = {
            let cur_db = self.current_db();
            if cur_db.eq_ignore_ascii_case("master") {
                find_ddl_triggers(&self.conn, 100)?
            } else {
                let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(
                    "master",
                    &self.runtime.read().login_name,
                )));
                let (_, mconn) = self.instance.open_database_connection("master", rt)?;
                find_ddl_triggers(&mconn, 100)?
            }
        };
        let matching: Vec<_> = db_trigs
            .into_iter()
            .chain(srv_trigs)
            .filter(|t| !t.is_disabled && ddl_event_matches(&t.ddl_events, event_type))
            .collect();
        if matching.is_empty() {
            return ddl_op(self);
        }

        let start = outputs.len();
        let result = self.with_statement_boundary(false, |session| {
            ddl_op(session)?;
            let xml = build_eventdata_xml(
                event_type,
                schema_name,
                object_name,
                object_type,
                tsql_cmd,
                session.session_id as u32,
                &session.current_db(),
                &session.runtime.read().login_name,
                session.current_user_name(),
            );
            let prev_in_ddl = session.cold().in_ddl_trigger;
            let prev_rb = session.cold().ddl_trigger_rolled_back;
            let prev_eventdata = session.runtime.read().eventdata_xml.clone();
            session.runtime.write().eventdata_xml = Some(xml);
            {
                let c = session.cold_mut();
                c.in_ddl_trigger = true;
                c.ddl_trigger_rolled_back = false;
                c.trigger_depth += 1;
                c.nestlevel += 1;
            }

            let mut trig_res: Result<(), SqlError> = Ok(());
            for trig in matching {
                if let Ok(parsed) = parse_batch(&trig.definition)
                    && let Some(Stmt::CreateTrigger(ct)) = parsed.statements.first()
                {
                    let res = session.enter_module_users(trig.object_id, ct.execute_as.as_ref()).and_then(|users| {
                        let mut inner_res = Ok(());
                        for st in &ct.body {
                            match session.exec_stmt(st, outputs) {
                                Ok(FlowSignal::Return(_)) | Ok(FlowSignal::None) => {}
                                Ok(_) => {}
                                Err(err) => {
                                    inner_res = Err(err);
                                    break;
                                }
                            }
                            if session.cold().ddl_trigger_rolled_back {
                                break;
                            }
                        }
                        session.leave_module_users(users);
                        inner_res
                    });
                    if let Err(err) = res {
                        trig_res = Err(err);
                    }
                }
                if trig_res.is_err() || session.cold().ddl_trigger_rolled_back {
                    break;
                }
            }

            let was_rb = {
                let c = session.cold_mut();
                c.trigger_depth -= 1;
                c.nestlevel -= 1;
                c.in_ddl_trigger = prev_in_ddl;
                let was_rb = c.ddl_trigger_rolled_back;
                c.ddl_trigger_rolled_back = prev_rb;
                was_rb
            };
            session.runtime.write().eventdata_xml = prev_eventdata;

            if was_rb || trig_res.is_err() {
                return match trig_res {
                    Err(e) => Err(e),
                    Ok(()) => Err(SqlError::new(
                        3609,
                        16,
                        1,
                        "The transaction ended in the trigger. The batch has been aborted.",
                    )),
                };
            }

            Ok(())
        });
        if result.is_err() {
            outputs.truncate(start);
            self.invalidate_db_schema();
        }
        result
    }
}


pub(super) fn ddl_event_matches(configured: &[String], event_type: &str) -> bool {
    let ev = event_type.to_ascii_uppercase();
    for raw in configured {
        let g = raw.trim().to_ascii_uppercase();
        if g == ev || g == "DDL_EVENTS" || g == "DDL_DATABASE_LEVEL_EVENTS" || g == "DDL_SERVER_LEVEL_EVENTS" {
            return true;
        }
        let matched = match g.as_str() {
            "DDL_TABLE_VIEW_EVENTS" => matches!(
                ev.as_str(),
                "CREATE_TABLE"
                    | "ALTER_TABLE"
                    | "DROP_TABLE"
                    | "CREATE_VIEW"
                    | "ALTER_VIEW"
                    | "DROP_VIEW"
            ),
            "DDL_TABLE_EVENTS" => {
                matches!(ev.as_str(), "CREATE_TABLE" | "ALTER_TABLE" | "DROP_TABLE")
            }
            "DDL_VIEW_EVENTS" => matches!(ev.as_str(), "CREATE_VIEW" | "ALTER_VIEW" | "DROP_VIEW"),
            "DDL_INDEX_EVENTS" => {
                matches!(ev.as_str(), "CREATE_INDEX" | "ALTER_INDEX" | "DROP_INDEX")
            }
            "DDL_PROCEDURE_EVENTS" => matches!(
                ev.as_str(),
                "CREATE_PROCEDURE" | "ALTER_PROCEDURE" | "DROP_PROCEDURE"
            ),
            "DDL_FUNCTION_EVENTS" => matches!(
                ev.as_str(),
                "CREATE_FUNCTION" | "ALTER_FUNCTION" | "DROP_FUNCTION"
            ),
            "DDL_TRIGGER_EVENTS" => matches!(
                ev.as_str(),
                "CREATE_TRIGGER" | "ALTER_TRIGGER" | "DROP_TRIGGER"
            ),
            "DDL_PROGRAMMING_EVENTS" => matches!(
                ev.as_str(),
                "CREATE_PROCEDURE"
                    | "ALTER_PROCEDURE"
                    | "DROP_PROCEDURE"
                    | "CREATE_FUNCTION"
                    | "ALTER_FUNCTION"
                    | "DROP_FUNCTION"
                    | "CREATE_TRIGGER"
                    | "ALTER_TRIGGER"
                    | "DROP_TRIGGER"
            ),
            _ => false,
        };
        if matched {
            return true;
        }
    }
    false
}

use pockettsql_types::xml_escape_text;

#[allow(clippy::too_many_arguments)]
pub(super) fn build_eventdata_xml(
    event_type: &str,
    schema_name: &str,
    object_name: &str,
    object_type: &str,
    tsql_cmd: &str,
    spid: u32,
    db_name: &str,
    login_name: &str,
    user_name: &str,
) -> String {
    let post_time = chrono::Utc::now()
        .naive_utc()
        .format("%Y-%m-%dT%H:%M:%S%.3f")
        .to_string();
    format!(
        "<EVENT_INSTANCE><EventType>{}</EventType><PostTime>{}</PostTime><SPID>{}</SPID><ServerName>pockettsql</ServerName><LoginName>{}</LoginName><UserName>{}</UserName><DatabaseName>{}</DatabaseName><SchemaName>{}</SchemaName><ObjectName>{}</ObjectName><ObjectType>{}</ObjectType><TSQLCommand><SetOptions ANSI_NULLS=\"ON\" /><CommandText>{}</CommandText></TSQLCommand></EVENT_INSTANCE>",
        xml_escape_text(event_type),
        post_time,
        spid,
        xml_escape_text(login_name),
        xml_escape_text(user_name),
        xml_escape_text(db_name),
        xml_escape_text(schema_name),
        xml_escape_text(object_name),
        xml_escape_text(object_type),
        xml_escape_text(tsql_cmd),
    )
}

#[cfg(test)]
#[test]
fn rolled_back_table_variables_stay_out_of_the_database() {
    let engine = crate::Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    let tables = |session: &Session| session.conn.query_row(
        "SELECT COUNT(*) FROM main.sqlite_master", [], |row| row.get::<_, i64>(0)).unwrap();
    session.execute_batch("CREATE TABLE dbo.kept(a int)").unwrap();
    let before = tables(&session);
    let outputs = session.execute_batch(
        "DECLARE @t TABLE(a int PRIMARY KEY, b int UNIQUE); BEGIN TRAN; INSERT dbo.kept VALUES(1); \
         INSERT @t VALUES(1,2); ROLLBACK; INSERT @t VALUES(3,4); SELECT COUNT(*) FROM @t").unwrap();
    let rows = outputs.iter().find_map(|output| match output {
        ExecOutput::ResultSet(set) => Some(set.rows.clone()),
        _ => None,
    }).unwrap();
    assert_eq!(rows[0][0].as_i64().unwrap(), Some(2));
    assert_eq!(tables(&session), before);
}

/// ALTER INDEX and the statistics statements have their own number for a
/// table that does not exist.
fn ddl_target_error(error: SqlError, table: &ObjectName, state: u8) -> SqlError {
    if error.number == 208 { SqlError::missing_ddl_target(&table.display(), state) } else { error }
}
