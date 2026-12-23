use super::*;

/// Extra conditions required to move an ordinary table write out of the
/// dispatcher. The caller must still validate the statement and session.
pub(super) struct WriteTarget {
    pub physical: String,
    pub filegroup: String,
    pub has_foreign_keys: bool,
}

impl Session {
    pub(super) fn simple_write_target(&self, oid: i64) -> Result<Option<WriteTarget>, SqlError> {
        let (physical, filegroup, complex, has_foreign_keys): (String, String, bool, bool) =
            self.conn.prepare_cached(
                "SELECT physical_name, COALESCE(filegroup, 'PRIMARY'),
                    EXISTS(SELECT 1 FROM main.__sys_ct_tables WHERE object_id=?1)
                    OR EXISTS(SELECT 1 FROM main.__sys_cdc_tables WHERE source_object_id=?1)
                    OR EXISTS(SELECT 1 FROM main.__sys_columns
                              WHERE object_id=?1 AND column_encryption_key_id IS NOT NULL)
                    OR EXISTS(SELECT 1 FROM main.__sys_check_constraints
                              WHERE parent_object_id=?1 AND is_disabled=1)
                    OR EXISTS(SELECT 1 FROM main.__sys_fks
                              WHERE (parent_object_id=?1 OR referenced_object_id=?1) AND is_disabled=1)
                    OR (EXISTS(SELECT 1 FROM main.__sys_fks WHERE referenced_object_id=?1
                               AND (delete_referential_action<>0 OR update_referential_action<>0))
                        AND EXISTS(SELECT 1 FROM main.__sys_triggers WHERE parent_class=1)),
                    EXISTS(SELECT 1 FROM main.__sys_fks
                           WHERE parent_object_id=?1 OR referenced_object_id=?1)
                 FROM main.__sys_tables WHERE object_id=?1"
            ).and_then(|mut stmt| stmt.query_row([oid], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))))
            .map_err(|e| self.map_sqlite_err(e))?;
        if complex {
            return Ok(None);
        }
        let (schema, table) = physical.split_once('.').unwrap_or(("main", &physical));
        let sql = format!(
            "SELECT EXISTS(SELECT 1 FROM {}.sqlite_master WHERE type='trigger' AND tbl_name=?1 COLLATE NOCASE)",
            sqlite_ident(schema)
        );
        let triggered: bool = self
            .conn
            .prepare_cached(&sql)
            .and_then(|mut stmt| stmt.query_row([table], |r| r.get(0)))
            .map_err(|e| self.map_sqlite_err(e))?;
        Ok((!triggered).then_some(WriteTarget {
            physical,
            filegroup,
            has_foreign_keys,
        }))
    }
}
