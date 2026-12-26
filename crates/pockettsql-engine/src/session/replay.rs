use pockettsql_types::collation::Name;
use super::{ParsedBatchEntry, Session, SqlError, SqlType, Stmt, Expr, helpers::render_tsql_literal};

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
        Stmt::DbccCheckIdent { table, reseed: Some(Expr::Int(_)), .. } => {
            table.parts.len() <= 2 && !table.table_name().starts_with(['#', '@'])
        }
        Stmt::Select(_)
        | Stmt::Insert(_)
        | Stmt::Update(_)
        | Stmt::Delete(_)
        | Stmt::Merge(_)
        | Stmt::Declare(_)
        | Stmt::SetVar { .. }
        | Stmt::SelectAssign(_)
        | Stmt::Throw(_)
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
        .any(|name| opt.option.same_name(name)),
        _ => false,
    }
}

// A split write carries variable values, not the statements that computed
// them. Accept only types whose literal restores the same declared value.
fn scalar_input(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Declare(vars) => vars.iter().all(|v| {
            v.table_type.is_none()
                && matches!(
                    v.sql_type,
                    SqlType::Bit
                        | SqlType::TinyInt
                        | SqlType::SmallInt
                        | SqlType::Int
                        | SqlType::BigInt
                        | SqlType::Real
                        | SqlType::Float
                        | SqlType::Decimal { .. }
                        | SqlType::Numeric { .. }
                        | SqlType::Money
                        | SqlType::SmallMoney
                        | SqlType::Char(_)
                        | SqlType::VarChar(_)
                        | SqlType::NChar(_)
                        | SqlType::NVarChar(_)
                        | SqlType::Binary(_)
                        | SqlType::VarBinary(_)
                        | SqlType::UniqueIdentifier
                        | SqlType::Date
                        | SqlType::Time(_)
                        | SqlType::DateTime
                        | SqlType::SmallDateTime
                        | SqlType::DateTime2(_)
                        | SqlType::DateTimeOffset(_)
                )
        }),
        Stmt::SetVar { .. } | Stmt::SelectAssign(_) => true,
        // Neither option changes the effect of a write that succeeded alone.
        Stmt::SetOption(opt) => {
            opt.option.eq_ignore_ascii_case("NOCOUNT")
                || opt.option.eq_ignore_ascii_case("XACT_ABORT")
        }
        _ => false,
    }
}

fn local_batch(parsed: &ParsedBatchEntry) -> bool {
    parsed
        .batches
        .iter()
        .flat_map(|b| &b.statements)
        .all(local_statement)
}

fn read_only_tail(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Select(s) if s.body.into_target().is_none()) || matches!(stmt, Stmt::NoOp)
}

#[derive(Clone, Copy)]
pub(super) enum Checkpoint {
    Archive(u64),
    Follower([u8; 32]),
}

// A replay record may be played by a fresh session or an unrelated
// follower. SQL text alone cannot reproduce the preceding statement.
// The marker is deliberately invalid SQL so old readers fail closed.
const INPUT_FRAME: &str = "!PQL-STMT-1 ";

#[derive(Clone, Copy)]
pub(super) struct StatementInputs {
    scope: Option<i64>,
    identity: Option<i64>,
    rows: i32,
    error: i32,
}

impl StatementInputs {
    pub(super) fn capture(s: &Session) -> Self {
        Self { scope: s.cold().scope_identity, identity: s.cold().last_identity, rows: s.rowcount, error: s.last_error }
    }

    pub(super) fn restore(self, s: &mut Session) {
        let c = s.cold_mut();
        c.scope_identity = self.scope;
        c.last_identity = self.identity;
        s.rowcount = self.rows;
        s.last_error = self.error;
    }

    fn encode(self, sql: &str) -> Result<String, SqlError> {
        let header = serde_json::to_string(&(self.scope, self.identity, self.rows, self.error))
            .map_err(|_| SqlError::internal("Cannot encode replay inputs"))?;
        Ok(format!("{INPUT_FRAME}{header}\n{sql}"))
    }

