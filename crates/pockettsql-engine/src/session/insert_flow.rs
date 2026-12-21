//! INSERT ... OUTPUT INTO has two ordered writes for every input row.
// SQLite RETURNING buffers an entire statement, so draining its results
//! after a batch INSERT would let later source failures hide earlier errors.
use super::*;
use pockettsql_binder::binder::{BoundOutputInto, InsertFlow};
use rusqlite::types::Value;

impl Session {
    pub(super) fn execute_insert_flow(
        &mut self,
        bound: &pockettsql_binder::BoundWrite,
        dest: &BoundOutputInto,
        flow: &InsertFlow,
        params: &[Value],
        explicit: Option<&ColumnCatalogMeta>,
        outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let mut count = 0i32;
        let mut identity = None;
        {
            let sql = explicit.map(|c| format!("{}, {}", flow.write, sqlite_ident(&c.name)));
            let storage = |e| self.map_sqlite_err(e);
            let mut write = self
                .conn
                .prepare(sql.as_deref().unwrap_or(&flow.write))
                .map_err(storage)?;
            for (i, v) in params.iter().enumerate() {
                if write.parameter_name(i + 1).is_some() {
                    write.raw_bind_parameter(i + 1, v).map_err(storage)?;
                }
            }
            let mut input = self.conn.prepare(&flow.input).map_err(storage)?;
            if input.column_count() != flow.width || input.parameter_count() > params.len() {
                return Err(SqlError::internal("Inconsistent bound INSERT input."));
            }
            let arguments = &params[..input.parameter_count()];
            let mut rows = input
                .query(rusqlite::params_from_iter(arguments))
                .map_err(storage)?;
            let mut insert = |values: &[Value]| -> Result<(), SqlError> {
                for (i, v) in values.iter().enumerate() {
                    write
                        .raw_bind_parameter(params.len() + i + 1, v)
                        .map_err(storage)?;
                }
                let mut result = write.raw_query();
                let row = result
                    .next()
                    .map_err(storage)?
                    .ok_or_else(|| SqlError::internal("Missing INSERT row."))?;
                let mut projected = Vec::with_capacity(bound.output_columns.len());
                for (idx, col) in bound.output_columns.iter().enumerate() {
                    let ty = if col.crypto_meta.is_some() {
                        &SqlType::VarBinary(Some(8000))
                    } else {
                        &col.sql_type
                    };
                    projected.push(sqlite_value_to_sql_value(
                        row.get_ref(idx).map_err(storage)?,
                        ty,
                    )?);
                }
                let source_id = if let Some(id) = explicit {
                    sqlite_value_to_sql_value(
                        row.get_ref(projected.len()).map_err(storage)?,
                        &id.sql_type,
                    )?
                    .as_i64()?
                } else {
                    None
                };
                if result.next().map_err(storage)?.is_some() {
                    return Err(SqlError::internal("Unexpected additional INSERT row."));
                }
                let source_id = bound
                    .track_identity
                    .then(|| source_id.unwrap_or_else(|| self.conn.last_insert_rowid()));
                let dest_id = self.insert_output_rows(dest, &[projected])?;
                identity = dest_id.or(source_id);
                count = count
                    .checked_add(1)
                    .ok_or_else(|| SqlError::arithmetic_overflow("Write row count exceeds INT."))?;
                Ok(())
            };
            // A SELECT may read either destination. Freeze that input before
            // writing so the scan cannot see rows produced by its own INSERT.
            let mut buffered = Vec::new();
            while let Some(row) = rows.next().map_err(storage)? {
                let values = (0..flow.width)
                    .map(|i| row.get::<_, Value>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(storage)?;
                if flow.materialize {
                    buffered.push(values);
                } else {
                    insert(&values)?;
                }
            }
            for values in buffered {
                insert(&values)?;
            }
        }
        self.rowcount = count;
        if let Some(id) = identity {
            self.set_last_identity(id);
        }
        if !self.nocount {
            outputs.push(ExecOutput::RowCount {
                count: count as u64,
                is_select: false,
            });
        }
        Ok(())
    }
}
