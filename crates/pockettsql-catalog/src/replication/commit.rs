//! Serialize SQLite commit with JSONL publication. The pending file only
//! identifies the transaction. The replay payload becomes durable in the
//! same SQLite transaction as its data and is never read from the sidecar.
use super::*;
use rusqlite::{Connection, OptionalExtension};
use std::io::{Read, Seek, SeekFrom};

#[derive(Serialize, Deserialize)]
struct Intent {
    db: String,
    path: PathBuf,
    token: String,
    seq: u64,
    offset: u64,
}

/// A failure after SQLite COMMIT must never cause a second commit or a
/// negative replica vote. Finish session bookkeeping before returning it.
#[must_use]
pub enum Publication {
    Complete,
    Pending(SqlError),
}

fn sync_dir(dir: &Path) -> Result<(), SqlError> {
    #[cfg(unix)]
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(archive_error)?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn clear(dir: &Path) -> Result<(), SqlError> {
    fs::remove_file(dir.join(PENDING)).map_err(archive_error)?;
    sync_dir(dir)
}

impl Intent {
    fn persist(&self, dir: &Path) -> Result<(), SqlError> {
        let tmp = dir.join(format!("{}.tmp", self.token));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .map_err(archive_error)?;
        let result = (|| {
            serde_json::to_writer(&mut file, self).map_err(archive_error)?;
            file.sync_all().map_err(archive_error)?;
            // Never replace an unresolved decision.
            fs::hard_link(&tmp, dir.join(PENDING)).map_err(archive_error)?;
            sync_dir(dir)
        })();
        let _ = fs::remove_file(tmp);
        result
    }

    fn committed_line(&self, conn: &Connection) -> Result<Option<Vec<u8>>, SqlError> {
        if conn.path().map(Path::new) != Some(self.path.as_path()) {
            return Err(archive_error(
                "pending commit belongs to another database file",
            ));
        }
        if !conn
            .table_exists(Some("main"), "__sys_wal_commit")
            .map_err(archive_error)?
        {
            return Ok(None);
        }
        conn.query_row(
            "SELECT line FROM main.__sys_wal_commit WHERE id=1 AND token=?1",
            [&self.token],
            |r| r.get(0),
        )
        .optional()
        .map_err(archive_error)
    }
}

impl WalArchiver {
    pub(crate) fn recover_pending(
        dir: &Path,
        open: impl FnOnce(&str) -> Result<Connection, SqlError>,
    ) -> Result<(), SqlError> {
        fs::create_dir_all(dir).map_err(archive_error)?;
        let _lease = lock_directory(dir)?;
        let file = match File::open(dir.join(PENDING)) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(archive_error(e)),
        };
        let intent: Intent = serde_json::from_reader(file).map_err(archive_error)?;
        let conn = open(&intent.db)?;
        let Some(line) = intent.committed_line(&conn)? else {
            // SQLite recovered the previous image. Never replay this write.
            let state = scan(dir, |_| {})?;
            if state.bytes != intent.offset || state.seq.checked_add(1) != Some(intent.seq) {
                return Err(archive_error(
                    "uncommitted archive decision conflicts with log",
                ));
            }
            return clear(dir);
        };
        let entry: WalEntry = serde_json::from_slice(&line).map_err(archive_error)?;
        entry.validate()?;
        if entry.db != intent.db || entry.seq != intent.seq || !line.ends_with(b"\n") {
            return Err(archive_error("invalid committed archive decision"));
        }
        let mut file = OpenOptions::new()
            .create(intent.offset == 0)
            .read(true)
            .append(true)
            .open(dir.join(ARCHIVE))
            .map_err(archive_error)?;
        let length = file.metadata().map_err(archive_error)?.len();
        let suffix = length
            .checked_sub(intent.offset)
            .filter(|n| *n <= line.len() as u64)
            .ok_or_else(|| archive_error("unexpected length after interrupted commit"))?
            as usize;
        // Validate the history before extending it, even for a valid receipt.
        let prefix = scan_reader((&mut file).take(intent.offset), |_| {})?;
        if prefix.bytes != intent.offset || prefix.seq.checked_add(1) != Some(intent.seq) {
            return Err(archive_error(
                "archive prefix conflicts with commit receipt",
            ));
        }
        file.seek(SeekFrom::Start(intent.offset))
            .map_err(archive_error)?;
        let mut bytes = vec![0; suffix];
        file.read_exact(&mut bytes).map_err(archive_error)?;
        if !line.starts_with(&bytes) {
            return Err(archive_error("conflicting bytes after interrupted commit"));
        }
        file.write_all(&line[suffix..])
            .and_then(|_| file.sync_all())
            .map_err(archive_error)?;
        let state = scan(dir, |_| {})?;
        if state.seq != intent.seq {
            return Err(archive_error("recovered archive sequence mismatch"));
        }
        clear(dir)
    }

    pub fn commit_with_archive(
        &self,
        conn: &Connection,
        db: &str,
        sql: &str,
        commit: impl FnOnce() -> Result<(), SqlError>,
    ) -> Result<Publication, SqlError> {
        let Some(dir) = &self.dir else {
            commit()?;
            return Ok(Publication::Complete);
        };
        if conn.is_autocommit() {
            return Err(archive_error("missing storage transaction"));
        }
        let mut state = self.state.lock();
        let (entry, line) = Self::encode(&state, db, sql.trim())?;
        let _lease = lock_directory(dir)?;
        let mut file = Self::open_append(dir, &state)?;
        let durable = conn.path().filter(|p| !p.is_empty());
        if let Some(path) = durable {
            let intent = Intent {
                db: entry.db.clone(),
                path: path.into(),
                token: uuid::Uuid::new_v4().to_string(),
                seq: entry.seq,
                offset: state.bytes,
            };
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS main.__sys_wal_commit(
                id INTEGER PRIMARY KEY CHECK(id=1), token TEXT NOT NULL, line BLOB NOT NULL
            ) WITHOUT ROWID",
            )
            .map_err(archive_error)?;
            conn.execute(
                "INSERT OR REPLACE INTO main.__sys_wal_commit VALUES(1,?1,?2)",
                rusqlite::params![intent.token, line],
            )
            .map_err(archive_error)?;
            if let Err(e) = intent.persist(dir) {
                state.poisoned = true;
                return Err(e);
            }
        }
        if let Err(error) = commit().and_then(|_| {
            if conn.is_autocommit() {
                Ok(())
            } else {
                Err(archive_error("storage commit left transaction open"))
            }
        }) {
            if durable.is_some() {
                // An ambiguous I/O failure may have ended the transaction.
                // Leave the decision for recovery instead of guessing.
                if conn.is_autocommit() || clear(dir).is_err() {
                    state.poisoned = true;
                }
            }
            return Err(error);
        }
        let published = Self::publish(&mut state, &mut file, &entry, &line).and_then(|_| {
            if durable.is_some() {
                clear(dir)
            } else {
                Ok(())
            }
        });
        Ok(match published {
            Ok(()) => Publication::Complete,
            Err(error) => {
                state.poisoned = true;
                Publication::Pending(error)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::CHILD_PROCESS;

    #[test]
    fn recovery_cannot_discard_a_live_decision() {
        let _child = CHILD_PROCESS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = std::env::temp_dir().join(format!("pql-live-{}", uuid::Uuid::new_v4()));
        let archive = WalArchiver::new(Some(dir.clone())).unwrap();
        let competing = WalArchiver::new(Some(dir.clone())).unwrap();
        let conn = Connection::open(dir.join("test.db")).unwrap();
        conn.execute_batch("CREATE TABLE t(i int); BEGIN; INSERT INTO t VALUES(1)")
            .unwrap();
        let open = |_: &str| Connection::open(dir.join("test.db")).map_err(archive_error);
        let outcome = archive
            .commit_with_archive(&conn, "db", "INSERT INTO t VALUES(1)", || {
                assert!(dir.join(PENDING).exists());
                assert!(competing.position().is_err());
                assert!(competing.entries_after_seq("db", 0).is_err());
                assert!(WalArchiver::recover_pending(&dir, open).is_err());
                assert!(dir.join(PENDING).exists());
                assert!(competing.append("db", "INSERT INTO t VALUES(2)").is_err());
                conn.execute_batch("COMMIT").map_err(archive_error)
            })
            .unwrap();
        assert!(matches!(outcome, Publication::Complete));
        assert!(!dir.join(PENDING).exists());
        assert!(competing.position().is_err());
        assert!(competing.append("db", "INSERT INTO t VALUES(3)").is_err());
        WalArchiver::recover_pending(&dir, open).unwrap();
        assert_eq!(archive.entries_after_seq("db", 0).unwrap().len(), 1);
        drop(conn);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unfinished_storage_commit_cannot_publish() {
        let _child = CHILD_PROCESS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = std::env::temp_dir().join(format!("pql-open-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let archive = WalArchiver::new(Some(dir.clone())).unwrap();
        let conn = Connection::open(dir.join("test.db")).unwrap();
        conn.execute_batch("BEGIN; CREATE TABLE ledger(i int)")
            .unwrap();
        assert!(
            archive
                .commit_with_archive(&conn, "db", "CREATE TABLE ledger(i int)", || Ok(()))
                .is_err()
        );
        assert!(!dir.join(PENDING).exists());
        conn.execute_batch("ROLLBACK").unwrap();
        assert!(archive.entries_after_seq("db", 0).unwrap().is_empty());
        drop(conn);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn crash_between_archive_and_storage() {
        let _child = CHILD_PROCESS.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        const ROOT: &str = "POCKETTSQL_CRASH_DECISION";
        const PHASE: &str = "POCKETTSQL_CRASH_PHASE";
        const INSERT: &str = "INSERT ledger VALUES(7)";
        if let Some(root) = std::env::var_os(ROOT) {
            let dir = Path::new(&root);
            let archive = WalArchiver::new(Some(dir.into())).unwrap();
            archive.append("db", "CREATE TABLE ledger(i int)").unwrap();
            let conn = Connection::open(dir.join("test.db")).unwrap();
            conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE ledger(i int); BEGIN; INSERT INTO ledger VALUES(7)").unwrap();
            let phase = std::env::var(PHASE).unwrap();
            let _result = archive
                .commit_with_archive(&conn, "db", INSERT, || {
                    if phase == "before" {
                        std::process::exit(84);
                    }
                    conn.execute_batch("COMMIT").unwrap();
                    if phase == "partial" || phase == "complete" || phase == "conflict" {
                        let line = conn
                            .query_row("SELECT line FROM __sys_wal_commit", [], |r| {
                                r.get::<_, Vec<u8>>(0)
                            })
                            .unwrap();
                        let bytes = match phase.as_str() {
                            "partial" => &line[..line.len() / 2],
                            "conflict" => b"bad".as_slice(),
                            _ => &line,
                        };
                        OpenOptions::new()
                            .append(true)
                            .open(dir.join(ARCHIVE))
                            .unwrap()
                            .write_all(bytes)
                            .unwrap();
                    }
                    std::process::exit(84);
                })
                .unwrap();
            unreachable!();
        }
        for phase in [
            "before", "after", "partial", "complete", "conflict", "prefix",
        ] {
            let dir = std::env::temp_dir().join(format!("pql-decision-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "replication::commit::tests::crash_between_archive_and_storage",
                ])
                .env(ROOT, &dir)
                .env(PHASE, phase)
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(84));
            let open = |_: &str| Connection::open(dir.join("test.db")).map_err(archive_error);
            if phase == "prefix" {
                File::options()
                    .write(true)
                    .open(dir.join(ARCHIVE))
                    .unwrap()
                    .write_all(b"!")
                    .unwrap();
            }
            let original = fs::read(dir.join(ARCHIVE)).unwrap();
            let recovery = WalArchiver::recover_pending(&dir, open);
            if matches!(phase, "conflict" | "prefix") {
                assert!(recovery.is_err());
                assert!(dir.join(PENDING).exists());
                assert_eq!(fs::read(dir.join(ARCHIVE)).unwrap(), original);
            } else {
                recovery.unwrap();
                WalArchiver::recover_pending(&dir, open).unwrap();
                let archive = WalArchiver::new(Some(dir.clone())).unwrap();
                let entries = archive.entries_after_seq("db", 0).unwrap();
                let count = open("db")
                    .unwrap()
                    .query_row("SELECT COUNT(*) FROM ledger", [], |r| r.get::<_, i32>(0))
                    .unwrap();
                assert_eq!(count, i32::from(phase != "before"));
                assert_eq!(entries.len(), usize::try_from(count).unwrap() + 1);
                if count == 1 {
                    assert_eq!(entries[1].sql, INSERT);
                }
            }
            fs::remove_dir_all(dir).unwrap();
        }
    }
}
