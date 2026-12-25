//! The options of ALTER DATABASE SET and ALTER DATABASE SCOPED CONFIGURATION.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::RwLock;
use pockettsql_types::SqlError;
use rusqlite::{Connection, params};

use super::*;
use crate::schema::storage_error;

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
        if options.is_empty() {
            return Ok(());
        }
        let canonical = self.resolve_database_name(name)?.ok_or_else(|| SqlError::database_not_found(name))?;
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let _guard = self.catalog_lock.lock();
        crate::schema::retry_locked(|| {
            let tx = rusqlite::Transaction::new_unchecked(&master, rusqlite::TransactionBehavior::Immediate).map_err(storage_error)?;
            for (key, value) in options {
                tx.execute(
                    "INSERT OR REPLACE INTO __master_database_options(database_id, key, value)
                     SELECT database_id, ?2, ?3 FROM __master_databases WHERE name = ?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                    params![canonical, key, value]).map_err(storage_error)?;
            }
            tx.commit().map_err(storage_error)
        })?;
        for (key, value) in options {
            self.apply_database_option(&canonical, key, value.clone());
        }
        Ok(())
    }
}
