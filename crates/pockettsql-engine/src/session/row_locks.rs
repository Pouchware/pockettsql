//! The locks that a statement takes on tables and rows before it runs.
//!
//! SQLite has no row locks, so the rows come from a query that returns the row
//! keys of the statement. A table has an intent lock for the locks on its rows,
//! a scan locks every row, and a range also locks the space for new rows.
use std::collections::BTreeSet;

use pockettsql_binder::binder::from_with_target;
use pockettsql_binder::plan_delete;
use pockettsql_catalog::locks::LockWait;
use pockettsql_catalog::storage_wait::StorageWait;
use pockettsql_parser::{Cte, Join, JoinType, MergeStmt, MergeWhen, ReadQuery};

use super::*;

const ROW_KEY: &str = "__pockettsql_tgt_rowid";
/// How long a transaction waits for a writer that does not end.
const QUEUE_MS: i64 = 1000;
/// SQL Server locks the table instead of more rows than this.
const ESCALATION: usize = 5000;

/// The rows that a statement writes.
pub(super) struct WrittenRows<'a> {
    pub target: &'a ObjectName,
    pub alias: Option<&'a str>,
    pub from: &'a [TableRef],
    pub ctes: &'a [Cte],
    pub filter: Option<&'a Expr>,
    pub top: Option<&'a pockettsql_parser::TopClause>,
    pub hints: &'a [String],
}

/// What a read asks of the locks of one table.
#[derive(Clone, Copy)]
struct Request {
    mode: LockMode,
    /// Until the end of the transaction, or only while the statement reads.
    keep: bool,
    /// New rows cannot appear in what the statement has read.
    range: bool,
    /// Lock the table instead of its rows.
    table: Option<LockMode>,
    every_row: bool,
    skip: bool,
    nowait: bool,
}

/// How SQLite finds the rows of a table.
#[derive(Clone, Copy, PartialEq)]
enum Access {
    Scan,
    Seek,
    /// By a value for every column of a unique key.
    Unique,
}

struct Found {
    rows: BTreeSet<i64>,
    access: Access,
}

fn asks(hints: &[String], names: &[&str]) -> bool {
    hints.iter().any(|h| names.contains(&h.as_str()))
}

fn relation_name(factor: &TableFactor) -> Option<(&ObjectName, &str, &[String])> {
    let TableFactor::Table { name, alias, hints, system_time: None, .. } = factor else { return None };
    Some((name, alias.as_deref().unwrap_or(name.table_name()), hints))
}

fn is_busy(error: &SqlError) -> bool {
    error.origin == pockettsql_types::error::ErrorOrigin::StorageLock
}

fn is_timeout(error: &SqlError) -> bool {
    error.number == 1222
}

/// Releases the locks of a bulk load outside of a transaction.
pub(super) struct BulkLocks(Arc<pockettsql_catalog::Instance>, u64);

impl Drop for BulkLocks {
    fn drop(&mut self) {
        self.0.lock_manager.release_all(self.1);
    }
}

impl Session {
    pub(super) fn lock_bulk_rows(&mut self, oid: i64) -> Result<Option<BulkLocks>, SqlError> {
        if !self.locks_matter() {
            return Ok(None);
        }
        let locks = (self.transaction.depth() == 0).then(|| BulkLocks(Arc::clone(&self.instance), self.session_id));
        self.lock_added_rows(oid, false)?;
        Ok(locks)
    }

    fn locks_matter(&self) -> bool {
        self.transaction.depth() > 0 || self.lock_timeout_ms >= 0
            || self.instance.lock_manager.has_holders()
            || self.instance.snapshot_manager.has_snapshot_activity()
    }

    /// Run a statement with the locks that it needs. Outside of a transaction
    /// they end with the statement.
    pub(super) fn with_statement_locks<T>(
        &mut self, stmt: &Stmt, run: impl FnOnce(&mut Self) -> Result<T, SqlError>,
    ) -> Result<T, SqlError> {
        let outer = std::mem::take(&mut self.statement_locks);
        let skipped = std::mem::take(&mut self.runtime.write().skipped_rows);
        let result = self.lock_statement(stmt).and_then(|()| run(self));
        let locked = std::mem::replace(&mut self.statement_locks, outer);
        self.runtime.write().skipped_rows = skipped;
        if locked && self.transaction.depth() == 0 {
            self.instance.lock_manager.release_all(self.session_id);
        }
        result
    }

