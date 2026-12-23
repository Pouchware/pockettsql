//! Observe the candidate row after assignment conversion, without evaluating
//! a source query, sequence or UPDATE expression a second time.
use pockettsql_types::collation::Name;
use super::*;
use pockettsql_catalog::functions::WriteCandidate;
use pockettsql_parser::{InsertSource, InsertStmt, TopClause};

type CandidateColumns = Vec<(String, SqlType)>;

impl Session {
    // A projection can only recover supplied values. Defaults, implicit
    // NULLs and computed keys must be observed after storage assignment.
    pub(super) fn insert_needs_observer(
        &self,
        table: &TableMeta,
        ins: &InsertStmt,
    ) -> Result<bool, SqlError> {
        if !pockettsql_binder::binder::simple_insert_operands(ins) {
            return Ok(true);
        }
        let omitted = |c: &pockettsql_catalog::ColumnCatalogMeta| {
            if ins.columns.is_empty() {
                c.is_computed || c.sql_type == SqlType::RowVersion
            } else {
                !ins.columns.iter().any(|n| n.same_name(&c.name))
            }
        };
        self.omitted_key_needs_observer(table, omitted)
    }

    pub(super) fn omitted_key_needs_observer(
        &self,
        table: &TableMeta,
        omitted: impl Fn(&pockettsql_catalog::ColumnCatalogMeta) -> bool,
    ) -> Result<bool, SqlError> {
        let mut missing = table.columns.iter().filter(|c| !c.is_identity && omitted(c)).peekable();
        if missing.peek().is_none() {
            return Ok(false);
        }
        Ok(self.candidate_columns(table, None)?.is_some_and(|keys| {
            missing.any(|c| keys.iter().any(|(name, _)| name == &c.name))
        }))
    }

    /// Run an INSERT that skips the rows that repeat a key with
    /// IGNORE_DUP_KEY, and tell the client if there were any.
    pub(super) fn skipping_duplicates(
        &mut self,
        outputs: &mut Vec<ExecOutput>,
        insert: impl FnOnce(&mut Self, &mut Vec<ExecOutput>) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        let swap = |s: &Self, ignore, ignored| {
            let mut rt = s.runtime.write();
            (std::mem::replace(&mut rt.ignore_duplicates, ignore), std::mem::replace(&mut rt.duplicates_ignored, ignored))
        };
        let (ignore, ignored) = swap(self, true, 0);
        let first = outputs.len();
        let result = insert(self, outputs);
        let (_, skipped) = swap(self, ignore, ignored);
        if skipped > 0 && result.is_ok() {
            // The message comes before the row count of the statement.
            let counted = outputs.len() > first && matches!(outputs.last(), Some(ExecOutput::RowCount { is_select: false, .. }));
            let at = outputs.len() - usize::from(counted);
            outputs.insert(at, ExecOutput::info(3604, 0, 0, "Duplicate key was ignored."));
        }
        result
    }

    pub(super) fn guarded_insert(
        &mut self,
        ins: &InsertStmt,
        target: Option<&TableMeta>,
        allocate: bool,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let mut attempts = Some(0);
        let result = self.observed_insert(ins, target, allocate, &mut attempts, outputs);
        let Err(mut error) = result else { return Ok(()) };
        let table = match target {
            Some(table) if ins.table.db_name().is_none() => Some(table.clone()),
            Some(_) => None,
            None => self.temp_tables.get(&ins.table.table_name().name_key()).cloned(),
        };
        if let (Some(table), Some(attempts)) = (table, attempts)
            && fails_on_a_row(&error)
            && !ins.columns.iter().any(|name| table.columns.iter().any(|c| c.is_identity && c.name.same_name(name)))
            && (table.columns.iter().any(|c| c.is_identity) || !stops_at_constraint(&error) && self.has_foreign_key(&table)?)
        {
            // A foreign key breaks in a row before the one that stopped the write.
            let refers = error.number == 547 && error.message.contains("FOREIGN KEY");
            let attempts = if attempts == 0 || refers || !stops_at_constraint(&error) && self.has_foreign_key(&table)? {
                let (count, first) = self.rows_until_error(ins, &table)?;
                // The server checks each row completely before the next one.
                if let Some(first) = first { error = first }
                count
            } else {
                attempts
            };
            let exhausted = error.number == 8115 && error.message.contains("converting IDENTITY");
            self.retain_failed_identity(&table, if exhausted { i64::MAX } else { attempts.max(1) })?;
        }
        Err(error)
    }

