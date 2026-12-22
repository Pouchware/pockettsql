mod commit;

const ARCHIVE: &str = "wal_archive.jsonl";
const PENDING: &str = "wal_archive.pending";
const LOCK_FILE: &str = "wal_archive.lock";

pub(crate) fn reserved_archive_file(name: &str) -> bool {
    matches!(name, ARCHIVE | PENDING | LOCK_FILE)
}

pub use commit::Publication;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDateTime, Utc};
use parking_lot::Mutex;
use pockettsql_types::SqlError;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalEntry {
    pub seq: u64,
    pub ts_utc_ms: i64,
    pub db: String,
    pub sql: String,
}

/// Replication callback invoked by `Session` so Raft followers can reject writes
/// (`Msg 3906`) and leaders can replicate committed writes before returning to clients.
pub trait ReplicationHook: Send + Sync {
    fn is_leader(&self) -> bool;
    fn replicate_write(&self, db: &str, sql: &str) -> Result<(), SqlError>;

    /// An engine-owned storage transaction is still open. A durable
    /// coordinator can defer advancing its applied position until completion.
    fn replicate_pending(&self, db: &str, sql: &str) -> Result<Option<u64>, SqlError> {
        self.replicate_write(db, sql)?;
        Ok(None)
    }

    fn finish_local_commit(&self, _index: u64, _committed: bool) -> Result<(), SqlError> {
        Ok(())
    }
}

/// Append-only JSON-lines WAL archiver supporting Point-In-Time Recovery (`RESTORE ... WITH STOPAT`).
pub struct WalArchiver {
    dir: Option<PathBuf>,
    state: Mutex<ArchiveState>,
}

#[derive(Default, PartialEq)]
struct ArchiveState {
    seq: u64,
    bytes: u64,
    poisoned: bool,
}

impl WalEntry {
    fn validate(&self) -> Result<(), SqlError> {
        if self.seq == 0 || self.db.trim().is_empty() || self.sql.trim().is_empty() {
            return Err(SqlError::internal("Invalid WAL entry"));
        }
        Ok(())
    }
}

fn archive_error(e: impl std::fmt::Display) -> SqlError {
    SqlError::internal(format!("WAL archive: {e}"))
}

fn scan(dir: &Path, visit: impl FnMut(WalEntry)) -> Result<ArchiveState, SqlError> {
    let file = match File::open(dir.join(ARCHIVE)) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ArchiveState::default()),
        Err(e) => return Err(archive_error(e)),
    };
    scan_reader(file, visit)
}

fn scan_reader(file: impl std::io::Read, mut visit: impl FnMut(WalEntry)) -> Result<ArchiveState, SqlError> {
    let mut state = ArchiveState::default();
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(archive_error)?;
        if n == 0 {
            return Ok(state);
        }
        if !line.ends_with('\n') {
            return Err(archive_error("incomplete record"));
        }
        let entry: WalEntry = serde_json::from_str(&line).map_err(archive_error)?;
        entry.validate()?;
        if state.seq.checked_add(1) != Some(entry.seq) {
            return Err(archive_error("missing or out-of-order sequence"));
        }
        state.bytes += n as u64;
        state.seq = entry.seq;
        visit(entry);
    }
}

// Instance-local mutexes do not exclude another instance or process
// recovering this directory. Never wait here while holding SQLite locks.
// Keep the inode in place across uses, including process termination.
fn lock_directory(dir: &Path) -> Result<File, SqlError> {
    let lock = OpenOptions::new()
        .create(true).truncate(false).read(true).write(true)
        .open(dir.join(LOCK_FILE)).map_err(archive_error)?;
    lock.try_lock().map_err(archive_error)?;
    Ok(lock)
}