    fn lock_statement(&mut self, stmt: &Stmt) -> Result<(), SqlError> {
        if !self.locks_matter() || self.fmtonly || self.showplan_text || self.showplan_xml || self.showplan_all {
            return Ok(());
        }
        // A cursor reads its rows when it opens, and a loop before every pass.
        if !matches!(stmt, Stmt::DeclareCursor { .. } | Stmt::DeclareCursorVar(_) | Stmt::SetCursorVar { .. } | Stmt::While { .. }) {
            self.lock_queries(&stmt.read_queries())?;
        }
        match stmt {
            Stmt::Insert(insert) => self.lock_new_rows(&insert.table, &insert.hints),
            Stmt::Merge(merge) => self.lock_merged_rows(merge),
            Stmt::TruncateTable { name, .. } => {
                let Some(table) = self.lockable(name)? else { return Ok(()) };
                self.keep(LockKey::table(&self.current_db_cached, table.object_id), LockMode::Exclusive, None).map(drop)
            }
            _ => Ok(()),
        }.map_err(|error| self.write_lock_error(error))
    }

    /// The table that a name means, unless its rows need no locks.
    fn lockable(&self, name: &ObjectName) -> Result<Option<TableMeta>, SqlError> {
        if is_temp_or_var_obj(name) || self.is_foreign(name) {
            return Ok(None);
        }
        Ok(self.find_table_cached(name.schema_name().unwrap_or("dbo"), name.table_name())?.filter(|t| t.object_id > 0))
    }

    /// Return whether another session was in the way.
    fn keep(&mut self, key: LockKey, mode: LockMode, wait: Option<i64>) -> Result<bool, SqlError> {
        let waited = self.giving_way(|s, gives_way| {
            let wait = wait.map_or_else(|| s.lock_wait(), LockWait::from).giving_way(gives_way);
            s.instance.lock_manager.hold(s.session_id, key.clone(), mode, wait)
        })?;
        self.statement_locks = true;
        Ok(waited)
    }

    fn take(&mut self, key: LockKey, mode: LockMode, request: &Request) -> Result<bool, SqlError> {
        let wait = request.nowait.then_some(0);
        if request.keep {
            return self.keep(key, mode, wait);
        }
        self.pass(&key, mode, wait)
    }

    fn pass(&mut self, key: &LockKey, mode: LockMode, wait: Option<i64>) -> Result<bool, SqlError> {
        self.giving_way(|s, gives_way| {
            let wait = wait.map_or_else(|| s.lock_wait(), LockWait::from).giving_way(gives_way);
            s.instance.lock_manager.pass(s.session_id, key.clone(), mode, wait)
        })
    }

    /// SQLite has one writer for each file, so sessions can deadlock that do
    /// not on SQL Server. A session that waits for its turn to write, but has
    /// not written, lets the others go first. A statement outside of a
    /// transaction can do so too, because it can run again.
    fn giving_way(&mut self, wait: impl Fn(&Self, bool) -> Result<bool, SqlError>) -> Result<bool, SqlError> {
        let writer = LockKey::writer(&self.current_db_cached);
        let reserved = self.transaction.depth() > 0 && self.instance.lock_manager.has(self.session_id, &writer) && !self.has_written();
        match wait(self, reserved || self.runs_again()) {
            Err(error) if reserved && error.number == 1205 => {
                self.instance.lock_manager.release(self.session_id, &writer);
                self.tx_resources.queued_as_writer = false;
                wait(self, false).map(|_| true)
            }
            result => result,
        }
    }

    fn has_written(&self) -> bool {
        self.transaction.storage_active()
            && !matches!(self.conn.transaction_state(Some("main")), Ok(rusqlite::TransactionState::None | rusqlite::TransactionState::Read))
    }

