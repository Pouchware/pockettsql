//! Writes whose rows go to two places: a statement with two OUTPUT clauses,
//! and an INSERT that reads the OUTPUT rows of a nested write.
use super::*;
use super::write_candidate::{fails_on_a_row, stops_at_constraint};
use pockettsql_catalog::TableMeta;
use pockettsql_parser::{InsertSource, NestedWrite, OutputClause, SelectItem, TableFactor, TableRef, TopClause};
use super::dml_triggers::reads_table;

/// The column between the lists of two OUTPUT clauses.
const BETWEEN: &str = "__pql_client";

fn output_of(stmt: &mut Stmt) -> Option<&mut OutputClause> {
    match stmt {
        Stmt::Insert(i) => i.output.as_mut(),
        Stmt::Update(u) => u.output.as_mut(),
        Stmt::Delete(d) => d.output.as_mut(),
        Stmt::Merge(m) => m.output.as_mut(),
        _ => None,
    }
}

fn top_of(stmt: &mut Stmt) -> Option<&mut Option<TopClause>> {
    match stmt {
        Stmt::Insert(i) => Some(&mut i.top),
        Stmt::Update(u) => Some(&mut u.top),
        Stmt::Delete(d) => Some(&mut d.top),
        Stmt::Merge(m) => Some(&mut m.top),
        _ => None,
    }
}

/// Whether the rows of OUTPUT go to the client.
pub(super) fn sends_rows(output: &Option<OutputClause>) -> bool {
    output.as_ref().is_some_and(|out| out.into_table.is_none() || !out.client.is_empty())
}

impl Session {
    /// The server sends the rows of OUTPUT while it writes. Before an error the
    /// client has its columns and the rows before the one that failed.
    pub(super) fn first_bad_row(&mut self, stmt: &Stmt, mut error: SqlError, outputs: &mut Vec<ExecOutput>) -> Result<SqlError, SqlError> {
        let (output, target) = match stmt {
            Stmt::Insert(i) => (&i.output, None),
            Stmt::Update(u) => (&u.output, Some(&u.target)),
            Stmt::Delete(d) => (&d.output, None),
            Stmt::Merge(m) => (&m.output, None),
            _ => return Ok(error),
        };
        if self.cold().finds_bad_row || !fails_on_a_row(&error) || self.transaction.doomed() { return Ok(error) }
        let sends = sends_rows(output);
        if sends && self.cold().sent_rows.is_none() || !sends && !stops_at_constraint(&error) && !self.failed_at_start.get()
            && match target {
                Some(name) if name.parts.len() < 3 => match self.find_table_cached(name.schema_name().unwrap_or("dbo"), name.table_name())? {
                    Some(table) => self.has_constraint(&table)?,
                    None => false,
                },
                _ => false,
            }
        {
            let (_, first) = self.rows_until_error(stmt, None, &error)?;
            if let Some(first) = first { error = first }
        }
        if let Some(set) = self.cold_mut().sent_rows.take().filter(|_| sends) {
            outputs.push(ExecOutput::Unfinished(set));
        }
        Ok(error)
    }