    fn decode(record: &str) -> Result<(Option<Self>, &str), SqlError> {
        let Some(frame) = record.strip_prefix(INPUT_FRAME) else { return Ok((None, record)) };
        let invalid = || SqlError::internal("Invalid statement replay inputs");
        let (header, sql) = frame.split_once('\n').ok_or_else(invalid)?;
        let (scope, identity, rows, error) = serde_json::from_str(header).map_err(|_| invalid())?;
        Ok((Some(Self { scope, identity, rows, error }), sql))
    }
}

impl Session {
    pub(super) fn record_checkpoint(&self, checkpoint: Checkpoint) -> Result<(), SqlError> {
        match checkpoint {
            Checkpoint::Archive(seq) => {
                pockettsql_catalog::Instance::advance_restore_position(&self.conn, seq)
            }
            Checkpoint::Follower(receipt) => {
                self.conn.execute_batch("CREATE TABLE IF NOT EXISTS main.__sys_raft_receipt (
                    id INTEGER PRIMARY KEY CHECK(id=1), receipt BLOB NOT NULL CHECK(length(receipt)=32))")
                    .map_err(|e| self.map_sqlite_err(e))?;
                let changes = self
                    .conn
                    .execute(
                        "INSERT OR REPLACE INTO main.__sys_raft_receipt VALUES(1, ?1)",
                        [&receipt[..]],
                    )
                    .map_err(|e| self.map_sqlite_err(e))?;
                if changes != 1 {
                    return Err(SqlError::internal("Failed to record follower receipt"));
                }
                Ok(())
            }
        }
    }

