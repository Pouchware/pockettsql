//! The options of ALTER DATABASE SET and ALTER DATABASE SCOPED CONFIGURATION.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::RwLock;
use pockettsql_types::SqlError;
use rusqlite::{Connection, params};

use super::*;
use crate::schema::storage_error;

/// Termination mode for `ALTER DATABASE ... SET ... WITH ...`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DbTermination {
    #[default]
    None,
    Immediate,
    NoWait,
    After(u32),
}

/// The options that differ from the ones of a new database. A key is a column of
/// `sys.databases`, or `scoped.` or `secondary.` and the name of a configuration.
#[derive(Debug, Default)]
pub struct DatabaseOptions {
    any: AtomicBool,
    values: RwLock<HashMap<String, HashMap<String, String>>>,
}

impl DatabaseOptions {
    pub fn get(&self, database: &str, key: &str) -> Option<String> {
        if !self.any.load(Ordering::Acquire) {
            return None;
        }
        self.values.read().get(&database.to_lowercase())?.get(key).cloned()
    }

    pub fn is_on(&self, database: &str, key: &str) -> bool {
        self.get(database, key).is_some_and(|value| value != "0")
    }

    /// The filegroups of ADD FILEGROUP, in the order of their names.
    pub fn filegroups(&self, database: &str) -> Vec<String> {
        let values = self.values.read();
        let mut names: Vec<_> = values.get(&database.to_lowercase()).into_iter().flatten()
            .filter(|(_, value)| *value != "0")
            .filter_map(|(key, _)| Some(key.strip_prefix("filegroup.")?.to_owned())).collect();
        names.sort();
        names
    }

    fn set(&self, database: &str, key: &str, value: String) {
        self.values.write().entry(database.to_lowercase()).or_default().insert(key.to_owned(), value);
        self.any.store(true, Ordering::Release);
    }

    pub(super) fn forget(&self, database: &str) {
        self.values.write().remove(&database.to_lowercase());
    }

    pub(super) fn rename(&self, old: &str, new: &str) {
        let mut values = self.values.write();
        if let Some(options) = values.remove(&old.to_lowercase()) {
            values.insert(new.to_lowercase(), options);
        }
    }
}

pub(super) const TABLE: &str = "CREATE TABLE IF NOT EXISTS __master_database_options (
    database_id INTEGER NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY(database_id, key)) WITHOUT ROWID;";

impl Instance {
    pub(super) fn load_database_options(&self, master: &Connection) -> Result<(), SqlError> {
        let mut stmt = master.prepare(
            "SELECT d.name, o.key, o.value FROM __master_database_options o JOIN __master_databases d USING(database_id)")
            .map_err(storage_error)?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
            .map_err(storage_error)?;
        for row in rows {
            let (database, key, value) = row.map_err(storage_error)?;
            self.apply_database_option(&database, &key, value);
        }
        Ok(())
    }

    fn apply_database_option(&self, database: &str, key: &str, value: String) {
        let on = Some(value != "0");
        match key {
            "snapshot_isolation_state" => self.snapshot_manager.set_db_flags(database, on, None),
            "is_read_committed_snapshot_on" => self.snapshot_manager.set_db_flags(database, None, on),
            _ => {}
        }
        self.database_options.set(database, key, value);
    }

    pub fn set_database_options(&self, name: &str, options: &[(String, String)]) -> Result<(), SqlError> {
        self.set_database_options_with_termination(name, options, 0, DbTermination::None)
    }

    pub fn set_database_options_with_termination(
        &self,
        name: &str,
        options: &[(String, String)],
        caller_spid: u64,
        termination: DbTermination,
    ) -> Result<(), SqlError> {
        if options.is_empty() {
            return Ok(());
        }
        let canonical = self
            .resolve_database_name(name)?
            .ok_or_else(|| SqlError::database_not_found(name))?;
        let key = canonical.to_ascii_lowercase();

        // Determine if any option restricts user access or takes the DB offline.
        let restrictive_err: Option<i32> = options.iter().rev().find_map(|(k, v)| match (k.as_str(), v.as_str()) {
            ("state", "6") => Some(942),
            ("user_access", "1") => Some(924),
            ("user_access", "2") => Some(916),
            _ => None,
        });

        // For `WITH ROLLBACK AFTER N SECONDS`, wait briefly for other sessions to drain.
        if restrictive_err.is_some()
            && let DbTermination::After(secs) = termination
            && secs > 0
        {
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_secs(u64::from(secs.min(5)));
            while std::time::Instant::now() < deadline {
                let has_others = {
                    let mut access = self.db_access.lock();
                    if let Some(entry) = access.get_mut(&key) {
                        entry.holders.retain(|_, (w, _)| w.strong_count() > 0);
                        entry.holders.keys().any(|&s| s != caller_spid)
                    } else {
                        false
                    }
                };
                if !has_others {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        let master = self.open_internal_master_db()?;
        let _guard = self.catalog_lock.lock();
        let mut access = self.db_access.lock();

        let mut evicted_handles: Vec<(u64, recovery::DbAccessHandle)> = Vec::new();
        if let Some(err_code) = restrictive_err {
            if let Some(entry) = access.get_mut(&key) {
                entry.holders.retain(|_, (w, _)| w.strong_count() > 0);
                let other_spids: Vec<u64> = entry
                    .holders
                    .keys()
                    .copied()
                    .filter(|&s| s != caller_spid)
                    .collect();
                if !other_spids.is_empty() {
                    match termination {
                        DbTermination::Immediate | DbTermination::After(_) => {
                            for spid in other_spids {
                                if let Some((_, handle)) = entry.holders.remove(&spid) {
                                    evicted_handles.push((spid, handle));
                                }
                            }
                        }
                        DbTermination::NoWait | DbTermination::None => {
                            return Err(SqlError::new(
                                5070,
                                16,
                                2,
                                format!(
                                    "Database state cannot be changed while other users are using the database '{canonical}'"
                                ),
                            )
                            .followed_by(SqlError::new(
                                5069,
                                16,
                                1,
                                "ALTER DATABASE statement failed.",
                            )));
                        }
                    }
                }
            }
            if !evicted_handles.is_empty() {
                let mut evictions = self.evicted_sessions.lock();
                for (spid, handle) in &evicted_handles {
                    evictions
                        .entry(*spid)
                        .or_default()
                        .push((canonical.clone(), err_code));
                    handle.revoked.store(true, Ordering::Release);
                    handle.cancel_flag.store(true, Ordering::Release);
                }
            }
        }

        crate::schema::retry_locked(|| {
            let tx = rusqlite::Transaction::new_unchecked(&master, rusqlite::TransactionBehavior::Immediate)
                .map_err(storage_error)?;
            for (k, value) in options {
                tx.execute(
                    "INSERT OR REPLACE INTO __master_database_options(database_id, key, value)
                     SELECT database_id, ?2, ?3 FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![canonical, k, value],
                )
                .map_err(storage_error)?;
            }
            tx.commit().map_err(storage_error)
        })?;
        for (k, value) in options {
            self.apply_database_option(&canonical, k, value.clone());
        }
        // Invalidate pooled shard connections so OFFLINE/user_access/option changes take effect immediately.
        self.db_catalog_version.fetch_add(1, Ordering::AcqRel);
        drop(access);
        Ok(())
    }
}