    /// Nothing has counted the rows of the failed write. Repeat it with TOP to
    /// find the row that fails, and its error if an earlier row breaks another
    /// rule. A sequence must not run again, and no trigger runs for these rows.
    pub(super) fn rows_until_error(
        &mut self, stmt: &Stmt, target: Option<&TableMeta>, error: &SqlError,
    ) -> Result<(i64, Option<SqlError>), SqlError> {
        // A later row costs more time than its exact number is worth.
        const LIMIT: i64 = 4096;
        let rows = match stmt {
            Stmt::Insert(InsertStmt { source: InsertSource::Values(rows), .. }) => i64::try_from(rows.len()).unwrap_or(LIMIT).min(LIMIT),
            Stmt::Insert(InsertStmt { source: InsertSource::Exec(_), .. }) => return Ok((1, None)),
            _ => LIMIT,
        };
        let shown = format!("{stmt:?}");
        if shown.contains("NextValueFor") || matches!(stmt, Stmt::Update(u) if !u.var_assignments.is_empty()) {
            return Ok((1, None));
        }
        if let Some(table) = target
            && (self.triggers_for_table_cached(table.object_id)?.iter().any(|t| t.is_instead_of)
                || table.columns.iter().any(|c| c.default_expr.as_ref().is_some_and(|d| d.contains("NEXT VALUE FOR"))))
        {
            return Ok((1, None));
        }
        let sends = match stmt {
            Stmt::Insert(i) => sends_rows(&i.output),
            Stmt::Update(u) => sends_rows(&u.output),
            Stmt::Delete(d) => sends_rows(&d.output),
            Stmt::Merge(m) => sends_rows(&m.output),
            _ => false,
        };
        // An UPDATE of some rows can repeat a key that all rows together do not.
        let moves_keys = matches!(stmt, Stmt::Update(_) | Stmt::Merge(_));
        let unique = |e: &SqlError| matches!(e.number, 2601 | 2627);
        // A reference to the written table is checked after all rows.
        let reference = |e: &SqlError| e.number == 547 && e.message.contains("FOREIGN KEY SAME TABLE");
        if rows == 1 && !sends { return Ok((1, None)) }
        let (mut first, mut sent) = (None, None);
        let identity = (self.cold().last_identity, self.cold().scope_identity);
        let starts = self.failed_at_start.get();
        self.cold_mut().finds_bad_row = true;
        let mut fails = |count: i64| -> Result<bool, SqlError> {
            let mut part = stmt.clone();
            if let Some(top) = top_of(&mut part) {
                *top = Some(TopClause { expr: Box::new(Expr::Int(count.to_string())), percent: false, with_ties: false });
            }
            let mut stored = false;
            let undone = self.with_write_scope(true, &mut Vec::new(), |s, out| {
                match &part {
                    Stmt::Insert(ins) if let Some(table) = target =>
                        s.with_write_candidate(table, None, &mut 0, out, |s, out| s.exec_insert_with_triggers(ins, out))?,
                    part => drop(s.exec_stmt_inner(part, out)?),
                }
                stored = true;
                sent = out.drain(..).find_map(|o| match o { ExecOutput::ResultSet(set) => Some(set), _ => None });
                Err(SqlError::internal("Undo a repeated write."))
            });
            debug_assert!(undone.is_err());
            if stored { return Ok(false) }
            let found = undone.err();
            if moves_keys && found.as_ref().is_some_and(unique) { return Ok(false) }
            if !reference(error) && found.as_ref().is_some_and(reference) { return Ok(false) }
            first = found;
            Ok(true)
        };
        let found = (|| {
            // Without a row, the write gives its columns.
            if sends && fails(0)? || starts || moves_keys && unique(error) { return Ok(0) }
            let (mut good, mut bad) = (0, 1);
            while !fails(bad)? {
                good = bad;
                if bad >= rows { return Ok(rows) }
                bad = (bad * 2).min(rows);
            }
            while bad - good > 1 {
                let middle = good + (bad - good) / 2;
                if fails(middle)? { bad = middle } else { good = middle }
            }
            Ok(bad)
        })();
        self.cold_mut().finds_bad_row = false;
        self.failed_at_start.set(starts);
        let (last_id, scope_id) = identity;
        let c = self.cold_mut();
        c.last_identity = last_id;
        c.scope_identity = scope_id;
        self.cold_mut().sent_rows = sent.filter(|_| sends);
        let count = found?;
        Ok((count.max(1), first.filter(|e| count > 0 && if moves_keys { e.number == 547 } else { fails_on_a_row(e) })))
    }

    /// The rows of an INSERT that lists constants are computed together, and
    /// then converted and checked one by one. So an error of any of them comes first.
    pub(super) fn source_error(&mut self, ins: &InsertStmt) -> Option<SqlError> {
        let query = match &ins.source {
            InsertSource::Values(rows) if rows.len() > 1 => {
                let rows = rows.iter().map(|row| row.iter()
                    .map(|e| if matches!(e, Expr::Default) { Expr::Null } else { e.clone() }).collect()).collect::<Vec<Vec<_>>>();
                let columns = (0..rows[0].len()).map(|i| format!("c{i}")).collect();
                let from = vec![TableRef { factor: TableFactor::Values { rows, alias: "q".into(), columns }, joins: Vec::new() }];
                SelectStmt {
                    ctes: Vec::new(), xml_namespaces: Vec::new(),
                    body: SetExpr::Query(QuerySpec { projection: vec![SelectItem::Wildcard], from, ..Default::default() }),
                    order_by: Vec::new(), offset: None, fetch: None, for_json: None, for_xml: None, max_recursion: None,
                    query_hints: Default::default(),
                }
            }
            InsertSource::Select(query) if matches!(query.body, SetExpr::SetOp { .. }) && !reads_table(&query.body) => (**query).clone(),
            _ => return None,
        };
        let shown = format!("{query:?}");
        if shown.contains("NextValueFor") || shown.contains("Subquery") { return None }
        let bound = bind_select(&query, &self.conn, self).ok()?;
        let error = self.run_bound_query(&bound).err()?;
        self.failed_at_start.set(true);
        Some(error)
    }

