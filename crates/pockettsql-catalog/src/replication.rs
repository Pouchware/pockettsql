use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, NaiveDateTime, Utc};
use pockettsql_types::SqlError;
use parking_lot::Mutex;
use serde_json::{Value, json};

#[derive(Debug, Clone)]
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
}

/// Append-only JSON-lines WAL archiver supporting Point-In-Time Recovery (`RESTORE ... WITH STOPAT`).
pub struct WalArchiver {
    dir: Option<PathBuf>,
    seq: AtomicU64,
    write_lock: Mutex<()>,
}

impl WalArchiver {
    pub fn new(dir: Option<PathBuf>) -> Result<Self, SqlError> {
        let mut max_seq = 0u64;
        if let Some(d) = &dir {
            fs::create_dir_all(d)
                .map_err(|e| SqlError::internal(format!("Failed to create WAL archive dir: {e}")))?;
            let path = d.join("wal_archive.jsonl");
            if path.exists() {
                let f = File::open(&path)
                    .map_err(|e| SqlError::internal(format!("Failed to read WAL archive: {e}")))?;
                for line in BufReader::new(f).lines().map_while(Result::ok) {
                    if let Ok(v) = serde_json::from_str::<Value>(&line)
                        && let Some(s) = v.get("seq").and_then(|x| x.as_u64())
                    {
                        max_seq = max_seq.max(s);
                    }
                }
            }
        }
        Ok(Self {
            dir,
            seq: AtomicU64::new(max_seq),
            write_lock: Mutex::new(()),
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.dir.is_some()
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    pub fn append(&self, db: &str, sql: &str) -> Result<u64, SqlError> {
        let Some(dir) = &self.dir else {
            return Ok(0);
        };
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Ok(0);
        }
        let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        let ts_utc_ms = Utc::now().timestamp_millis();
        let line = json!({
            "seq": seq,
            "ts_utc_ms": ts_utc_ms,
            "db": db,
            "sql": trimmed,
        })
        .to_string();
        let _guard = self.write_lock.lock();
        let path = dir.join("wal_archive.jsonl");
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| SqlError::internal(format!("WAL archive open failed: {e}")))?;
        writeln!(file, "{line}")
            .map_err(|e| SqlError::internal(format!("WAL archive write failed: {e}")))?;
        file.sync_data()
            .map_err(|e| SqlError::internal(format!("WAL archive fsync failed: {e}")))?;
        Ok(seq)
    }

    /// Return all archived writes for `db` strictly after `after_ts_ms` and up to `stop_at_ms` (inclusive).
    pub fn entries_between(
        &self,
        db: &str,
        after_ts_ms: i64,
        stop_at_ms: i64,
    ) -> Result<Vec<WalEntry>, SqlError> {
        let Some(dir) = &self.dir else {
            return Ok(Vec::new());
        };
        let path = dir.join("wal_archive.jsonl");
        if !path.exists() {
            return Ok(Vec::new());
        }
        let _guard = self.write_lock.lock();
        let f = File::open(&path)
            .map_err(|e| SqlError::internal(format!("WAL archive read failed: {e}")))?;
        let mut entries = Vec::new();
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(entry_db) = v.get("db").and_then(|x| x.as_str()) else {
                continue;
            };
            if !entry_db.eq_ignore_ascii_case(db) {
                continue;
            }
            let Some(ts) = v.get("ts_utc_ms").and_then(|x| x.as_i64()) else {
                continue;
            };
            if ts <= after_ts_ms || ts > stop_at_ms {
                continue;
            }
            let seq = v.get("seq").and_then(|x| x.as_u64()).unwrap_or(0);
            let sql = v
                .get("sql")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            entries.push(WalEntry {
                seq,
                ts_utc_ms: ts,
                db: entry_db.to_string(),
                sql,
            });
        }
        entries.sort_by_key(|e| (e.ts_utc_ms, e.seq));
        Ok(entries)
    }

    /// Return all archived writes for `db` strictly after `after_seq`.
    pub fn entries_after_seq(&self, db: &str, after_seq: u64) -> Result<Vec<WalEntry>, SqlError> {
        let Some(dir) = &self.dir else {
            return Ok(Vec::new());
        };
        let path = dir.join("wal_archive.jsonl");
        if !path.exists() {
            return Ok(Vec::new());
        }
        let _guard = self.write_lock.lock();
        let f = File::open(&path)
            .map_err(|e| SqlError::internal(format!("WAL archive read failed: {e}")))?;
        let mut entries = Vec::new();
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(entry_db) = v.get("db").and_then(|x| x.as_str()) else {
                continue;
            };
            if !entry_db.eq_ignore_ascii_case(db) {
                continue;
            }
            let seq = v.get("seq").and_then(|x| x.as_u64()).unwrap_or(0);
            if seq <= after_seq {
                continue;
            }
            let ts = v.get("ts_utc_ms").and_then(|x| x.as_i64()).unwrap_or(0);
            let sql = v
                .get("sql")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            entries.push(WalEntry {
                seq,
                ts_utc_ms: ts,
                db: entry_db.to_string(),
                sql,
            });
        }
        entries.sort_by_key(|e| (e.seq, e.ts_utc_ms));
        Ok(entries)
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