    /// Missing or unreadable evidence must prevent automatic recovery.
    pub fn verify_follower_receipt(&self, receipt: &[u8; 32]) -> Result<(), SqlError> {
        let found: bool = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM main.__sys_raft_receipt WHERE id=1 AND receipt=?1)",
                [&receipt[..]],
                |r| r.get(0),
            )
            .map_err(|e| self.map_sqlite_err(e))?;
        if !found {
            return Err(SqlError::internal("Follower receipt mismatch"));
        }
        Ok(())
    }

    /// Only single-database units with an atomic storage boundary can
    /// attest to durable completion. Mixed batches still execute normally.
    pub fn apply_follower_unit(
        &mut self,
        sql: &str,
        receipt: Option<[u8; 32]>,
    ) -> Result<bool, SqlError> {
        let (inputs, sql) = StatementInputs::decode(sql)?;
        let parsed = self.parse_cached(sql)?;
        let atomic = self.local_replay(&parsed) || self.terminal_replay(&parsed);
        let db = self.current_db();
        let checkpoint = receipt
            .filter(|_| atomic)
            .map(|id| (db.as_str(), Checkpoint::Follower(id)));
        self.apply_parsed_unit(sql, checkpoint, &parsed, inputs)?;
        Ok(atomic)
    }

    fn local_replay(&self, parsed: &ParsedBatchEntry) -> bool {
        parsed.has_write && !self.implicit_transactions && local_batch(parsed)
    }

    fn terminal_replay(&self, parsed: &ParsedBatchEntry) -> bool {
        self.has_terminal_commit(parsed, |stmt| matches!(stmt, Stmt::NoOp))
    }

    /// Apply one complete journal entry. A normal client can consume result
    /// sets following a statement error, but a replay cursor cannot skip it.
    pub fn apply_replay_unit(&mut self, sql: &str) -> Result<(), SqlError> {
        self.apply_unit(sql, None)
    }

    fn apply_unit(
        &mut self,
        sql: &str,
        restore: Option<(&str, Checkpoint)>,
    ) -> Result<(), SqlError> {
        let (inputs, sql) = StatementInputs::decode(sql)?;
        let parsed = self.parse_cached(sql)?;
        self.apply_parsed_unit(sql, restore, &parsed, inputs)
    }

    fn apply_parsed_unit(
        &mut self,
        sql: &str,
        restore: Option<(&str, Checkpoint)>,
        parsed: &ParsedBatchEntry,
        inputs: Option<StatementInputs>,
    ) -> Result<(), SqlError> {
        let _collation = self.enter_database_collation();
        if !self.archiving_suppressed
            || !self.replication_suppressed
            || self.cold().pending_bulk.is_some()
            || self.transaction.depth() != 0
            || !self.conn.is_autocommit()
        {
            return Err(SqlError::internal("Replay requires an idle replay session"));
        }
        if inputs.is_some() {
            let [batch] = parsed.batches.as_slice() else {
                return Err(SqlError::internal("Expected one replay batch"));
            };
            let Some((write, prelude)) = batch.statements.split_last() else {
                return Err(SqlError::internal("Missing replay statement"));
            };
            if !self.local_replay(parsed) || !crate::engine::stmt_contains_write(write)
                || !prelude.iter().all(|stmt| matches!(stmt, Stmt::Declare(_) | Stmt::SetOption(_)))
            {
                return Err(SqlError::internal("Invalid replay statement boundary"));
            }
        }
        // Match the private boundary used by the leader. Explicit transaction
        // control must retain its own BEGIN, savepoints and COMMIT.
        let result = if self.local_replay(parsed) {
            let previous = inputs.map(|_| StatementInputs::capture(self));
            let outcome = self.with_replica_boundary(|s| {
                s.cold_mut().replay_inputs = inputs;
                let result = s.execute_unit(sql, restore);
                let missed = s.cold_mut().replay_inputs.take().is_some();
                result?;
                if missed {
                    return Err(SqlError::internal("Replay did not consume statement inputs"));
                }
                Ok(())
            });
            if let Some(previous) = previous {
                previous.restore(self);
            }
            outcome
        } else if let Some((db, checkpoint)) = restore
            && self.current_db().same_name(db)
            && self.terminal_replay(parsed)
        {
            // Only a terminal outer COMMIT can safely acknowledge the entry.
            self.cold_mut().checkpoint_at_commit = Some(checkpoint);
            let outcome = self.execute_unit(sql, None);
            let skipped = self.cold_mut().checkpoint_at_commit.take().is_some();
            if outcome.is_ok() && skipped {
                Err(SqlError::internal(
                    "Restore did not reach the expected COMMIT",
                ))
            } else {
                outcome
            }
        } else {
            self.execute_unit(sql, restore)
        };
        if result.is_err() {
            self.cancel_pending_bulk();
            if self.transaction.depth() > 0 {
                self.rollback_after_error()?;
            }
        }
        result
    }

    fn execute_unit(
        &mut self,
        sql: &str,
        restore: Option<(&str, Checkpoint)>,
    ) -> Result<(), SqlError> {
        for output in self.execute_batch(sql)? {
            if let super::ExecOutput::Error(error) = output {
                return Err(error);
            }
        }
        if self.transaction.depth() != 0
            || self.conn.is_autocommit() == self.cold().replica_boundary
            || self.cold().pending_bulk.is_some()
        {
            return Err(SqlError::internal(
                "Incomplete transaction or bulk payload in replay entry",
            ));
        }
        if let Some((canonical, checkpoint)) = restore {
            if !self.current_db().same_name(canonical) {
                return Err(SqlError::internal(
                    "Replay changed the restore target database",
                ));
            }
            self.record_checkpoint(checkpoint)?;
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
            self.shared.metrics.clone(),
            self.shared.parse_cache.clone(),
        )?;
        for entry in entries {
            // Consecutive units may originate from unrelated connections.
            // Preserve scope within an entry, including GO-separated requests.
            replay.reset_connection(false)?;
            replay.apply_unit(
                &entry.sql,
                Some((canonical, Checkpoint::Archive(entry.seq))),
            )?;
        }
        Ok(())
    }

    pub(super) fn replay_enabled(&self) -> bool {
        (!self.archiving_suppressed && self.instance.has_wal_archiver())
            || (!self.replication_suppressed && self.instance.has_replication_hook())
    }

    // Keep a single variable scope and statement error policy, but never
    // turn a list of autocommit statements into one storage transaction.
    pub(super) fn statement_publication(&self, parsed: &ParsedBatchEntry) -> bool {
        self.needs_replica_boundary(parsed)
            && parsed.batches.len() == 1
            // SET PARSEONLY belongs to the whole batch.
            && parsed.batches[0].parse_only.is_none()
            && parsed.batches[0].statements.len() > 1
            && parsed.batches[0].statements.iter().all(|stmt| matches!(stmt,
                Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_) | Stmt::Merge(_)
                | Stmt::Select(_) | Stmt::Throw(_) | Stmt::NoOp) || scalar_input(stmt))
    }

    /// Record the registers and referenced variables as they are before
    /// this write. Reevaluating earlier statements could read newer data.
    pub(super) fn statement_record(&self, sql: &str) -> Result<String, SqlError> {
        let mut names = std::collections::BTreeSet::new();
        // Matches in strings and comments only add an unused declaration.
        for (at, _) in sql.match_indices('@') {
            let name = sql[at + 1..]
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                .unwrap_or_default();
            names.insert(name.name_key());
        }
        let mut record = String::new();
        for name in names {
            if let Some((ty, value)) = self.cold().vars.get(&name) {
                record.push_str(&format!(
                    "DECLARE @{name} {} = {};\n",
                    ty.serialize_spec(),
                    render_tsql_literal(value)
                ));
            }
        }
        record.push_str(sql);
        StatementInputs::capture(self).encode(&record)
    }

    pub(super) fn publication_sources(&self, parsed: &ParsedBatchEntry, original: &str, replay: &str)
        -> Result<Option<Vec<String>>, SqlError>
    {
        if !self.statement_publication(parsed) {
            return Ok(None);
        }
        let prelude = replay.strip_suffix(original)
            .ok_or_else(|| SqlError::internal("Missing replay request source."))?;
        let parts = pockettsql_parser::parser::statement_sources(
            original, self.quoted_identifier, &parsed.batches[0].statements)?;
        Ok(Some(parts.into_iter().map(|part| format!("{prelude}{part}")).collect()))
    }

    pub(super) fn needs_replica_boundary(&self, parsed: &ParsedBatchEntry) -> bool {
        parsed.has_write
            && !self.in_execute_batch
            && self.replay_enabled()
            && self.transaction.depth() == 0
            && !self.implicit_transactions
            && !self.skips_request(parsed)
            && local_batch(parsed)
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

    // After a full rollback the only durable effects of the transaction
    // are retained counters. Replaying the original DML as well would
    // allocate twice, or even publish rows from a split request.
    pub(super) fn rolled_back_request(&self, parsed: &ParsedBatchEntry, entry_depth: i32) -> bool {
        if self.transaction.depth() != 0 {
            return false;
        }
        let mut depth = entry_depth;
        let mut statements = parsed.batches.iter().flat_map(|b| &b.statements);
        while let Some(stmt) = statements.next() {
            match stmt {
                Stmt::BeginTran { .. } => depth += 1,
                Stmt::CommitTran { .. } if depth > 1 => depth -= 1,
                Stmt::SaveTran { .. } if depth > 0 => {}
                Stmt::RollbackTran { .. } if depth > 0 => return statements.all(read_only_tail),
                _ if local_statement(stmt)
                    && (depth > 0 || !crate::engine::stmt_contains_write(stmt)) => {}
                _ => return false,
            }
        }
        false
    }

    // A terminal COMMIT can be published while storage is still private.
    // Do not move statements that follow a commit into the transaction.
    pub(super) fn arm_terminal_commit(&mut self, parsed: &ParsedBatchEntry, sql: &str) -> bool {
        if !self.replay_enabled()
            || self.in_execute_batch
        {
            return false;
        }
        if (self.cold().journal.writes || parsed.has_write)
            && self.has_terminal_commit(parsed, read_only_tail)
        {
            self.cold_mut().journal.final_request = Some(sql.to_owned());
            return true;
        }
        false
    }

    fn has_terminal_commit(&self, parsed: &ParsedBatchEntry, tail: fn(&Stmt) -> bool) -> bool {
        let mut depth = self.transaction.depth();
        let mut statements = parsed.batches.iter().flat_map(|b| &b.statements);
        while let Some(stmt) = statements.next() {
            match stmt {
                // Driver BEGIN records inherited isolation before the first
                // transaction. This prelude does not change storage ownership.
                Stmt::SetOption(opt) if depth == 0
                    && opt.option.eq_ignore_ascii_case("TRANSACTION ISOLATION LEVEL") => {}
                Stmt::BeginTran { .. } => depth += 1,
                Stmt::CommitTran { .. } if depth > 1 => depth -= 1,
                Stmt::CommitTran { .. } if depth == 1 => return statements.all(tail),
                Stmt::SaveTran { .. } if depth > 0 => {}
                _ if local_statement(stmt)
                    && (depth > 0 || !crate::engine::stmt_contains_write(stmt)) => {}
                _ => return false,
            }
        }
        false
    }

    pub(super) fn disarm_terminal_commit(&mut self, armed: bool) -> bool {
        armed && self.cold_mut().journal.final_request.take().is_none()
    }

    pub(super) fn vote_explicit_commit(&mut self) -> Result<(), SqlError> {
        if !self.replay_enabled()
            || self.cold().trigger_depth > 0
        {
            return Ok(());
        }
        let ending = if let Some(sql) = self.cold_mut().journal.final_request.take() {
            sql
        } else if !self.in_execute_batch && self.cold().journal.writes {
            "COMMIT TRANSACTION;".to_owned()
        } else {
            return Ok(());
        };
        let mut ready = std::mem::take(&mut self.cold_mut().journal);
        if ready.sql.is_empty() {
            ready.db = self.current_db();
        } else {
            ready.sql.push_str("\nGO\n");
        }
        ready.sql.push_str(&ending);
        self.cold_mut().replica_boundary = true;
        let result = self.publish_write(&ready.db, &ready.sql);
        self.cold_mut().replica_boundary = false;
        result
    }

    // SQL Server can keep earlier statements committable after a terminal
    // error. A later COMMIT must never publish a journal missing that prefix.
    pub(super) fn journal_failed_request(
        &mut self,
        db: &str,
        original: &str,
        replay: &str,
        parsed: &ParsedBatchEntry,
        completed: usize,
        entry_depth: i32,
    ) -> Result<(), SqlError> {
        if self.transaction.doomed() || (entry_depth > 0 && self.transaction.depth() == 0) {
            return Ok(());
        }
        let statements = || parsed.batches.iter().flat_map(|b| b.statements.iter());
        // Only approve a local commit when the failing statement itself
        // cannot have changed storage. A failed vote never sets the flag.
        if self.cold().replica_boundary && !matches!(statements().nth(completed), Some(Stmt::Throw(_))) {
            return Ok(());
        }
        let mut prefix = statements().take(completed);
        let writes = prefix.clone().any(crate::engine::stmt_contains_write);
        let control = prefix.any(|s| matches!(s, Stmt::BeginTran { .. } | Stmt::SaveTran { .. }
            | Stmt::CommitTran { .. } | Stmt::RollbackTran { .. }));
        // A rollback must never be serialized as a successful prefix.
        if self.transaction.depth() == 0 && (control || self.implicit_transactions) {
            return Ok(());
        }
        // An incomplete compound statement may itself have executed writes.
        // Do not guess which nested operations succeeded.
        if self.transaction.depth() > 0 && statements().nth(completed).is_some_and(|s| !local_statement(s)
            && crate::engine::stmt_contains_write(s)) {
            self.journal_failed();
            return Err(SqlError::internal("Cannot journal a partially executed compound statement. Roll back the transaction."));
        }
        if !writes && !control {
            return Ok(());
        }
        let result = (|| {
            let offset = pockettsql_parser::parser::statement_start(original, self.quoted_identifier, completed)?;
            let prelude = replay.strip_suffix(original)
                .ok_or_else(|| SqlError::internal("Missing replay request source."))?;
            let source = original.get(..offset)
                .ok_or_else(|| SqlError::internal("Invalid replay statement boundary."))?;
            let check = pockettsql_parser::parse_batches_with_options(source, self.quoted_identifier)?;
            if !check.iter().flat_map(|b| b.statements.iter()).eq(statements().take(completed)) {
                return Err(SqlError::internal("Replay statement prefix changed during parsing."));
            }
            self.journal_request(db, &format!("{prelude}{source}"), writes)
        })();
        if result.is_ok() && self.cold().replica_boundary && writes {
            self.cold_mut().approved_prefix = true;
        } else if result.is_err() && self.transaction.depth() > 0 {
            self.journal_failed();
        }
        result
    }

    pub(super) fn journal_request(
        &mut self,
        db: &str,
        sql: &str,
        writes: bool,
    ) -> Result<(), SqlError> {
        if self.transaction.depth() == 0 && self.cold().journal.sql.is_empty() {
            return if writes {
                self.publish_write(db, sql)
            } else {
                Ok(())
            };
        }
        let exit_mode = self.execution_mode();
        let pending = &mut self.cold_mut().journal;
        if pending.sql.is_empty() {
            pending.db = db.to_owned();
        } else {
            pending.sql.push_str("\nGO\n");
        }
        pending.sql.push_str(sql);
        exit_mode.reset_after_request(&mut pending.sql);
        pending.writes |= writes;
        if self.transaction.depth() == 0 {
            let ready = std::mem::take(&mut self.cold_mut().journal);
            if ready.writes {
                self.publish_write(&ready.db, &ready.sql)?;
            }
        }
        Ok(())
    }

    // TDS transaction manager packets have no enclosing SQL text.
    pub(super) fn journal_begin(&mut self, name: Option<&str>) -> Result<(), SqlError> {
        use pockettsql_catalog::IsolationLevel::*;
        if self.in_execute_batch || !self.replay_enabled() {
            return Ok(());
        }
        // Driver requests have no SQL text. Include inherited isolation too,
        // since successive entries can come from different connections.
        let level = match self.isolation_level {
            ReadUncommitted => "READ UNCOMMITTED",
            ReadCommitted | ReadCommittedSnapshot => "READ COMMITTED",
            RepeatableRead => "REPEATABLE READ",
            Serializable => "SERIALIZABLE",
            Snapshot => "SNAPSHOT",
        };
        self.journal_control(
            &format!("SET TRANSACTION ISOLATION LEVEL {level}; BEGIN TRANSACTION"),
            name,
        )
    }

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

#[cfg(test)]
mod tests {
    use crate::Engine;
    use pockettsql_catalog::Instance;
    use pockettsql_types::{ExecOutput, SqlValue};

    #[test]
    fn local_writes_and_restore_position_commit_together() {
        for sql in [
            "INSERT t VALUES(1)",
            "BEGIN TRAN; INSERT t VALUES(1); COMMIT",
            "BEGIN TRAN; BEGIN TRAN; INSERT t VALUES(1); COMMIT\nGO\nCOMMIT",
        ] {
            check_position(sql);
        }
    }

    fn check_position(sql: &str) {
        let engine = Engine::new(Instance::in_memory().unwrap());
        let mut s = engine.open_session("master", "sa").unwrap();
        s.execute_batch("CREATE TABLE t(i INT)").unwrap();
        s.conn
            .execute_batch(
                "CREATE TABLE __sys_restore_position(id INTEGER PRIMARY KEY, archive_seq INTEGER);
            INSERT INTO __sys_restore_position VALUES(1, 4)",
            )
            .unwrap();
        s.set_replay_mode(true);
        let err = s
            .apply_unit(sql, Some(("master", super::Checkpoint::Archive(4))))
            .unwrap_err();
        assert!(err.message.contains("Invalid restore sequence"), "{err:?}");
        s.apply_unit(sql, Some(("master", super::Checkpoint::Archive(5))))
            .unwrap();
        let out = s.execute_batch("SELECT i FROM t").unwrap();
        let ExecOutput::ResultSet(rows) = &out[0] else {
            panic!()
        };
        assert_eq!(rows.rows, vec![vec![SqlValue::Int(1)]]);
        let pos: i64 = s
            .conn
            .query_row(
                "SELECT archive_seq FROM __sys_restore_position WHERE id=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pos, 5);
    }
}
