//! Writes whose rows go to two places: a statement with two OUTPUT clauses,
//! and an INSERT that reads the OUTPUT rows of a nested write.
use super::*;
use pockettsql_parser::{NestedWrite, OutputClause, SelectItem};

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

impl Session {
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
            s.exec_stmt_inner(&stmt, outputs)?;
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
            let outer = std::mem::replace(&mut s.nested_write, true);
            let result = s.exec_stmt_inner(&written.stmt, &mut inner);
            s.nested_write = outer;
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