    /// Execute a write of this kind. None is any other statement.
    pub(super) fn exec_divided_write(
        &mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>,
    ) -> Option<Result<FlowSignal, SqlError>> {
        if self.showplan_text || self.showplan_xml || self.showplan_all { return None }
        let output = match stmt {
            Stmt::Insert(InsertStmt { written: Some(written), .. }) => return Some(self.exec_nested_write(stmt, written, outputs)),
            Stmt::Insert(i) => &i.output,
            Stmt::Update(u) => &u.output,
            Stmt::Delete(d) => &d.output,
            Stmt::Merge(m) => &m.output,
            _ => return None,
        };
        output.as_ref().is_some_and(|out| !out.client.is_empty()).then(|| self.exec_two_outputs(stmt, outputs))
    }

    /// Read both lists in one pass, and store the first.
    fn exec_two_outputs(&mut self, stmt: &Stmt, outputs: &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError> {
        let mut stmt = stmt.clone();
        let missing = || SqlError::internal("Missing OUTPUT rows.");
        let out = output_of(&mut stmt).ok_or_else(missing)?;
        let (target, names) = out.into_table.take().ok_or_else(missing)?;
        out.items.push(SelectItem::Expr { expr: Expr::Int("0".into()), alias: Some(BETWEEN.into()) });
        out.items.append(&mut out.client);
        self.with_write_scope(true, outputs, |s, outputs| {
            let start = outputs.len();
            if let Err(error) = s.exec_stmt_inner(&stmt, outputs) {
                // The first list is not for the client.
                if let Some(set) = &mut s.cold_mut().sent_rows && let Some(at) = set.columns.iter().position(|c| c.name == BETWEEN) {
                    set.columns.drain(..=at);
                    set.rows.iter_mut().for_each(|row| drop(row.drain(..=at)));
                }
                return Err(error);
            }
            let set = outputs[start..].iter_mut().find_map(|out| match out {
                ExecOutput::ResultSet(set) if set.columns.iter().any(|c| c.name == BETWEEN) => Some(set),
                _ => None,
            }).ok_or_else(missing)?;
            let at = set.columns.iter().position(|c| c.name == BETWEEN).ok_or_else(missing)?;
            let client = set.columns.split_off(at + 1);
            set.columns.pop();
            let columns = std::mem::replace(&mut set.columns, client);
            let rows: Vec<Vec<SqlValue>> = set.rows.iter_mut().map(|row| {
                let client = row.split_off(at + 1);
                row.pop();
                std::mem::replace(row, client)
            }).collect();
            let target = pockettsql_binder::binder::bind_output_into(&target, &names, &columns, &s.conn, s)?;
            if let Some(id) = s.insert_output_rows(&target, &rows)? {
                s.set_last_identity(id);
            }
            Ok(())
        })?;
        Ok(FlowSignal::None)
    }

    fn exec_nested_write(
        &mut self, stmt: &Stmt, written: &NestedWrite, outputs: &mut Vec<ExecOutput>,
    ) -> Result<FlowSignal, SqlError> {
        let mut insert = stmt.clone();
        if let Stmt::Insert(insert) = &mut insert {
            self.check_nested_target(&insert.table)?;
            insert.written = None;
        }
        self.with_write_scope(true, outputs, |s, outputs| {
            let mut inner = Vec::new();
            let outer = std::mem::replace(&mut s.cold_mut().nested_write, true);
            let result = s.exec_stmt_inner(&written.stmt, &mut inner);
            s.cold_mut().nested_write = outer;
            let mut rows = None;
            for out in inner {
                match out {
                    ExecOutput::ResultSet(set) if rows.is_none() => rows = Some(set),
                    ExecOutput::RowCount { .. } | ExecOutput::Done => {}
                    other => outputs.push(other),
                }
            }
            result?;
            let rows = rows.ok_or_else(|| SqlError::internal("Missing OUTPUT rows."))?;
            let result = s.store_nested_rows(written, rows).and_then(|()| s.exec_stmt_inner(&insert, outputs));
            let dropped = s.drop_temp_table(NestedWrite::TABLE, true);
            result.and(dropped)
        })?;
        Ok(FlowSignal::None)
    }

    pub(super) fn check_nested_target(&self, name: &ObjectName) -> Result<(), SqlError> {
        const CONTAINS: &str = "when the FROM clause contains a nested INSERT, UPDATE, DELETE, or MERGE statement.";
        if name.table_name().starts_with(['#', '@']) || name.db_name().is_some() { return Ok(()) }
        let shown = name.display();
        let schema = name.schema_name().unwrap_or("dbo");
        let Some(table) = self.find_table_cached(schema, name.table_name())? else {
            let is_view: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM __sys_modules m JOIN __sys_schemas s ON s.schema_id = m.schema_id
                 WHERE m.object_type = 'V' AND m.name = ?1 AND s.name = ?2)",
                params![name.table_name(), schema], |r| r.get(0)).map_err(|e| self.map_sqlite_err(e))?;
            return if is_view {
                Err(SqlError::new(354, 16, 1, format!(
                    "The target '{shown}' of the INSERT statement cannot be a view or common table expression {CONTAINS}")))
            } else {
                Ok(())
            };
        };
        if self.triggers_for_table_cached(table.object_id)?.iter().any(|t| !t.is_disabled) {
            return Err(SqlError::new(355, 16, 1, format!(
                "The target table '{shown}' of the INSERT statement cannot have any enabled triggers {CONTAINS}")));
        }
        let key: Option<String> = self.conn.query_row(
            "SELECT f.name FROM __sys_fks f WHERE ?1 IN (f.parent_object_id, f.referenced_object_id) AND f.is_disabled = 0 LIMIT 1",
            [table.object_id], |r| r.get(0)).optional().map_err(|e| self.map_sqlite_err(e))?;
        key.map_or(Ok(()), |key| Err(SqlError::new(356, 16, 1, format!(
            "The target table '{shown}' of the INSERT statement cannot be on either side of a (primary key, foreign key) relationship {CONTAINS} Found reference constraint '{key}'."))))
    }

    /// Give the rows of a nested write to the query that reads them.
    fn store_nested_rows(&mut self, written: &NestedWrite, set: ResultSet) -> Result<(), SqlError> {
        let alias = &written.alias;
        let named = !written.columns.is_empty();
        if named && written.columns.len() != set.columns.len() {
            let more = set.columns.len() > written.columns.len();
            return Err(SqlError::new(if more { 8158 } else { 8159 }, 16, 1, format!(
                "'{alias}' has {} columns than were specified in the column list.", if more { "more" } else { "fewer" })));
        }
        let names: Vec<String> = if named { written.columns.clone() } else { set.columns.iter().map(|c| c.name.clone()).collect() };
        for (at, name) in names.iter().enumerate() {
            if name.is_empty() {
                return Err(SqlError::new(8155, 16, 2, format!("No column name was specified for column {} of '{alias}'.", at + 1)));
            }
            if names[..at].iter().any(|earlier| earlier.same_name(name)) {
                return Err(SqlError::new(8156, 16, 1, format!("The column '{name}' was specified multiple times for '{alias}'.")));
            }
        }
        let columns: Vec<ColumnDef> = names.iter().zip(&set.columns).map(|(name, column)| ColumnDef {
            nullable: Some(true),
            collation: column.collation.map(|c| c.name.to_string()),
            ..ColumnDef::new(name.clone(), column.sql_type.clone())
        }).collect();
        let table = self.create_temp_snapshot(NestedWrite::TABLE, &columns)?;
        self.insert_rows_into_physical(&table.physical_name, &names, &set.rows)
    }
}
