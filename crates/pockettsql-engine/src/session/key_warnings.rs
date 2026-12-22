//! Warnings about index keys whose longest value exceeds the limit.
use super::*;
use pockettsql_catalog::schema::retry_locked;

/// The keys of a table by index id: name, whether it is clustered, longest value.
type Keys = Vec<(i64, String, bool, i32)>;

impl Session {
    /// Run a statement that can add indexes to `table` and report its long keys first.
    ///
    /// The change is stored before the second read of the catalog. That read must
    /// wait for a lock, because an error would make the caller repeat the change.
    pub(super) fn with_key_warnings(
        &mut self, table: &ObjectName, outputs: &mut Vec<ExecOutput>,
        execute: impl FnOnce(&mut Self, &mut Vec<ExecOutput>) -> Result<FlowSignal, SqlError>,
    ) -> Result<FlowSignal, SqlError> {
        if is_temp_or_var_obj(table) {
            return execute(self, outputs);
        }
        let before = retry_locked(|| self.index_keys(table))?;
        let start = outputs.len();
        let signal = execute(self, outputs)?;
        let mut added = retry_locked(|| self.index_keys(table))?;
        added.retain(|key| !before.iter().any(|old| old.0 == key.0 && old.1 == key.1));
        let warnings = added.into_iter().filter_map(|(_, name, clustered, size)| {
            let limit = pockettsql_binder::ddl::key_size_limit(clustered);
            let kind = if clustered { "clustered" } else { "nonclustered" };
            (size > limit).then(|| ExecOutput::info(1945, 0, 1, format!(
                "Warning! The maximum key length for a {kind} index is {limit} bytes. The index '{name}' has maximum length of {size} bytes. For some combination of large values, the insert/update operation will fail.")))
        }).collect::<Vec<_>>();
        outputs.splice(start..start, warnings);
        Ok(signal)
    }

    /// The clustered index comes first, then the newest.
    fn index_keys(&self, table: &ObjectName) -> Result<Keys, SqlError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT i.index_id, i.name, i.is_clustered, SUM(MAX(c.max_length, 0))
             FROM __sys_tables t JOIN __sys_schemas s ON s.schema_id=t.schema_id
             JOIN __sys_indexes i ON i.object_id=t.object_id
             JOIN __sys_index_columns k ON k.object_id=i.object_id AND k.index_id=i.index_id AND k.key_ordinal>0
             JOIN __sys_columns c ON c.object_id=k.object_id AND c.column_id=k.column_id
             WHERE s.name=?1 COLLATE SQL_Latin1_General_CP1_CI_AS AND t.name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS
               AND i.name IS NOT NULL
             GROUP BY i.index_id ORDER BY i.is_clustered DESC, i.index_id DESC"
        ).map_err(|e| self.map_sqlite_err(e))?;
        stmt.query_map(params![table.schema_name().unwrap_or("dbo"), table.table_name()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<bool>>(2)?.unwrap_or(false), r.get(3)?)))
            .and_then(|rows| rows.collect()).map_err(|e| self.map_sqlite_err(e))
    }
}