    /// Whether a statement can release its locks and start again.
    pub(super) fn runs_again(&self) -> bool {
        self.transaction.depth() == 0 && self.trigger_depth == 0 && self.open_boundaries == 0
    }

    /// Wait to be the only writer. The lock manager then sees who waits for
    /// whom, which SQLite cannot tell.
    pub(super) fn take_writer(&mut self) -> Result<(), SqlError> {
        let wait = LockWait::interruptible(self.storage_limit().as_millis() as i64, &self.cancel_flag).giving_way(self.runs_again());
        self.instance.lock_manager.hold(self.session_id, LockKey::writer(&self.current_db_cached), LockMode::Exclusive, wait)?;
        self.statement_locks = true;
        Ok(())
    }

    /// A transaction that is going to write is best the writer before it locks
    /// rows. It waits while the others make progress. A transaction that stays
    /// open can be independent, and then this one goes on without its turn.
    fn queue_as_writer(&mut self) -> Result<(), SqlError> {
        if self.transaction.depth() == 0 || self.tx_resources.queued_as_writer
            || !self.instance.lock_manager.others_have_locks(self.session_id)
        {
            return Ok(());
        }
        self.tx_resources.queued_as_writer = true;
        let locks = &self.instance.lock_manager;
        let writer = LockKey::writer(&self.current_db_cached);
        let limit = self.storage_limit();
        let start = std::time::Instant::now();
        loop {
            let releases = locks.releases();
            let left = limit.saturating_sub(start.elapsed()).as_millis() as i64;
            let wait = LockWait::interruptible(left.min(QUEUE_MS), &self.cancel_flag).giving_way(true);
            match locks.hold(self.session_id, writer.clone(), LockMode::Exclusive, wait) {
                Err(error) if error.number == 1222 && left > 0 && releases != locks.releases() => {}
                Err(error) if !matches!(error.number, 1205 | 1222) => return Err(error),
                _ => return Ok(()),
            }
        }
    }

    /// The rows are locked, and the statement is going to write them.
    fn start_writing(&mut self) -> Result<(), SqlError> {
        // Without storage the transaction keeps the writes for now.
        if self.transaction.depth() > 0 && !self.transaction.storage_active() {
            return Ok(());
        }
        self.take_writer()?;
        self.upgrade_storage()
    }

    /// Make sure that the storage transaction can write later.
    pub(super) fn start_writing_early(&mut self) -> Result<(), SqlError> {
        if self.isolation_level == IsolationLevel::Snapshot
            || matches!(self.conn.transaction_state(Some("main")), Ok(rusqlite::TransactionState::Write))
        {
            return Ok(());
        }
        self.take_writer()?;
        match self.probe_writer() {
            Err(error) if is_busy(&error) && self.restart_as_writer()? => Ok(()),
            result => result,
        }
    }

    fn upgrade_storage(&self) -> Result<(), SqlError> {
        // What the transaction has read can be too old to write. Find out
        // before the statement makes temporary objects: SQLite loads the whole
        // schema again after it has rolled back one of them.
        if matches!(self.conn.transaction_state(Some("main")), Ok(rusqlite::TransactionState::Read)) {
            self.probe_writer()?;
        }
        Ok(())
    }

    fn probe_writer(&self) -> Result<(), SqlError> {
        self.conn.prepare_cached("DELETE FROM main.__sys_schemas WHERE 0").and_then(|mut probe| probe.execute([]))
            .map(drop).map_err(|e| self.map_sqlite_err(e))
    }

