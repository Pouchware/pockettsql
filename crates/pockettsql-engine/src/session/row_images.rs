//! The columns in the images of the rows that a statement writes.
use super::*;
use std::fmt::Debug;

/// Whether a text names the column, or lists all columns.
fn reads(text: &str, column: &str) -> bool {
    let word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$');
    let (lower, name) = (text.to_lowercase(), column.to_lowercase());
    lower.match_indices(&name).any(|(at, _)| {
        !lower[..at].ends_with(word) && !lower[at + name.len()..].starts_with(word)
    }) || lower.match_indices('*').any(|(at, _)| {
        // COUNT(*) and a product read no other column.
        let before = lower[..at].trim_end();
        let after = lower[at + 1..].trim_start();
        !before.ends_with('(') && (before.ends_with('.') || after.is_empty()
            || after.starts_with([',', ';', ')']) || after.starts_with("from") || after.starts_with("into"))
    })
}

impl Session {
    /// Whether `column` on `meta` is a persisted (stored) computed column,
    /// handling attached/foreign schema-qualified physical names.
    fn column_is_persisted(&self, meta: &TableMeta, column: &str) -> Result<bool, SqlError> {
        if let Some((schema, table)) = meta.physical_name.split_once('.') {
            self.conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo(?1, ?2) WHERE name=?3 COLLATE NOCASE AND hidden=3)",
                    params![table, schema, column],
                    |r| r.get(0),
                )
                .map_err(|e| self.map_sqlite_err(e))
        } else {
            pockettsql_binder::ddl::is_persisted(&self.conn, meta, column)
        }
    }

    /// Names of all non-persisted computed columns on `meta`.
    pub(crate) fn non_persisted_computed_columns(&self, meta: &TableMeta) -> Result<Vec<String>, SqlError> {
        let mut cols = Vec::new();
        for column in meta.columns.iter().filter(|c| c.is_computed) {
            if !self.column_is_persisted(meta, &column.name)? {
                cols.push(column.name.clone());
            }
        }
        Ok(cols)
    }

    /// Whether `meta` has at least one non-persisted computed column.
    pub(crate) fn has_non_persisted_computed(&self, meta: &TableMeta) -> Result<bool, SqlError> {
        for column in meta.columns.iter().filter(|c| c.is_computed) {
            if !self.column_is_persisted(meta, &column.name)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// When inserting into a table with a non-persisted computed column from a
    /// query or subquery, spool the lowered source rows into a SQLite `TEMP`
    /// table as raw `rusqlite::types::Value`s before the `INSERT` runs. This
    /// decouples reads of computed columns from the write statement without
    /// losing SQL Server types, hitting SQLite's variable limit, or altering
    /// compile-time validation or sequence interleaving.
    ///
    /// Returns the quoted `TEMP` table identifier to drop after the write.
    pub(crate) fn spool_insert_if_needed(
        &self,
        has_non_persisted_computed: bool,
        bound: &mut pockettsql_binder::BoundWrite,
    ) -> Result<Option<String>, SqlError> {
        if !has_non_persisted_computed {
            return Ok(None);
        }
        let Some(spool) = bound.insert_spool.take() else {
            return Ok(None);
        };
        self.evaluate_constants(bound.startup.as_deref(), &bound.params, &self.conn)?;
        bound.startup = None;

        // Prefix with `__tmp_` so `try_execute_via_write_coordinator` stays on `self.conn`.
        let temp_ident = sqlite_ident(&format!("__tmp_pql_ins_{}", uuid::Uuid::new_v4().simple()));
        let uses_flow = bound
            .output_into
            .as_ref()
            .is_some_and(|dest| dest.insert_flow.is_some());
        let (source_sql, width) = if let Some(flow) = bound
            .output_into
            .as_ref()
            .and_then(|dest| dest.insert_flow.as_ref())
        {
            (flow.input.clone(), flow.width.max(1))
        } else {
            (spool.source, spool.width.max(1))
        };

        let col_list = (0..width).map(|i| format!("c{i}")).collect::<Vec<_>>().join(", ");
        let slots = vec!["?"; width].join(", ");
        self.conn
            .execute_batch(&format!("CREATE TEMP TABLE {temp_ident}({col_list})"))
            .map_err(|e| self.map_sqlite_err(e))?;

        let spool_res = (|| -> Result<(), SqlError> {
            let sqlite_params: Vec<rusqlite::types::Value> = bound
                .params
                .iter()
                .map(sql_value_to_sqlite_param)
                .collect();
            let mut src = self
                .conn
                .prepare(&source_sql)
                .map_err(|e| self.map_sqlite_err(e))?;
            let param_count = src.parameter_count().min(sqlite_params.len());
            for (i, val) in sqlite_params[..param_count].iter().enumerate() {
                src.raw_bind_parameter(i + 1, val)
                    .map_err(|e| self.map_sqlite_err(e))?;
            }
            let mut dst = self
                .conn
                .prepare(&format!("INSERT INTO temp.{temp_ident} VALUES({slots})"))
                .map_err(|e| self.map_sqlite_err(e))?;
            let mut rows = src.raw_query();
            let mut values = Vec::with_capacity(width);
            while let Some(row) = rows
                .next()
                .map_err(|e| self.map_sqlite_err_for_write(e, bound))?
            {
                self.check_attention()?;
                values.clear();
                for i in 0..width {
                    values.push(
                        row.get::<_, rusqlite::types::Value>(i)
                            .map_err(|e| self.map_sqlite_err(e))?,
                    );
                }
                dst.execute(rusqlite::params_from_iter(values.iter()))
                    .map_err(|e| self.map_sqlite_err(e))?;
            }
            Ok(())
        })();

        if let Err(err) = spool_res {
            let _ = self
                .conn
                .execute_batch(&format!("DROP TABLE IF EXISTS temp.{temp_ident}"));
            return Err(err);
        }

        if uses_flow {
            if let Some(flow) = bound
                .output_into
                .as_mut()
                .and_then(|dest| dest.insert_flow.as_mut())
            {
                flow.input = format!("SELECT {col_list} FROM temp.{temp_ident}");
            }
        } else {
            bound.sql = format!(
                "{} SELECT {col_list} FROM temp.{temp_ident}{}",
                spool.header, spool.returning
            );
            let needed = self
                .conn
                .prepare(&bound.sql)
                .map_err(|e| self.map_sqlite_err(e))?
                .parameter_count();
            bound.params.truncate(needed);
            bound.param_origins.truncate(needed);
        }
        Ok(Some(temp_ident))
    }

    /// The columns of a table in SQL, with NULL for a computed column that
    /// neither `reads_col` nor a trigger reads.
    pub(crate) fn image_columns_with(
        &self,
        meta: &TableMeta,
        prefix: &str,
        mut reads_col: impl FnMut(&str) -> bool,
    ) -> Result<Vec<String>, SqlError> {
        let mut names: Vec<String> = meta.columns.iter().map(|c| format!("{prefix}{}", sqlite_ident(&c.name))).collect();
        if !meta.columns.iter().any(|c| c.is_computed) || meta.versioning != pockettsql_catalog::schema::Versioning::Off {
            return Ok(names);
        }
        let triggers = self.triggers_for_table_cached(meta.object_id)?;
        for (name, column) in names.iter_mut().zip(&meta.columns).filter(|(_, c)| c.is_computed) {
            let read = reads_col(&column.name) || triggers.iter().any(|t| !t.is_disabled && reads(&t.definition, &column.name));
            if !read && !self.column_is_persisted(meta, &column.name)? {
                "NULL".clone_into(name);
            }
        }
        Ok(names)
    }

    /// The columns of a table in SQL, with NULL for a computed column that
    /// neither the statement nor a trigger reads. Its expression can fail, and
    /// on the server the write does not evaluate it.
    pub(crate) fn image_columns(&self, meta: &TableMeta, statement: &dyn Debug, prefix: &str) -> Result<Vec<String>, SqlError> {
        let statement = format!("{statement:?}");
        let wildcard = statement.contains("Wildcard");
        self.image_columns_with(meta, prefix, |col| wildcard || reads(&statement, col))
    }
}

#[cfg(test)]
mod tests {
    use super::reads;

    #[test]
    fn a_product_or_a_count_is_not_a_list_of_columns() {
        for text in ["select * from inserted", "select i.*, 1 from t", "SELECT D FROM t", "select [d] from t", "select *\ninto #t"] {
            assert!(reads(text, "d"), "{text}");
        }
        for text in ["select count(*) from inserted", "select a * b from t", "select id, dd, @d from t"] {
            assert!(!reads(text, "d"), "{text}");
        }
    }
}
