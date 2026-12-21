use super::{ParsedBatchEntry, Session, SqlError, Stmt};

/// Transaction control changes replay semantics even though it does not
/// require write permission. Preserve the caller's variable scopes with GO.
#[derive(Default)]
pub(super) struct Journal {
    db: String,
    sql: String,
    writes: bool,
}

impl Session {
    pub(super) fn replay_enabled(&self) -> bool {
        (!self.archiving_suppressed && self.instance.has_wal_archiver())
            || (!self.replication_suppressed && self.instance.has_replication_hook())
    }

    pub(super) fn replay_request(&self, parsed: &ParsedBatchEntry) -> bool {
        if self.in_execute_batch || !self.replay_enabled() {
            return false;
        }
        let mut statements = parsed.batches.iter().flat_map(|batch| &batch.statements);
        if parsed.has_write {
            // INSERT BULK negotiates metadata. Only its payload is a write.
            statements.any(|s| !matches!(s, Stmt::InsertBulk { .. }))
        } else {
            statements.any(|s| {
                matches!(
                    s,
                    Stmt::BeginTran { .. }
                        | Stmt::SaveTran { .. }
                        | Stmt::CommitTran { .. }
                        | Stmt::RollbackTran { .. }
                )
            })
        }
    }

    pub(super) fn journal_request(
        &mut self,
        db: &str,
        sql: &str,
        writes: bool,
    ) -> Result<(), SqlError> {
        if self.trancount == 0 && self.journal.sql.is_empty() {
            return if writes {
                self.publish_write(db, sql)
            } else {
                Ok(())
            };
        }
        let pending = &mut self.journal;
        if pending.sql.is_empty() {
            pending.db = db.to_owned();
        } else {
            pending.sql.push_str("\nGO\n");
        }
        pending.sql.push_str(sql);
        pending.writes |= writes;
        if self.trancount == 0 {
            let ready = std::mem::take(&mut self.journal);
            if ready.writes {
                self.publish_write(&ready.db, &ready.sql)?;
            }
        }
        Ok(())
    }

    // TDS transaction manager packets have no enclosing SQL text.
    pub(super) fn journal_control(
        &mut self,
        command: &str,
        name: Option<&str>,
    ) -> Result<(), SqlError> {
        if self.in_execute_batch || !self.replay_enabled() {
            return Ok(());
        }
        let sql = match name {
            Some(n) => format!("{command} [{}];", n.replace(']', "]]")),
            None => format!("{command};"),
        };
        self.journal_request(&self.current_db(), &sql, false)
    }
}