    /// What the hints and the isolation level ask for, or None for a read
    /// that takes no locks.
    fn request(&self, hints: &[String], query: &ReadQuery<'_>) -> Option<Request> {
        let explicit = self.transaction.depth() > 0;
        let exclusive = asks(hints, &["XLOCK", "TABLOCKX"]);
        let update = asks(hints, &["UPDLOCK"]);
        let level = if asks(hints, &["READCOMMITTED", "READCOMMITTEDLOCK"]) { IsolationLevel::ReadCommitted } else { self.isolation_level };
        let range = asks(hints, &["HOLDLOCK", "SERIALIZABLE"]) || level == IsolationLevel::Serializable;
        let repeatable = range || asks(hints, &["REPEATABLEREAD"]) || level == IsolationLevel::RepeatableRead;
        let strong = exclusive || update || repeatable;
        if asks(hints, &["NOLOCK", "READUNCOMMITTED"]) || (level == IsolationLevel::ReadUncommitted && !strong) {
            return None;
        }
        let whole = asks(hints, &["TABLOCK", "TABLOCKX"]);
        if !strong && !whole {
            // A read of row versions does not wait.
            let versions = level != IsolationLevel::ReadCommitted
                || (self.instance.snapshot_manager.db_flags(&self.current_db_cached).1 && !asks(hints, &["READCOMMITTEDLOCK"]));
            if versions || !self.instance.lock_manager.has_holders() {
                return None;
            }
        }
        // TOP 0 reads nothing, so only TABLOCKX and a range lock the table for
        // the rest of the transaction.
        let removed = whole && !range && !asks(hints, &["TABLOCKX"])
            && matches!(query.top.map(|t| &*t.expr), Some(Expr::Int(n)) if n == "0");
        let mode = if exclusive { LockMode::Exclusive } else if update { LockMode::Update } else { LockMode::Shared };
        Some(Request {
            mode,
            keep: explicit && strong && !removed,
            range,
            table: whole.then_some(if mode == LockMode::Shared { LockMode::Shared } else { LockMode::Exclusive }),
            every_row: strong && asks(hints, &["PAGLOCK"]),
            skip: asks(hints, &["READPAST"]),
            nowait: asks(hints, &["NOWAIT"]),
        })
    }

