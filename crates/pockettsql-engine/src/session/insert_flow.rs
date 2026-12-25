//! INSERT ... OUTPUT INTO has two ordered writes for every input row.
// SQLite RETURNING buffers an entire statement, so draining its results
//! after a batch INSERT would let later source failures hide earlier errors.
use super::*;
use pockettsql_binder::binder::{BoundOutputInto, InsertFlow};
use rusqlite::types::Value;

/// One destination statement for both materialized and streaming row sources.
/// Acquire a custom range lazily so an empty source never touches its counter.
pub(super) struct RowWriter<'a> {
    target: &'a BoundOutputInto,
    statement: rusqlite::Statement<'a>,
    offset: i64,
    range: Option<pockettsql_types::IdentityRange>,
}

impl<'a> RowWriter<'a> {
    pub(super) fn new(session: &'a Session, target: &'a BoundOutputInto) -> Result<Self, SqlError> {
        let statement = session
            .conn
            .prepare(&target.sql)
            .map_err(|e| session.map_sqlite_err(e))?;
        Ok(Self {
            target,
            statement,
            offset: 0,
            range: None,
        })
    }
    pub(super) fn push(
        &mut self,
        session: &Session,
        row: &[SqlValue],
        explicit_id: Option<&ColumnCatalogMeta>,
    ) -> Result<Option<i64>, SqlError> {
        let target = self.target;
        if self.offset == 0
            && let Some((oid, id)) = target.generated_identity.as_deref()
        {
            self.range = Some(session.identity_range(*oid, id)?);
        }
        if row.len() != target.width {
            return Err(SqlError::internal("Unexpected OUTPUT row width."));
        }
        let mut last = self.range.as_ref().map(|r| r.at(self.offset)).transpose()?;
        let generated = last.map(SqlValue::BigInt);
        let values = row
            .iter()
            .chain(&target.diagnostics)
            .chain(&generated)
            .map(sql_value_to_sqlite_param);
        let diagnose = |error: rusqlite::Error| {
            if foreign_key_errors::is_foreign_key_failure(&error)
                && let Some(error) = session.foreign_key_conflict(&target.sql, &values.clone().collect::<Vec<_>>())
            {
                return error;
            }
            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
                && let Some(input) = target.diagnostic_input.as_deref()
            {
                let params = values.clone().collect::<Vec<_>>();
                return session.map_sqlite_err_inner(error, Some((input, &params)));
            }
            session.map_sqlite_err(error)
        };
        if let Some(id) = explicit_id {
            // The SQLite rowid is unrelated to a custom identity. Read
            // the converted value, including when the input is textual.
            let sql = format!("{} RETURNING {}", target.sql, sqlite_ident(&id.name));
            let mut returning = session
                .conn
                .prepare(&sql)
                .map_err(|e| session.map_sqlite_err(e))?;
            let mut result = returning
                .query(rusqlite::params_from_iter(values.clone()))
                .map_err(diagnose)?;
            // A key with IGNORE_DUP_KEY can skip the row.
            if let Some(returned) = result.next().map_err(diagnose)? {
                let cell = returned.get_ref(0).map_err(diagnose)?;
                last = sqlite_value_to_sql_value(cell, &id.sql_type)?.as_i64()?;
            }
            if result
                .next()
                .map_err(diagnose)?
                .is_some()
            {
                return Err(SqlError::internal(
                    "Unexpected additional bulk identity row.",
                ));
            }
        } else {
            self.statement
                .execute(rusqlite::params_from_iter(values.clone()))
                .map_err(diagnose)?;
        }

        let step = if target
            .insert_flow
            .as_ref()
            .is_some_and(|flow| flow.shared_identity)
        {
            2
        } else {
            1
        };
        self.offset = self
            .offset
            .checked_add(step)
            .ok_or_else(|| SqlError::arithmetic_overflow("Row offset exceeds BIGINT."))?;
        Ok(last)
    }
}

