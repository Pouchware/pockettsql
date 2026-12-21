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

// These statements can share the current storage transaction. USE,
// transaction control and options that change transaction ownership cannot.
fn local_statement(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Select(_)
        | Stmt::Insert(_)
        | Stmt::Update(_)
        | Stmt::Delete(_)
        | Stmt::Merge(_)
        | Stmt::Declare(_)
        | Stmt::SetVar { .. }
        | Stmt::SelectAssign(_)
        | Stmt::NoOp => true,
        Stmt::SetOption(opt) => [
            "NOCOUNT",
            "XACT_ABORT",
            "NOEXEC",
            "PARSEONLY",
            "SHOWPLAN_TEXT",
            "SHOWPLAN_XML",
            "SHOWPLAN_ALL",
        ]
        .iter()
        .any(|name| opt.option.eq_ignore_ascii_case(name)),
        _ => false,
    }
}

fn read_only_tail(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Select(s) if s.body.into_target().is_none()) || matches!(stmt, Stmt::NoOp)
}

impl Session {
    /// Apply one complete journal entry. A normal client can consume result
    /// sets following a statement error, but a replay cursor cannot skip it.
    pub fn apply_replay_unit(&mut self, sql: &str) -> Result<(), SqlError> {
        if !self.archiving_suppressed
            || !self.replication_suppressed
            || self.trancount != 0
            || !self.conn.is_autocommit()
        {
            return Err(SqlError::internal("Replay requires an idle replay session"));
        }
        for output in self.execute_batch(sql)? {
            if let super::ExecOutput::Error(error) = output {
                return Err(error);
            }
        }
        if self.trancount != 0 || !self.conn.is_autocommit() || self.pending_bulk.is_some() {
            return Err(SqlError::internal(
                "Incomplete transaction or bulk payload in replay entry",
            ));
        }
        Ok(())
    }

    pub(super) fn replay_archive(
        &self,
        canonical: &str,
        entries: impl IntoIterator<Item = pockettsql_catalog::WalEntry>,
    ) -> Result<(), SqlError> {
        let mut entries = entries.into_iter().peekable();
        if entries.peek().is_none() {
            return Ok(());
        }
        let mut replay = Self::new_replay_session(
            self.instance.clone(),
            canonical,
            self.metrics.clone(),
            self.parse_cache.clone(),
        )?;
        for entry in entries {
            // Consecutive units may originate from unrelated connections.
            // Preserve scope within an entry, including GO-separated requests.
            replay.reset_connection(false)?;
            replay.apply_replay_unit(&entry.sql)?;
            if !replay.current_db().eq_ignore_ascii_case(canonical) {
                return Err(SqlError::internal(
                    "Replay changed the restore target database",
                ));
            }
            pockettsql_catalog::Instance::advance_restore_position(&replay.conn, entry.seq)?;
        }
        Ok(())
    }

    pub(super) fn replay_enabled(&self) -> bool {
        (!self.archiving_suppressed && self.instance.has_wal_archiver())
            || (!self.replication_suppressed && self.instance.has_replication_hook())
    }

    pub(super) fn needs_replica_boundary(&self, parsed: &ParsedBatchEntry) -> bool {
        parsed.has_write
            && !self.in_execute_batch
            && !self.replication_suppressed
            && self.instance.has_replication_hook()
            && self.trancount == 0
            && !self.implicit_transactions
            && !self.skips_request(parsed)
            && parsed
                .batches
                .iter()
                .flat_map(|b| &b.statements)
                .all(local_statement)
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
        let mut statements = parsed.batches.iter().flat_map(|b| &b.statements);
        while let Some(stmt) = statements.next() {
            match stmt {
                Stmt::BeginTran { .. } => depth += 1,
                Stmt::CommitTran { .. } if depth > 1 => depth -= 1,
                Stmt::CommitTran { .. } if depth == 1 && statements.clone().all(read_only_tail) => {
                    if self.journal.writes || parsed.has_write {
                        self.journal.final_request = Some(sql.to_owned());
                        return true;
                    }
                }
                Stmt::SaveTran { .. } if depth > 0 => {}
                _ if local_statement(stmt)
                    && (depth > 0 || !crate::engine::stmt_contains_write(stmt)) => {}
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
        let exit_mode = self.execution_mode();
        let pending = &mut self.journal;
        if pending.sql.is_empty() {
            pending.db = db.to_owned();
        } else {
            pending.sql.push_str("\nGO\n");
        }
        pending.sql.push_str(sql);
        exit_mode.reset_after_request(&mut pending.sql);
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
