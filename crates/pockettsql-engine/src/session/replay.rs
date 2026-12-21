use super::{ParsedBatchEntry, Session, SqlError, Stmt};

/// Transaction control changes replay semantics even though it does not
/// require write permission. Preserve the caller's variable scopes with GO.
#[derive(Default)]
pub(super) struct Journal {
    db: String,
    sql: String,
    writes: bool,
    final_request: Option<String>,
}

impl Session {
    pub(super) fn replay_enabled(&self) -> bool {
        (!self.archiving_suppressed && self.instance.has_wal_archiver())
            || (!self.replication_suppressed && self.instance.has_replication_hook())
    }

    pub(super) fn skips_request(&self, parsed: &ParsedBatchEntry) -> bool {
        let statements = parsed.batches.iter().flat_map(|b| &b.statements);
        if self.noexec || self.parseonly {
            return !statements.clone().any(|stmt| matches!(stmt, Stmt::SetOption(opt)
                if opt.value.eq_ignore_ascii_case("OFF") &&
                   (opt.option.eq_ignore_ascii_case("NOEXEC") || opt.option.eq_ignore_ascii_case("PARSEONLY"))));
        }
        (self.showplan_text || self.showplan_xml || self.showplan_all)
            && statements
                .filter(|s| crate::engine::stmt_contains_write(s))
                .all(|s| matches!(s, Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_)))
            && !parsed.batches.iter().flat_map(|b| &b.statements).any(|s| {
                matches!(
                    s,
                    Stmt::SetOption(_)
                        | Stmt::CommitTran { .. }
                        | Stmt::BeginTran { .. }
                        | Stmt::RollbackTran { .. }
                        | Stmt::SaveTran { .. }
                )
            })
    }

    pub(super) fn needs_replica_boundary(&self, parsed: &ParsedBatchEntry) -> bool {
        parsed.has_write
            && !self.in_execute_batch
            && !self.replication_suppressed
            && self.instance.has_replication_hook()
            && self.trancount == 0
            && !self.implicit_transactions
            && !self.skips_request(parsed)
            && parsed.batches.iter().flat_map(|b| &b.statements).all(|s| {
                matches!(
                    s,
                    Stmt::Insert(_)
                        | Stmt::Update(_)
                        | Stmt::Delete(_)
                        | Stmt::Merge(_)
                        | Stmt::Declare(_)
                        | Stmt::SetVar { .. }
                        | Stmt::NoOp
                )
            })
    }

    pub(super) fn replay_request(&self, parsed: &ParsedBatchEntry) -> bool {
        if self.in_execute_batch || !self.replay_enabled() || self.skips_request(parsed) {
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

    // A terminal COMMIT can be published while storage is still private.
    // Do not move statements that follow a commit into the transaction.
    pub(super) fn arm_terminal_commit(&mut self, parsed: &ParsedBatchEntry, sql: &str) -> bool {
        if self.replication_suppressed
            || self.in_execute_batch
            || !self.instance.has_replication_hook()
        {
            return false;
        }
        let mut depth = self.trancount;
        let mut statements = parsed.batches.iter().flat_map(|b| &b.statements).peekable();
        while let Some(stmt) = statements.next() {
            match stmt {
                Stmt::BeginTran { .. } => depth += 1,
                Stmt::CommitTran { .. } if depth > 1 => depth -= 1,
                Stmt::CommitTran { .. } if depth == 1 && statements.peek().is_none() => {
                    if self.journal.writes || parsed.has_write {
                        self.journal.final_request = Some(sql.to_owned());
                        return true;
                    }
                }
                Stmt::Insert(_)
                | Stmt::Update(_)
                | Stmt::Delete(_)
                | Stmt::Merge(_)
                | Stmt::SaveTran { .. }
                    if depth > 0 => {}
                Stmt::Declare(_) | Stmt::SetVar { .. } | Stmt::NoOp => {}
                _ => return false,
            }
        }
        false
    }

    pub(super) fn disarm_terminal_commit(&mut self, armed: bool) -> bool {
        armed && self.journal.final_request.take().is_none()
    }

    pub(super) fn vote_explicit_commit(&mut self) -> Result<(), SqlError> {
        if self.replication_suppressed
            || !self.instance.has_replication_hook()
            || self.trigger_depth > 0
        {
            return Ok(());
        }
        let ending = if let Some(sql) = self.journal.final_request.take() {
            sql
        } else if !self.in_execute_batch && self.journal.writes {
            "COMMIT TRANSACTION;".to_owned()
        } else {
            return Ok(());
        };
        let mut ready = std::mem::take(&mut self.journal);
        if ready.sql.is_empty() {
            ready.db = self.current_db();
        } else {
            ready.sql.push_str("\nGO\n");
        }
        ready.sql.push_str(&ending);
        self.replica_boundary = true;
        let result = self.publish_write(&ready.db, &ready.sql);
        self.replica_boundary = false;
        result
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