impl Session {
    pub(super) fn insert_bound_rows_capturing(
        &self,
        meta: &TableMeta,
        target: &BoundOutputInto,
        rows: &[Vec<SqlValue>],
        explicit_id: Option<&ColumnCatalogMeta>,
        attempts: &mut i64,
    ) -> Result<(Option<i64>, Vec<Vec<SqlValue>>), SqlError> {
        if rows.is_empty() {
            return Ok((None, Vec::new()));
        }
        let images = dml_triggers::InsertImages::for_table(self, meta)?;
        let sql = format!("{} RETURNING {}", target.sql, images.returning);
        let mut statement = self
            .conn
            .prepare(&sql)
            .map_err(|e| self.map_sqlite_err(e))?;
        let explicit_pos = explicit_id
            .and_then(|id| meta.columns.iter().position(|c| c.name.same_name(&id.name)));
        let mut range = None;
        let mut offset = 0i64;
        let mut last = None;
        let mut captured = Vec::with_capacity(rows.len());
        let step = if target
            .insert_flow
            .as_ref()
            .is_some_and(|flow| flow.shared_identity)
        {
            2
        } else {
            1
        };
        for (index, row) in rows.iter().enumerate() {
            self.check_attention()?;
            *attempts = i64::try_from(index + 1)
                .map_err(|_| SqlError::arithmetic_overflow("Bulk identity allocation count"))?;
            if offset == 0
                && let Some((oid, id)) = target.generated_identity.as_deref()
            {
                range = Some(self.identity_range(*oid, id)?);
            }
            if row.len() != target.width {
                return Err(SqlError::internal("Unexpected OUTPUT row width."));
            }
            let mut row_id = range.as_ref().map(|r| r.at(offset)).transpose()?;
            let generated = row_id.map(SqlValue::BigInt);
            let values = row
                .iter()
                .chain(&target.diagnostics)
                .chain(&generated)
                .map(sql_value_to_sqlite_param);
            let diagnose = |error: rusqlite::Error| {
                if foreign_key_errors::is_foreign_key_failure(&error)
                    && let Some(error) =
                        self.foreign_key_conflict(&target.sql, &values.clone().collect::<Vec<_>>())
                {
                    return error;
                }
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
                    && let Some(input) = target.diagnostic_input.as_deref()
                {
                    let params = values.clone().collect::<Vec<_>>();
                    return self.map_sqlite_err_inner(error, Some((input, &params)));
                }
                self.map_sqlite_err(error)
            };
            let mut result = statement
                .query(rusqlite::params_from_iter(values.clone()))
                .map_err(diagnose)?;
            if let Some(returned) = result.next().map_err(diagnose)? {
                let full_row = images.read(self, meta, returned)?;
                if let Some(pos) = explicit_pos.filter(|_| index + 1 == rows.len()) {
                    row_id = full_row[pos].as_i64()?;
                }
                captured.push(full_row);
            }
            if result.next().map_err(diagnose)?.is_some() {
                return Err(SqlError::internal(
                    "Unexpected additional bulk trigger row.",
                ));
            }
            last = row_id;
            offset = offset
                .checked_add(step)
                .ok_or_else(|| SqlError::arithmetic_overflow("Row offset exceeds BIGINT."))?;
        }
        Ok((last, captured))
    }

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
        let mut skipped = 0i64;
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
            if input.column_count() != flow.width.max(1) || input.parameter_count() > params.len() {
                return Err(SqlError::internal("Inconsistent bound INSERT input."));
            }
            let arguments = &params[..input.parameter_count()];
            let mut rows = input
                .query(rusqlite::params_from_iter(arguments))
                .map_err(storage)?;
            let mut destination = RowWriter::new(self, dest)?;
            let mut projected = Vec::with_capacity(bound.output_columns.len());
            while let Some(input_row) = rows.next().map_err(storage)? {
                for i in 0..flow.width {
                    let v = input_row.get_ref(i).map_err(storage)?;
                    write
                        .raw_bind_parameter(params.len() + i + 1, v)
                        .map_err(storage)?;
                }
                if let Some(range) = &flow.identity {
                    // The destination advances this offset only after success.
                    // A shared counter uses even and odd allocations in turn.
                    let id = range.at(destination.offset + skipped)?;
                    write
                        .raw_bind_parameter(params.len() + flow.width + 1, id)
                        .map_err(storage)?;
                }
                let mut result = write.raw_query();
                // A key with IGNORE_DUP_KEY can skip the row.
                let Some(row) = result.next().map_err(storage)? else {
                    skipped += 1;
                    continue;
                };
                projected.clear();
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
                let generated = destination.push(self, &projected, None)?;
                let dest_id = dest
                    .generates_identity
                    .then(|| generated.unwrap_or_else(|| self.conn.last_insert_rowid()));
                identity = dest_id.or(source_id);
                count = count
                    .checked_add(1)
                    .ok_or_else(|| SqlError::arithmetic_overflow("Write row count exceeds INT."))?;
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