impl WalArchiver {
    pub fn new(dir: Option<PathBuf>) -> Result<Self, SqlError> {
        let mut state = ArchiveState::default();
        if let Some(path) = &dir {
            fs::create_dir_all(path).map_err(archive_error)?;
            let _lease = lock_directory(path)?;
            Self::require_resolved(path)?;
            state = scan(path, |_| {})?;
        }
        Ok(Self {
            dir,
            state: Mutex::new(state),
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.dir.is_some()
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    pub(crate) fn position(&self) -> Result<u64, SqlError> {
        let state = self.state.lock();
        if state.poisoned {
            return Err(archive_error("previous write failed"));
        }
        if let Some(dir) = &self.dir {
            let _lease = lock_directory(dir)?;
            Self::require_resolved(dir)?;
            let bytes = match fs::metadata(dir.join(ARCHIVE)) {
                Ok(meta) => meta.len(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && state.seq == 0 => 0,
                Err(e) => return Err(archive_error(e)),
            };
            if bytes != state.bytes {
                return Err(archive_error("archive changed during snapshot"));
            }
        }
        Ok(state.seq)
    }

    pub fn append(&self, db: &str, sql: &str) -> Result<u64, SqlError> {
        let Some(dir) = &self.dir else {
            return Ok(0);
        };
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Ok(0);
        }
        let mut state = self.state.lock();
        let (entry, line) = Self::encode(&state, db, trimmed)?;
        let _lease = lock_directory(dir)?;
        let mut file = Self::open_append(dir, &state)?;
        Self::publish(&mut state, &mut file, &entry, &line)?;
        Ok(entry.seq)
    }

    fn encode(state: &ArchiveState, db: &str, trimmed: &str) -> Result<(WalEntry, Vec<u8>), SqlError> {
        if state.poisoned {
            return Err(archive_error("previous write failed"));
        }
        let seq = state
            .seq
            .checked_add(1)
            .ok_or_else(|| archive_error("sequence exhausted"))?;
        let entry = WalEntry {
            seq,
            ts_utc_ms: Utc::now().timestamp_millis(),
            db: db.into(),
            sql: trimmed.into(),
        };
        entry.validate()?;
        let mut line = serde_json::to_vec(&entry).map_err(archive_error)?;
        line.push(b'\n');
        Ok((entry, line))
    }

    fn require_resolved(dir: &Path) -> Result<(), SqlError> {
        if dir.join(PENDING).try_exists().map_err(archive_error)? {
            return Err(archive_error("unresolved archive decision"));
        }
        Ok(())
    }

    fn open_append(dir: &Path, state: &ArchiveState) -> Result<File, SqlError> {
        Self::require_resolved(dir)?;
        let file = OpenOptions::new()
            .create(state.seq == 0)
            .append(true)
            .open(dir.join(ARCHIVE))
            .map_err(archive_error)?;
        if file.metadata().map_err(archive_error)?.len() != state.bytes {
            return Err(archive_error("archive size changed"));
        }
        Ok(file)
    }

    fn publish(state: &mut ArchiveState, file: &mut File, entry: &WalEntry, line: &[u8]) -> Result<(), SqlError> {
        if let Err(e) = file.write_all(line).and_then(|_| file.sync_data()) {
            state.poisoned = true;
            return Err(archive_error(e));
        }
        state.seq = entry.seq;
        state.bytes += line.len() as u64;
        Ok(())
    }

    fn matching(
        &self,
        db: &str,
        include: impl Fn(&WalEntry) -> bool,
    ) -> Result<Vec<WalEntry>, SqlError> {
        let Some(dir) = &self.dir else {
            return Ok(Vec::new());
        };
        let state = self.state.lock();
        let _lease = lock_directory(dir)?;
        Self::require_resolved(dir)?;
        let mut entries = Vec::new();
        let observed = scan(dir, |entry| {
            if entry.db.eq_ignore_ascii_case(db) && include(&entry) {
                entries.push(entry);
            }
        })?;
        if observed != *state {
            return Err(archive_error("archive changed or incomplete"));
        }
        Ok(entries)
    }

    pub fn entries_between(
        &self,
        db: &str,
        after_ts_ms: i64,
        stop_at_ms: i64,
    ) -> Result<Vec<WalEntry>, SqlError> {
        self.matching(db, |e| {
            e.ts_utc_ms > after_ts_ms && e.ts_utc_ms <= stop_at_ms
        })
    }

    pub fn entries_after_seq(&self, db: &str, after_seq: u64) -> Result<Vec<WalEntry>, SqlError> {
        self.matching(db, |e| e.seq > after_seq)
    }
}

/// Parse T-SQL `STOPAT = '...'` timestamp (ISO-8601 UTC or `YYYY-MM-DD HH:MM:SS[.fff]`).
pub fn parse_stop_at_utc_ms(s: &str) -> Result<i64, SqlError> {
    let t = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(t) {
        return Ok(dt.timestamp_millis());
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(t, fmt) {
            return Ok(ndt.and_utc().timestamp_millis());
        }
    }
    if let Some((dt, off_mins)) = crate::tz::parse_datetimeoffset_any(t) {
        let utc_ndt = dt - chrono::Duration::minutes(off_mins as i64);
        return Ok(utc_ndt.and_utc().timestamp_millis());
    }
    Err(SqlError::new(
        4339,
        16,
        1,
        format!("Invalid STOPAT date/time format: '{s}'."),
    ))
}

#[derive(Serialize, Deserialize)]
pub(crate) struct LogBackup {
    pub database: String,
    pub from_seq: u64,
    pub to_seq: u64,
    pub entries: Vec<WalEntry>,
}

impl LogBackup {
    pub fn decode(
        raw: &str,
        db: &str,
        after: u64,
        stop: Option<i64>,
    ) -> Result<Vec<WalEntry>, SqlError> {
        let mut backup: Self = serde_json::from_str(raw).map_err(archive_error)?;
        if !backup.database.eq_ignore_ascii_case(db) {
            return Err(archive_error("wrong database"));
        }
        // Other databases may occupy intervening global sequence numbers.
        let mut prev = backup.from_seq;
        for entry in &backup.entries {
            entry.validate()?;
            if !entry.db.eq_ignore_ascii_case(db) || entry.seq <= prev {
                return Err(archive_error("invalid backup entry"));
            }
            prev = entry.seq;
        }
        if prev != backup.to_seq {
            return Err(archive_error("incomplete backup range"));
        }
        if backup.from_seq > after {
            return Err(archive_error("missing earlier log backup"));
        }
        backup
            .entries
            .retain(|e| e.seq > after && stop.is_none_or(|limit| e.ts_utc_ms <= limit));
        Ok(backup.entries)
    }
}

#[cfg(test)]
/// A child process holds a copy of every open lock file between fork and
/// exec, so a test that starts one must not run beside the others.
static CHILD_PROCESS: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_rejects_damage_before_filtering_and_on_reopen() {
        let _child = CHILD_PROCESS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = std::env::temp_dir().join(format!(
            "pql-wal-{}-{}",
            std::process::id(),
            Utc::now().timestamp_micros()
        ));
        let wal = WalArchiver::new(Some(dir.clone())).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| wal.append("db", "INSERT INTO t VALUES (1)").unwrap());
            }
        });
        let path = dir.join(ARCHIVE);
        let original = fs::read(&path).unwrap();
        assert_eq!(wal.entries_after_seq("db", 0).unwrap().len(), 8);
        for tail in [&b"{}\n"[..], b"\xff\n", b"{", original.as_slice()] {
            fs::write(&path, [original.as_slice(), tail].concat()).unwrap();
            assert!(wal.entries_between("other", 0, 1).is_err());
            assert!(WalArchiver::new(Some(dir.clone())).is_err());
        }
        fs::remove_file(&path).unwrap();
        assert!(wal.entries_after_seq("db", 0).is_err());
        assert!(wal.append("db", "UPDATE t SET v=2").is_err());
        fs::remove_file(dir.join(LOCK_FILE)).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn log_validates_even_records_beyond_stopat() {
        let _child = CHILD_PROCESS.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let raw = r#"{"database":"a","from_seq":1,"to_seq":4,"entries":[{"db":"a","sql":"select 1","seq":4,"ts_utc_ms":22}]}"#;
        assert_eq!(LogBackup::decode(raw, "A", 1, None).unwrap().len(), 1);
        assert!(LogBackup::decode(raw, "a", 1, Some(21)).unwrap().is_empty());
        for bad in [
            raw.replace("select 1", " "),
            raw.replace("seq\":4,\"ts", "seq\":1,\"ts"),
            raw.replace("to_seq\":4", "to_seq\":5"),
            raw.replace("db\":\"a", "db\":\"b"),
        ] {
            assert!(LogBackup::decode(&bad, "a", 1, Some(21)).is_err());
        }
    }
}