    /// Nothing has counted the rows of the failed INSERT. Repeat it with TOP
    /// to find the row that fails, and its error if an earlier foreign key
    /// breaks. A trigger or a sequence must not run again.
    fn rows_until_error(&mut self, ins: &InsertStmt, table: &TableMeta) -> Result<(i64, Option<SqlError>), SqlError> {
        // A later row costs more time than its exact number is worth.
        const LIMIT: i64 = 4096;
        let rows = match &ins.source {
            InsertSource::Values(rows) => i64::try_from(rows.len()).unwrap_or(LIMIT).min(LIMIT),
            InsertSource::Exec(_) => 1,
            _ => LIMIT,
        };
        if rows == 1 || ins.top.is_some() || self.table_has_triggers(table, TriggerEvent::Insert)?
            || self.cascade_fires_triggers(table.object_id)? || format!("{ins:?}").contains("NextValueFor")
            || table.columns.iter().any(|c| c.default_expr.as_ref().is_some_and(|d| d.contains("NEXT VALUE FOR")))
        {
            return Ok((1, None));
        }
        let mut first = None;
        let mut fails = |count: i64| -> Result<bool, SqlError> {
            let part = InsertStmt { top: Some(TopClause { expr: Box::new(Expr::Int(count.to_string())), percent: false, with_ties: false }), ..ins.clone() };
            let mut stored = false;
            let undone = self.with_write_scope(true, &mut Vec::new(), |s, out| {
                s.exec_insert_with_triggers(&part, out)?;
                stored = true;
                Err(SqlError::internal("Undo a repeated INSERT."))
            });
            debug_assert!(undone.is_err());
            if !stored { first = undone.err().filter(|e| e.number == 547) }
            Ok(!stored)
        };
        let (mut good, mut bad) = (0, 1);
        while !fails(bad)? {
            good = bad;
            if bad >= rows {
                return Ok((rows, None));
            }
            bad = (bad * 2).min(rows);
        }
        while bad - good > 1 {
            let middle = good + (bad - good) / 2;
            if fails(middle)? { bad = middle } else { good = middle }
        }
        Ok((bad, first))
    }

    /// A row that fails has used its identity value, like the rows before it.
    pub(super) fn retain_failed_identity(&mut self, table: &TableMeta, attempts: i64) -> Result<(), SqlError> {
        if self.identity_insert_table.is_some() || !table.columns.iter().any(|c| c.is_identity)
            || table.object_id > 0 && self.triggers_for_table_cached(table.object_id)?.iter().any(|t| t.is_instead_of)
        {
            return Ok(());
        }
        self.with_write_scope(true, &mut Vec::new(), |s, _| s.retain_identity_prefix(table, attempts).map(drop))
    }