    pub(super) fn lock_reads(&mut self, queries: &[ReadQuery<'_>]) -> Result<(), SqlError> {
        if self.locks_matter() { self.lock_queries(queries) } else { Ok(()) }
    }

    fn lock_queries(&mut self, queries: &[ReadQuery<'_>]) -> Result<(), SqlError> {
        for query in queries {
            let written = match query.target {
                Some((target, alias)) => Some(from_with_target(target, alias, &query.from)?),
                None => None,
            };
            let from = written.as_ref().map_or(&*query.from, |(from, _)| from.as_slice());
            for (name, qualifier, hints) in from.iter().flat_map(TableRef::relations).filter_map(relation_name) {
                if written.as_ref().is_some_and(|(_, target)| target.eq_ignore_ascii_case(qualifier))
                    || (name.parts.len() == 1 && query.ctes.iter().any(|c| c.name.same_name(name.table_name())))
                {
                    continue;
                }
                let Some(request) = self.request(hints, query) else { continue };
                let Some(table) = self.lockable(name)? else {
                    // The rows behind a view have no locks, so storage must
                    // keep them as they are.
                    if request.keep && !is_temp_or_var_obj(name) {
                        self.materialize_storage(false)?;
                    }
                    continue;
                };
                self.lock_read(query, from, &table, qualifier, request)?;
            }
        }
        Ok(())
    }

    fn lock_read(
        &mut self, query: &ReadQuery<'_>, from: &[TableRef], table: &TableMeta, qualifier: &str, request: Request,
    ) -> Result<(), SqlError> {
        let db = self.current_db();
        let oid = table.object_id;
        let gap = |mode| if mode == LockMode::Shared { LockMode::Shared } else { LockMode::Update };
        if request.keep && !request.skip && request.mode != LockMode::Shared {
            self.queue_as_writer()?;
        }
        if let Some(mode) = request.table {
            return self.take(LockKey::table(&db, oid), mode, &request).map(drop);
        }
        self.take(LockKey::table(&db, oid), request.mode.intent(), &request)?;
        if request.skip {
            return self.lock_free_rows(&db, table, request.mode, request.keep, |s| {
                s.patiently(|s| s.find_read_rows(query, from, table, qualifier)).map(|found| found.map_or_else(BTreeSet::new, |f| f.rows))
            });
        }
        let alone = matches!(from, [entry] if entry.joins.is_empty());
        if request.every_row || (alone && query.filter.is_none() && query.top.is_none()) {
            self.take(LockKey::every_row(&db, oid), request.mode, &request)?;
            if request.range {
                self.take(LockKey::gap(&db, oid), gap(request.mode), &request)?;
            }
            return Ok(());
        }
        let mut held = BTreeSet::new();
        loop {
            let releases = self.instance.lock_manager.releases();
            let Some(found) = self.patiently(|s| s.find_read_rows(query, from, table, qualifier))? else {
                // The query needs a row of another query. Reading waits for
                // nothing then, but a lock must cover what it can read.
                if request.keep {
                    self.take(LockKey::every_row(&db, oid), request.mode, &request)?;
                    if request.range {
                        self.take(LockKey::gap(&db, oid), gap(request.mode), &request)?;
                    }
                }
                return Ok(());
            };
            if !held.is_empty() && found.rows.is_subset(&held) {
                return Ok(());
            }
            let mut waited = false;
            let scan = found.access == Access::Scan;
            if scan {
                let probe = Request { keep: request.keep && request.range, ..request };
                waited |= self.take(LockKey::every_row(&db, oid), request.mode, &probe)?;
            }
            if !(scan && (request.range || !request.keep)) {
                for row in &found.rows {
                    waited |= self.take(LockKey::row(&db, oid, row.to_string()), request.mode, &request)?;
                }
            }
            if request.range && !(found.access == Access::Unique && !found.rows.is_empty()) {
                waited |= self.take(LockKey::gap(&db, oid), gap(request.mode), &request)?;
            }
            // The rows can be others after a wait.
            if !waited && releases == self.instance.lock_manager.releases() {
                return Ok(());
            }
            held.extend(found.rows);
        }
    }

    /// READPAST: read only the rows that no other session has locked.
    fn lock_free_rows(
        &mut self, db: &str, table: &TableMeta, mode: LockMode, keep: bool,
        find: impl Fn(&mut Self) -> Result<BTreeSet<i64>, SqlError>,
    ) -> Result<(), SqlError> {
        let mut held = BTreeSet::new();
        loop {
            let releases = self.instance.lock_manager.releases();
            let locked = self.instance.lock_manager.locked_rows(self.session_id, db, table.object_id, mode);
            {
                let mut runtime = self.runtime.write();
                let skipped = runtime.skipped_rows.entry(table.object_id).or_default();
                skipped.every |= locked.every;
                skipped.rows.extend(locked.rows);
            }
            if !keep {
                return Ok(());
            }
            let mut lost = false;
            let rows = find(self)?;
            if rows.is_subset(&held) {
                return Ok(());
            }
            for row in rows {
                match self.keep(LockKey::row(db, table.object_id, row.to_string()), mode, Some(0)) {
                    Ok(_) => { held.insert(row); }
                    // Another session was faster.
                    Err(error) if is_timeout(&error) => lost = true,
                    Err(error) => return Err(error),
                }
            }
            if !lost && releases == self.instance.lock_manager.releases() {
                return Ok(());
            }
        }
    }

    /// Repeat a look at the rows while another session writes to the file.
    fn patiently<T>(&mut self, look: impl Fn(&mut Self) -> Result<T, SqlError>) -> Result<T, SqlError> {
        let mut attempt = 0;
        loop {
            match look(self) {
                Err(error) if is_busy(&error) && StorageWait::pause(attempt) => {
                    attempt += 1;
                    self.look_for_writer(0)?;
                }
                result => {
                    self.check_attention()?;
                    return result;
                }
            }
        }
    }

    /// Wait for the writer of the file, which can wait for a row of this
    /// session. Return whether there is none.
    pub(super) fn look_for_writer(&mut self, ms: i64) -> Result<bool, SqlError> {
        match self.pass(&LockKey::writer(&self.current_db()), LockMode::Shared, Some(ms)) {
            Ok(_) => Ok(true),
            Err(error) if is_timeout(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// The rows of one table that a query reads. None when it cannot run alone.
    fn find_read_rows(
        &mut self, query: &ReadQuery<'_>, from: &[TableRef], table: &TableMeta, qualifier: &str,
    ) -> Result<Option<Found>, SqlError> {
        let select = |limited: bool| SelectStmt {
            ctes: query.ctes.iter().map(|&c| c.clone()).collect(),
            xml_namespaces: Vec::new(),
            body: SetExpr::Query(QuerySpec {
                distinct: false,
                top: query.top.filter(|_| limited).cloned(),
                projection: vec![SelectItem::Expr {
                    expr: Expr::CompoundIdent(vec![qualifier.to_owned(), ROW_KEY.into()]), alias: None,
                }],
                into: None,
                from: from.to_vec(),
                where_clause: query.filter.cloned(),
                group_by: Vec::new(),
                group_by_sets: None,
                having: None,
                window_defs: Vec::new(),
            }),
            order_by: if limited { query.order_by.to_vec() } else { Vec::new() },
            offset: None,
            fetch: None,
            for_json: None,
            for_xml: None,
            max_recursion: None,
            query_hints: Default::default(),
        };
        let select = [query.top.is_some(), false].map(select);
        let names: Vec<_> = select[1].table_references().into_iter().cloned().collect();
        let committed = self.committed_reader(&names.iter().collect::<Vec<_>>())?;
        let reader = committed.as_ref().unwrap_or(&self.conn);
        // The order can name a column of the select list.
        let bound = match bind_select(&select[0], reader, self) {
            Err(error) if !is_busy(&error) => bind_select(&select[1], reader, self),
            bound => bound,
        };
        let found = match bound {
            Ok(b) => self.find_rows(reader, &b.sql, &b.params, table, qualifier, query.top.is_some()),
            Err(error) if is_busy(&error) => Err(error),
            Err(_) => Ok(None),
        };
        self.return_committed_reader(committed);
        found
    }

    fn find_rows(
        &self, reader: &Connection, sql: &str, params: &[SqlValue], table: &TableMeta, qualifier: &str, limited: bool,
    ) -> Result<Option<Found>, SqlError> {
        let args: Vec<_> = params.iter().map(sql_value_to_sqlite_param).collect();
        let rows = || -> rusqlite::Result<BTreeSet<i64>> {
            let mut stmt = reader.prepare(sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(&args), |r| r.get::<_, Option<i64>>(0))?;
            rows.filter_map(Result::transpose).collect()
        };
        let rows = match rows().map_err(|e| self.map_sqlite_err(e)) {
            Ok(rows) => rows,
            Err(error) if is_busy(&error) || error.is_attention() => return Err(error),
            // The statement itself reports the error.
            Err(_) => return Ok(None),
        };
        let access = self.table_access(reader, sql, &args, table, qualifier, limited).unwrap_or(Access::Scan);
        Ok(Some(Found { rows, access }))
    }

    fn table_access(
        &self, reader: &Connection, sql: &str, args: &[rusqlite::types::Value], table: &TableMeta, qualifier: &str, limited: bool,
    ) -> rusqlite::Result<Access> {
        let mut stmt = reader.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let steps = stmt.query_map(rusqlite::params_from_iter(args), |r| r.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let step = steps.iter().find_map(|step| {
            let (verb, rest) = step.split_once(' ')?;
            let named = [qualifier, &table.physical_name].iter().any(|name| rest.get(..name.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(name)) && matches!(rest.as_bytes().get(name.len()), None | Some(b' ')));
            (named && matches!(verb, "SCAN" | "SEARCH")).then_some((verb, rest))
        });
        let Some((verb, rest)) = step else { return Ok(Access::Scan) };
        if verb == "SCAN" {
            // TOP stops at the last row that it returns.
            let sorted = steps.iter().any(|step| step.contains("USE TEMP B-TREE"));
            return Ok(if limited && !sorted { Access::Seek } else { Access::Scan });
        }
        if rest.ends_with("(rowid=?)") {
            return Ok(Access::Unique);
        }
        let Some((_, index)) = rest.split_once(" INDEX ") else { return Ok(Access::Seek) };
        let Some((index, terms)) = index.rsplit_once(" (") else { return Ok(Access::Seek) };
        if terms.contains(['<', '>']) {
            return Ok(Access::Seek);
        }
        let columns: Option<i64> = reader.query_row(
            "SELECT (SELECT COUNT(*) FROM pragma_index_info(l.name)) FROM pragma_index_list(?1) l WHERE l.name = ?2 AND l.\"unique\"",
            params![table.physical_name, index], |r| r.get(0)).optional()?;
        let bound = i64::try_from(terms.matches("=?").count()).unwrap_or(i64::MAX);
        Ok(if columns == Some(bound) { Access::Unique } else { Access::Seek })
    }

    /// Lock the rows that an UPDATE, DELETE or MERGE writes.
    pub(super) fn lock_written_rows(&mut self, written: &WrittenRows<'_>) -> Result<(), SqlError> {
        if !self.locks_matter() || is_temp_or_var_obj(written.target) {
            return Ok(());
        }
        self.queue_as_writer().and_then(|()| self.lock_writes(written)).and_then(|()| self.start_writing())
            .map_err(|error| self.write_lock_error(error))
    }

    fn lock_writes(&mut self, written: &WrittenRows<'_>) -> Result<(), SqlError> {
        let (from, name) = match from_with_target(written.target, written.alias, written.from) {
            Ok(found) => found,
            // The statement itself reports the error.
            Err(_) => return Ok(()),
        };
        let named = from.iter().flat_map(TableRef::relations).filter_map(relation_name)
            .find(|(_, qualifier, _)| qualifier.eq_ignore_ascii_case(&name));
        let mut hints = written.hints.to_vec();
        hints.extend(named.iter().flat_map(|(_, _, hints)| hints.iter().cloned()));
        if named.is_some_and(|(name, _, _)| is_temp_or_var_obj(name) || self.is_foreign(name)) {
            return Ok(());
        }
        // An UPDATE writes the rows that a DELETE with the same clauses would.
        let keys = DeleteStmt {
            hints: written.hints.to_vec(), ctes: written.ctes.to_vec(), top: written.top.cloned(), target: written.target.clone(),
            alias: written.alias.map(str::to_owned), output: None, from: written.from.to_vec(),
            where_clause: written.filter.cloned(), max_recursion: None,
        };
        let plan = self.patiently(|s| match plan_delete(&keys, &s.conn, s) {
            Err(error) if is_busy(&error) => Err(error),
            plan => Ok(plan),
        })?;
        let table = match plan {
            Ok(plan) => plan.target,
            Err(_) => match named.map(|(name, _, _)| self.lockable(name)).transpose()?.flatten() {
                Some(table) => table,
                None => return Ok(()),
            },
        };
        if table.object_id <= 0 {
            return Ok(());
        }
        let (db, oid) = (self.current_db(), table.object_id);
        let find = |s: &mut Self| s.patiently(|s| match plan_delete(&keys, &s.conn, s) {
            Ok(plan) => s.find_rows(&s.conn, &plan.sql, &plan.params, &table, &name, written.top.is_some()),
            Err(error) if is_busy(&error) => Err(error),
            Err(_) => Ok(None),
        });
        if asks(&hints, &["TABLOCK", "TABLOCKX"]) {
            self.keep(LockKey::table(&db, oid), LockMode::Exclusive, None)?;
            let rows = find(self)?.map(|f| f.rows);
            return self.touch(&table, rows.as_ref());
        }
        self.keep(LockKey::table(&db, oid), LockMode::IntentExclusive, None)?;
        if asks(&hints, &["READPAST"]) {
            self.lock_free_rows(&db, &table, LockMode::Update, true, |s| Ok(find(s)?.map_or_else(BTreeSet::new, |f| f.rows)))?;
        }
        let range = asks(&hints, &["HOLDLOCK", "SERIALIZABLE"]) || self.isolation_level == IsolationLevel::Serializable;
        // The query of a CTE or view has locked the rows that it looks at.
        let direct = named.is_some_and(|(name, _, _)| !written.ctes.iter().any(|c| c.name.same_name(name.table_name()))
            && name.table_name().same_name(&table.table_name));
        let looks = direct && !asks(&hints, &["READPAST"]);
        let mut held = BTreeSet::new();
        loop {
            let releases = self.instance.lock_manager.releases();
            let Some(found) = find(self)? else {
                self.keep(LockKey::every_row(&db, oid), LockMode::Exclusive, None)?;
                return self.touch(&table, None);
            };
            if !held.is_empty() && found.rows.is_subset(&held) {
                return Ok(());
            }
            self.touch(&table, Some(&found.rows))?;
            if found.rows.len() > ESCALATION
                && self.keep(LockKey::table(&db, oid), LockMode::Exclusive, Some(0)).is_ok()
            {
                return Ok(());
            }
            let mut waited = false;
            if found.access == Access::Scan && looks {
                // Looking for the rows takes an update lock on each of them.
                waited |= self.pass(&LockKey::every_row(&db, oid), LockMode::Update, None)?;
            }
            for row in &found.rows {
                waited |= self.keep(LockKey::row(&db, oid, row.to_string()), LockMode::Exclusive, None)?;
            }
            if range && !(found.access == Access::Unique && !found.rows.is_empty()) {
                waited |= self.keep(LockKey::gap(&db, oid), LockMode::Update, None)?;
            }
            if !waited && releases == self.instance.lock_manager.releases() {
                return Ok(());
            }
            held.extend(found.rows);
        }
    }

    /// Remember the written rows for the transactions that read versions.
    fn touch(&mut self, table: &TableMeta, rows: Option<&BTreeSet<i64>>) -> Result<(), SqlError> {
        let rows: Vec<_> = match rows {
            Some(rows) => rows.iter().map(|row| (table.object_id, row.to_string())).collect(),
            None => vec![(table.object_id, "__table__".to_owned())],
        };
        if self.isolation_level == IsolationLevel::Snapshot
            && let Some(version) = &self.tx_resources.snapshot_ver
        {
            for (oid, row) in &rows {
                self.instance.snapshot_manager.check_write_conflict(&self.current_db_cached, *oid, row, version, &table.table_name)?;
            }
        }
        if self.transaction.depth() > 0 {
            self.tx_resources.touched_rows.extend(rows);
        } else {
            self.statement_rows = rows;
        }
        Ok(())
    }

    fn lock_new_rows(&mut self, name: &ObjectName, hints: &[String]) -> Result<(), SqlError> {
        let Some(table) = self.lockable(name)? else { return Ok(()) };
        self.queue_as_writer()?;
        self.lock_added_rows(table.object_id, asks(hints, &["TABLOCK", "TABLOCKX"]))?;
        self.start_writing()
    }

    pub(super) fn lock_added_rows(&mut self, oid: i64, whole: bool) -> Result<(), SqlError> {
        let db = self.current_db();
        if whole {
            return self.keep(LockKey::table(&db, oid), LockMode::Exclusive, None).map(drop);
        }
        self.keep(LockKey::table(&db, oid), LockMode::IntentExclusive, None)?;
        self.keep(LockKey::gap(&db, oid), LockMode::Insert, None).map(drop)
    }

    fn lock_merged_rows(&mut self, merge: &MergeStmt) -> Result<(), SqlError> {
        let adds = merge.when_clauses.iter().any(|w| matches!(w, MergeWhen::NotMatchedByTarget { .. }));
        let rest = merge.when_clauses.iter().any(|w| matches!(w, MergeWhen::NotMatchedBySource { .. }));
        let target = match &merge.target_alias {
            Some(alias) => ObjectName { parts: vec![alias.clone()] },
            None => merge.target.clone(),
        };
        let source = Join { join_type: JoinType::Inner, hint: None, right: merge.source.clone(), on: Some(merge.on.clone()) };
        let from = [TableRef {
            factor: TableFactor::Table {
                name: merge.target.clone(), system_time: None, tablesample: None, hints: merge.hints.clone(), alias: merge.target_alias.clone(),
            },
            // Every row can be without a source row.
            joins: if rest { Vec::new() } else { vec![source] },
        }];
        self.lock_writes(&WrittenRows {
            target: &target, alias: None, from: &from, ctes: &merge.ctes, filter: None, top: None, hints: &[],
        })?;
        if adds { self.lock_new_rows(&merge.target, &merge.hints) } else { self.start_writing() }
    }
}
