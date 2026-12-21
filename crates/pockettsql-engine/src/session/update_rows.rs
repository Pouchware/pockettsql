//! UPDATE statements that assign variables. SQL Server evaluates them row by
//! row in clustered-key order, so each row sees the values of the previous one.
use super::*;

use pockettsql_binder::{RunningUpdate, bind_running_update};

impl Session {
    pub(super) fn exec_update_rows(&mut self, upd: &UpdateStmt, outputs: &mut Vec<ExecOutput>) -> Result<(), SqlError> {
        if upd.var_assignments.is_empty() {
            return self.exec_update_with_triggers(upd, None, outputs);
        }
        let plan = bind_running_update(upd, &self.conn, self)?;
        let capture = format!("__pql_rows_{}", uuid::Uuid::new_v4().simple());
        let mut assigned = Vec::new();
        let result = self.with_write_scope(true, outputs, |s, out| {
            let previous = std::mem::replace(&mut s.runtime.write().running_values, vec![None; plan.slots]);
            let evaluated = s.evaluate_rows(&plan, &capture);
            assigned = std::mem::replace(&mut s.runtime.write().running_values, previous);
            s.write_rows(upd, &plan, &capture, evaluated?, out)
        });
        // OUTPUT reads the values from before the statement. Variables are not
        // transactional and keep the values of the rows before an error.
        for ((name, ty), value) in plan.variables.iter().zip(assigned) {
            if let Some(value) = value {
                let value = sqlite_value_to_sql_value((&value).into(), ty)?;
                self.vars.insert(name.clone(), (ty.clone(), value));
            }
        }
        result
    }

    fn write_rows(
        &mut self, upd: &UpdateStmt, plan: &RunningUpdate, capture: &str, count: usize, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let write = plan.write(capture);
        if !upd.assignments.is_empty() || !upd.xml_modifies.is_empty() || upd.output.is_some() {
            self.exec_update_with_triggers(upd, Some(&write), outputs)?;
        } else {
            if plan.target.columns.iter().any(|c| c.sql_type == SqlType::RowVersion) {
                self.conn.execute(&write.sql, []).map_err(|e| self.map_sqlite_err(e))?;
            }
            self.rowcount = i32::try_from(count)
                .map_err(|_| SqlError::arithmetic_overflow("UPDATE row count exceeds INT."))?;
            if !self.nocount {
                outputs.push(ExecOutput::RowCount { count: count as u64, is_select: false });
            }
            // Triggers run, but `inserted` and `deleted` have no rows.
            self.fire_triggers_for_event_with_cols(&plan.target, TriggerEvent::Update, &[], &[], &[], outputs)?;
        }
        self.conn.execute_batch(&format!("DROP TABLE temp.{capture}")).map_err(|e| self.map_sqlite_err(e))
    }

    /// Evaluate every row and store the new column values by row key.
    fn evaluate_rows(&self, plan: &RunningUpdate, capture: &str) -> Result<usize, SqlError> {
        let columns: String = (0..plan.column_count()).map(|i| format!(", c{i}")).collect();
        self.conn.execute_batch(&format!("CREATE TEMP TABLE {capture}(rid INTEGER PRIMARY KEY{columns})"))
            .map_err(|e| self.map_sqlite_err(e))?;
        let slots = vec!["?"; plan.column_count() + 1].join(", ");
        let mut insert = self.conn.prepare(&format!("INSERT OR IGNORE INTO temp.{capture} VALUES({slots})"))
            .map_err(|e| self.map_sqlite_err(e))?;
        let mut stmt = self.conn.prepare(&self.ordered_rows(plan)?).map_err(|e| self.map_sqlite_err(e))?;
        let args = plan.params.iter().map(sql_value_to_sqlite_param);
        let mut rows = stmt.query(rusqlite::params_from_iter(args)).map_err(|e| self.map_sqlite_err(e))?;
        let first = plan.sql_values_start();
        let mut count = 0;
        while let Some(row) = rows.next().map_err(|e| self.map_sqlite_err(e))? {
            self.check_attention()?;
            let mut values = Vec::with_capacity(plan.column_count() + 1);
            values.push(row.get::<_, rusqlite::types::Value>(0).map_err(|e| self.map_sqlite_err(e))?);
            for i in 0..plan.column_count() {
                values.push(row.get(first + i).map_err(|e| self.map_sqlite_err(e))?);
            }
            count += insert.execute(rusqlite::params_from_iter(values)).map_err(|e| self.map_sqlite_err(e))?;
        }
        Ok(count)
    }

    /// Scan in clustered-key order, unless the filter selects rows by an index.
    fn ordered_rows(&self, plan: &RunningUpdate) -> Result<String, SqlError> {
        if !plan.sql.contains("/*order*/") {
            return Ok(plan.sql.clone());
        }
        let args = plan.params.iter().map(sql_value_to_sqlite_param);
        let step: String = self.conn.query_row(
            &format!("EXPLAIN QUERY PLAN {}", plan.sql), rusqlite::params_from_iter(args), |r| r.get(3),
        ).map_err(|e| self.map_sqlite_err(e))?;
        if step.starts_with("SEARCH") {
            return Ok(plan.sql.clone());
        }
        let hint = match self.clustered_storage_index(&plan.target)? {
            Some(index) => format!("INDEXED BY {}", sqlite_ident(&index)),
            None => "NOT INDEXED".to_owned(),
        };
        Ok(plan.sql.replacen("/*order*/", &hint, 1))
    }

    /// The SQLite index with the columns of the clustered key. None means that
    /// the row key has the same order, or that the table is a heap.
    fn clustered_storage_index(&self, table: &TableMeta) -> Result<Option<String>, SqlError> {
        let key = if table.object_id < 0 {
            self.temp_clustered_key(table)
        } else {
            self.conn.prepare_cached(
                "SELECT c.name FROM main.__sys_indexes i
                 JOIN main.__sys_index_columns k ON k.object_id=i.object_id AND k.index_id=i.index_id AND k.key_ordinal>0
                 JOIN main.__sys_columns c ON c.object_id=k.object_id AND c.column_id=k.column_id
                 WHERE i.object_id=?1 AND COALESCE(i.is_clustered,i.is_primary_key)=1 ORDER BY k.key_ordinal",
            ).and_then(|mut st| st.query_map([table.object_id], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>())
                .map_err(|e| self.map_sqlite_err(e))?
        };
        if key.is_empty() {
            return Ok(None);
        }
        let (schema, name) = table.physical_name.split_once('.')
            .unwrap_or((if table.object_id < 0 { "temp" } else { "main" }, &table.physical_name));
        let found = self.conn.prepare(
            "SELECT l.name, group_concat(lower(x.name), char(31)) FROM pragma_index_list(?1, ?2) l, pragma_index_xinfo(l.name, ?2) x
             WHERE x.key=1 AND l.partial=0 GROUP BY l.name",
        ).and_then(|mut st| st.query_map([name, schema], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>())
            .map_err(|e| self.map_sqlite_err(e))?;
        let key = key.join("\u{1f}").to_lowercase();
        Ok(found.into_iter().find(|(_, columns)| columns.as_ref() == Some(&key)).map(|(name, _)| name))
    }
}