    /// `counted` is the number of rows up to the one that failed, or zero when
    /// nothing has counted them. Without a value their identities are kept.
    fn observed_insert(
        &mut self,
        ins: &InsertStmt,
        target: Option<&TableMeta>,
        allocate: bool,
        counted: &mut Option<i64>,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let local = target.filter(|_| ins.table.db_name().is_none());
        if target.is_none() && !pockettsql_binder::binder::simple_insert_operands(ins)
            && let Some(table) = self.temp_tables.get(&ins.table.table_name().name_key()).cloned()
            && !self.temp_key_columns(&table).0.is_empty()
        {
            // Observe the rows, so that the error can name the duplicate value.
            return self.with_constraint_guard(None, true, outputs, |s, out| {
                s.with_write_candidate(&table, None, counted.insert(0), out, |s, out| s.exec_insert_with_triggers(ins, out))
            });
        }
        if let Some(source) = local
            && let Some((name, names)) = ins.output.as_ref().and_then(|o| o.into_table.as_ref())
            && name.db_name().is_none()
            && !is_temp_or_var_obj(name)
            && !matches!(ins.source, InsertSource::Exec(_))
            && let Some(dest) =
                self.find_table_cached(name.schema_name().unwrap_or("dbo"), name.table_name())?
            && self.triggers_for_table_cached(source.object_id)?.is_empty()
        {
            return self.guarded_output_insert(ins, source, &dest, names, counted, outputs);
        }
        let mut capture = local;
        let retain = if let Some(table) = local
            && !matches!(ins.source, InsertSource::Exec(_))
            && ins.output.as_ref().is_none_or(|o| o.into_table.is_none())
            && self.identity_insert_table.is_none()
            && table.columns.iter().any(|c| {
                c.is_identity && !ins.columns.iter().any(|n| n.same_name(&c.name))
            })
            && self.triggers_for_table_cached(table.object_id)?.is_empty()
        {
            // The generated PK itself cannot collide on a fresh automatic value.
            let secondary: bool = self.conn.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM main.__sys_indexes WHERE object_id=?1 AND is_unique=1 AND is_disabled=0 AND is_primary_key=0)"
            ).and_then(|mut st| st.query_row([table.object_id], |r| r.get(0))).map_err(|e| self.map_sqlite_err(e))?;
            if !secondary && table.custom_identity().is_none() {
                // Native AUTOINCREMENT supplies the only unique key. No
                // user key is checked, even for a multi-row source.
                capture = None;
                None
            } else {
                Some(table)
            }
        } else {
            None
        };
        let single = match capture {
            Some(table) => !self.insert_needs_observer(table, ins)?,
            None => pockettsql_binder::binder::simple_insert_operands(ins),
        };
        let mut attempts = i64::from(single);
        let mut conflict = None;
        let multi = allocate || ins.output.is_some() || matches!(ins.source, InsertSource::Exec(_));
        self.with_constraint_guard(target, multi, outputs, |s, out| {
            // Hold the writer across the failed statement and the counter update.
            // Return the original error only after the counter has been committed.
            let insert = |s: &mut Self, out: &mut Vec<ExecOutput>, attempts: &mut i64| {
                if let Some(table) = capture.filter(|_| !single) {
                    s.with_write_candidate(table, None, attempts, out, |s, o| {
                        s.exec_insert_with_triggers(ins, o)
                    })
                } else {
                    s.exec_insert_with_triggers(ins, out)
                }
            };
            let Some(table) = retain else {
                let result = insert(s, out, &mut attempts);
                *counted = Some(attempts);
                return result;
            };
            s.with_write_scope(true, out, |s, out| {
                let result = insert(s, out, &mut attempts);
                match result {
                    Err(e) if matches!(e.number, 2601 | 2627) && attempts > 0 => {
                        s.retain_identity_prefix(table, attempts)?;
                        conflict = Some(e);
                        Ok(())
                    }
                    other => {
                        *counted = Some(attempts);
                        other
                    }
                }
            })
        })?;
        conflict.map_or(Ok(()), |error| { *counted = None; Err(error) })
    }

    // Both tables must roll back before retaining either counter. The outer
    // writer keeps the two adjustments indivisible to other connections.
    fn guarded_output_insert(
        &mut self,
        ins: &InsertStmt,
        source: &TableMeta,
        dest: &TableMeta,
        dest_names: &[String],
        counted: &mut Option<i64>,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let mut conflict = None;
        self.with_constraint_guard(Some(source), true, outputs, |s, out| {
            let (mut source_count, mut dest_count) = (0, 0);
            let result = s.with_write_scope(true, out, |s, out| {
                s.with_write_candidate(source, None, &mut source_count, out, |s, out| {
                    if source.object_id == dest.object_id {
                        // The same observer counts both alternating writes.
                        return s.exec_insert_with_triggers(ins, out);
                    }
                    s.with_write_candidate(dest, None, &mut dest_count, out, |s, out| {
                        s.exec_insert_with_triggers(ins, out)
                    })
                })
            });
            match result {
                Err(e) if matches!(e.number, 2601 | 2627) => {
                    for (table, names, count) in [
                        (source, ins.columns.as_slice(), source_count),
                        (dest, dest_names, dest_count),
                    ] {
                        if count > 0
                            && table.columns.iter().any(|c| {
                                c.is_identity
                                    && !names.iter().any(|n| n.same_name(&c.name))
                            })
                        {
                            s.retain_identity_prefix(table, count)?;
                        }
                    }
                    conflict = Some(e);
                    Ok(())
                }
                other => other,
            }
        })?;
        conflict.map_or(Ok(()), |error| { *counted = None; Err(error) })
    }

    // Both the dispatcher and the compiled RPC admission check use this
    // decision. None means the statement needs no per-row observation.
    pub(super) fn candidate_columns(
        &self,
        table: &TableMeta,
        update: Option<&pockettsql_parser::UpdateStmt>,
    ) -> Result<Option<CandidateColumns>, SqlError> {
        let keys = if table.object_id < 0 {
            let (names, filtered) = self.temp_key_columns(table);
            table.columns.iter()
                .filter(|c| names.iter().any(|n| n.same_name(&c.name)))
                .map(|c| (c.column_id, filtered)).collect()
        } else {
            self
            .conn
            .prepare_cached(
                "SELECT k.column_id, MAX(i.has_filter) FROM main.__sys_index_columns k
             JOIN main.__sys_indexes i ON i.object_id=k.object_id AND i.index_id=k.index_id
             JOIN main.__sys_columns c ON c.object_id=k.object_id AND c.column_id=k.column_id
             WHERE i.object_id=?1 AND i.is_unique=1 AND i.is_disabled=0
               AND k.key_ordinal>0 AND c.encryption_type IS NULL GROUP BY k.column_id",
            )
            .and_then(|mut stmt| {
                stmt.query_map([table.object_id], |r| {
                    Ok((r.get::<_, i32>(0)?, r.get::<_, bool>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|e| self.map_sqlite_err(e))?
        };
        let mut columns: Vec<_> = table
            .columns
            .iter()
            .filter(|c| {
                keys.iter().any(|(id, _)| *id == c.column_id) && c.masking_function.is_none()
            })
            .map(|c| (c.name.clone(), c.sql_type.clone()))
            .collect();
        // Counting allocations does not require reading protected key material.
        if columns.len() > 126 {
            columns.clear();
        }
        if (columns.is_empty() && !table.columns.iter().any(|c| c.is_identity))
            || update.is_some_and(|u| {
                // A changed predicate can admit a row even when the key
                // itself is untouched. Computed keys also depend on other fields.
                !keys.iter().any(|(_, filtered)| *filtered)
                    && !table
                        .columns
                        .iter()
                        .any(|c| c.is_computed && keys.iter().any(|(id, _)| *id == c.column_id))
                    && !u
                        .assignments
                        .iter()
                        .any(|(name, _)| columns.iter().any(|(c, _)| c.same_name(name)))
            })
        {
            return Ok(None);
        }
        Ok(Some(columns))
    }

    pub(super) fn with_write_candidate(
        &mut self,
        table: &TableMeta,
        update: Option<&pockettsql_parser::UpdateStmt>,
        attempts: &mut i64,
        outputs: &mut Vec<ExecOutput>,
        execute: impl FnOnce(&mut Self, &mut Vec<ExecOutput>) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        let Some(columns) = self.candidate_columns(table, update)? else {
            return execute(self, outputs);
        };
        // The TEMP trigger belongs to this connection only. Its creation and
        // removal share the write boundary, including rollback on cleanup errors.
        self.with_write_scope(true, outputs, |s, out| {
            let token: i64 = s.conn.query_row("SELECT random()", [], |r| r.get(0))
                .map_err(|e| s.map_sqlite_err(e))?;
            let trigger = sqlite_ident(&format!("__pql_candidate_{token}"));
            let (db, name) = table.physical_name.split_once('.').unwrap_or((if table.object_id < 0 { "temp" } else { "main" }, &table.physical_name));
            let args = columns.iter().map(|(c,_)| format!(",NEW.{}",sqlite_ident(c))).collect::<String>();
            let verb = if update.is_some() { "UPDATE" } else { "INSERT" };
            s.conn.execute_batch(&format!(
                "CREATE TEMP TRIGGER {trigger} BEFORE {verb} ON {}.{} BEGIN SELECT __pql_candidate({token}{args}); END;",
                sqlite_ident(db),sqlite_ident(name))).map_err(|e| s.map_sqlite_err(e))?;
            s.runtime.write().write_candidates.push(WriteCandidate {
                object_id: table.object_id, token, columns, attempts: 0, values: Vec::new()
            });
            let result = execute(s, out);
            if let Some(row) = s.runtime.write().write_candidates.pop() {
                *attempts = row.attempts;
            }
            result?;
            s.conn.execute_batch(&format!("DROP TRIGGER temp.{trigger}")).map_err(|e| s.map_sqlite_err(e))
        })
    }

    // SQLite rolls the identity counter back together with the failed DML.
    // SQL Server retains the prefix allocated up to and including the conflict.
    pub(super) fn retain_identity_prefix(&mut self, table: &TableMeta, attempts: i64) -> Result<i64, SqlError> {
        let s = self;
        if let Some(id) = table.custom_identity() {
            let range = s.identity_range(table.object_id, id)?;
            let Some(last) = range.after(attempts) else { return Ok(range.base) };
            s.conn
                .execute(
                    &format!("UPDATE {} SET last_value=?1 WHERE object_id=?2",
                        pockettsql_catalog::schema::identity_state_table(table.object_id)),
                    params![last, table.object_id],
                )
                .map_err(|e| s.map_sqlite_err(e))?;
            Ok(last)
        } else {
            let (schema, name) = table
                .physical_name
                .split_once('.')
                .unwrap_or(("main", &table.physical_name));
            let seq = format!("{}.sqlite_sequence", sqlite_ident(schema));
            let current: Option<i64> = s
                .conn
                .query_row(
                    &format!("SELECT max(seq) FROM {seq} WHERE name=?1"),
                    [name],
                    |r| r.get(0),
                )
                .map_err(|e| s.map_sqlite_err(e))?;
            let last = current
                .unwrap_or(0)
                .checked_add(attempts)
                .ok_or_else(|| SqlError::arithmetic_overflow("Identity counter exhausted."))?;
            let sql = if current.is_some() {
                format!("UPDATE {seq} SET seq=?1 WHERE name=?2")
            } else {
                format!("INSERT INTO {seq}(seq,name) VALUES(?1,?2)")
            };
            s.conn
                .execute(&sql, params![last, name])
                .map_err(|e| s.map_sqlite_err(e))?;
            Ok(last)
        }
    }

    /// The values of a key in the row that the statement last tried to write.
    pub(super) fn candidate_key(&self, oid: i64, columns: &[String]) -> Option<KeyValues> {
        let rt = self.runtime.read();
        let row = rt.write_candidates.iter().rev().find(|row| row.object_id == oid)?;
        columns.iter().map(|column| {
            let index = row.columns.iter().position(|(name, _)| name.same_name(column))?;
            Some((row.values.get(index)?.clone(), row.columns[index].1.clone()))
        }).collect()
    }
}

/// The write has already looked for a foreign key in an earlier row.
fn stops_at_constraint(error: &SqlError) -> bool {
    matches!(error.number, 547 | 2601 | 2627)
}

/// Errors that a value or a constraint of one row gives.
pub(super) fn fails_on_a_row(error: &SqlError) -> bool {
    matches!(error.number, 220 | 232 | 235 | 241 | 242 | 244 | 245 | 248 | 295 | 296 | 515 | 517 | 547
        | 2601 | 2627 | 2628 | 8114 | 8115 | 8134 | 8152 | 8169)
}

/// The stored value and the type of every column of a key.
pub(super) type KeyValues = Vec<(rusqlite::types::Value, SqlType)>;

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> Session {
        let engine = crate::Engine::new(pockettsql_catalog::Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch(
            "CREATE TABLE Keyed(k INT, n INT, CONSTRAINT UQ_K UNIQUE(k,n));
            INSERT Keyed VALUES(1,7)",
        )
        .unwrap();
        s
    }

    fn check_clean(s: &Session) {
        assert!(s.runtime.read().write_candidates.is_empty());
        let count: i32 = s.conn.query_row(
            "SELECT count(*) FROM temp.sqlite_master WHERE type='trigger' AND name GLOB '__pql_candidate_*'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn candidate_state_follows_statement_and_savepoint_boundaries() {
        let mut s = session();
        for begin in ["", "BEGIN TRAN; SAVE TRAN pre;"] {
            if !begin.is_empty() {
                s.execute_batch(begin).unwrap();
            }
            for sql in [
                "INSERT Keyed VALUES(5,7),(1,7)",
                "INSERT Keyed OUTPUT inserted.k VALUES(5,7),(1,7)",
                "INSERT Keyed SELECT 1,7",
                "INSERT Keyed VALUES(1,7),(1,7)",
            ] {
                let err = s.execute_batch(sql).unwrap_err();
                assert_eq!(err.number, 2627, "{err:?}");
                assert!(err.message.ends_with("(1, 7)."), "{err:?}");
                check_clean(&s);
            }
            s.execute_batch("INSERT Keyed VALUES(2,7),(3,7)").unwrap();
            check_clean(&s);
            let err = s
                .execute_batch("UPDATE Keyed SET k=k-1 WHERE k=2")
                .unwrap_err();
            assert!(err.message.ends_with("(1, 7)."), "{err:?}");
            check_clean(&s);
            if begin.is_empty() {
                s.execute_batch("DELETE Keyed WHERE k>1").unwrap();
            } else {
                s.execute_batch("ROLLBACK TRAN pre; COMMIT").unwrap();
            }
            check_clean(&s);
            let n: i32 = s
                .conn
                .query_row("SELECT count(*) FROM dbo__keyed", [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 1);
        }
    }
}
