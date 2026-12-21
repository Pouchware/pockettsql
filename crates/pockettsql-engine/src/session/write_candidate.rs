//! Observe the candidate row after assignment conversion, without evaluating
//! a source query, sequence or UPDATE expression a second time.
use super::*;
use pockettsql_catalog::functions::WriteCandidate;

impl Session {
    pub(super) fn with_write_candidate(
        &mut self,
        table: &TableMeta,
        update: Option<&pockettsql_parser::UpdateStmt>,
        outputs: &mut Vec<ExecOutput>,
        execute: impl FnOnce(&mut Self, &mut Vec<ExecOutput>) -> Result<(), SqlError>,
    ) -> Result<(), SqlError> {
        let keys = self
            .conn
            .prepare_cached(
                "SELECT DISTINCT k.column_id FROM main.__sys_index_columns k
             JOIN main.__sys_indexes i ON i.object_id=k.object_id AND i.index_id=k.index_id
             JOIN main.__sys_columns c ON c.object_id=k.object_id AND c.column_id=k.column_id
             WHERE i.object_id=?1 AND i.is_unique=1 AND i.is_disabled=0
               AND k.key_ordinal>0 AND c.encryption_type IS NULL",
            )
            .and_then(|mut stmt| {
                stmt.query_map([table.object_id], |r| r.get::<_, i32>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|e| self.map_sqlite_err(e))?;
        let columns: Vec<_> = table
            .columns
            .iter()
            .filter(|c| keys.contains(&c.column_id) && c.masking_function.is_none())
            .map(|c| (c.name.clone(), c.sql_type.clone()))
            .collect();
        if columns.is_empty()
            || columns.len() > 126
            || update.is_some_and(|u| {
                !u.assignments
                    .iter()
                    .any(|(name, _)| columns.iter().any(|(c, _)| c.eq_ignore_ascii_case(name)))
            })
        {
            return execute(self, outputs);
        }
        // The TEMP trigger belongs to this connection only. Its creation and
        // removal share the write boundary, including rollback on cleanup errors.
        self.with_write_scope(true, outputs, |s, out| {
            let token: i64 = s.conn.query_row("SELECT random()", [], |r| r.get(0))
                .map_err(|e| s.map_sqlite_err(e))?;
            let trigger = sqlite_ident(&format!("__pql_candidate_{token}"));
            let (db, name) = table.physical_name.split_once('.').unwrap_or(("main", &table.physical_name));
            let args = columns.iter().map(|(c,_)| format!("NEW.{}",sqlite_ident(c))).collect::<Vec<_>>().join(",");
            let verb = if update.is_some() { "UPDATE" } else { "INSERT" };
            s.conn.execute_batch(&format!(
                "CREATE TEMP TRIGGER {trigger} BEFORE {verb} ON {}.{} BEGIN SELECT __pql_candidate({token},{args}); END;",
                sqlite_ident(db),sqlite_ident(name))).map_err(|e| s.map_sqlite_err(e))?;
            let previous = s.runtime.write().write_candidate.replace(WriteCandidate {
                object_id: table.object_id, token, columns, values: Vec::new()
            });
            let result = execute(s, out);
            s.runtime.write().write_candidate = previous;
            result?;
            s.conn.execute_batch(&format!("DROP TRIGGER temp.{trigger}")).map_err(|e| s.map_sqlite_err(e))
        })
    }

    pub(super) fn candidate_key(&self, oid: i64, columns: &[String]) -> Option<String> {
        let rt = self.runtime.read();
        let row = rt
            .write_candidate
            .as_ref()
            .filter(|row| row.object_id == oid)?;
        let mut parts = Vec::with_capacity(columns.len());
        for column in columns {
            let index = row
                .columns
                .iter()
                .position(|(name, _)| name.eq_ignore_ascii_case(column))?;
            let value =
                sqlite_value_to_sql_value(row.values.get(index)?.into(), &row.columns[index].1)
                    .ok()?;
            parts.push(if value.is_null() {
                "<NULL>".into()
            } else {
                value.to_display_string()
            });
        }
        Some(parts.join(", "))
    }
}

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
        assert!(s.runtime.read().write_candidate.is_none());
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
