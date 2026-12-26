use super::*;

fn error(e: rusqlite::Error) -> SqlError {
    match crate::schema::storage_error(e) {
        e if e.origin == pockettsql_types::error::ErrorOrigin::StorageLock => e,
        e => SqlError::internal(format!("Database storage identity: {}", e.message)),
    }
}

fn ordinary(key: &str) -> bool {
    !key.is_empty()
        && !key.contains("__fg")
        && sanitize_db_filename(key) == key
        && key == key.to_ascii_lowercase()
}

impl Instance {
    // Rows outlive DROP. A detached SQLite handle must never share its WAL
    // or memory URI with a later incarnation of the same logical name.
    pub(super) fn load_storage_keys(&self, master: &Connection) -> Result<(), SqlError> {
        // Only a pre-migration catalog may derive physical names. A missing
        // row after migration could otherwise redirect a renamed database.
        let migrated: bool = master
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='__master_storage')",
                [],
                |row| row.get(0),
            )
            .map_err(error)?;
        let keys = if migrated {
            // Fast read-only path: `__master_storage` already exists.
            Self::load_storage_keys_inner(master, true)?
        } else if master.is_autocommit() {
            // Legacy catalog on a fast-reopen path: wrap DDL + backfill in a
            // single transaction so an ambiguous mapping rolls back cleanly.
            let mut migrated_keys = HashMap::new();
            crate::schema::catalog_transaction(master, |m| {
                let already: bool = m
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='__master_storage')",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(error)?;
                migrated_keys = Self::load_storage_keys_inner(m, already)?;
                Ok(())
            })?;
            migrated_keys
        } else {
            Self::load_storage_keys_inner(master, false)?
        };
        *self.storage_keys.write() = keys;
        Ok(())
    }

    fn load_storage_keys_inner(
        master: &Connection,
        migrated: bool,
    ) -> Result<HashMap<String, String>, SqlError> {
        if !migrated {
            master
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS __master_storage (
            database_id INTEGER PRIMARY KEY, storage_key TEXT NOT NULL UNIQUE
        )",
                )
                .map_err(error)?;
        }
        let rows = master
            .prepare("SELECT database_id, name, storage_key FROM __master_databases LEFT JOIN __master_storage USING(database_id)")
            .map_err(error)?
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(error)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(error)?;
        let mut keys = HashMap::new();
        for (id, name, stored) in rows {
            let logical = name.to_ascii_lowercase();
            if migrated && stored.is_none() {
                return Err(SqlError::internal(format!(
                    "Missing storage identity for '{name}'"
                )));
            }
            let key = stored
                .clone()
                .unwrap_or_else(|| sanitize_db_filename(&logical));
            let system = |value: &str| matches!(value, "master" | "msdb" | "model" | "tempdb");
            if (system(&logical) || system(&key)) && logical != key {
                return Err(SqlError::internal(format!(
                    "Invalid system storage identity for '{name}'"
                )));
            }
            if !(ordinary(&key)
                || key
                    .strip_prefix('~')
                    .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())))
            {
                return Err(SqlError::internal(format!(
                    "Ambiguous or invalid storage key for '{name}'"
                )));
            }
            if stored.is_none() {
                master
                    .execute(
                        "INSERT INTO __master_storage VALUES (?1, ?2)",
                        params![id, key],
                    )
                    .map_err(error)?;
            }
            if keys.insert(logical, key).is_some() {
                return Err(SqlError::internal("Duplicate logical database name"));
            }
        }
        Ok(keys)
    }

    pub(super) fn storage_key(&self, name: &str) -> Option<String> {
        if name.eq_ignore_ascii_case("master") {
            return Some("master".into());
        }
        self.storage_keys
            .read()
            .get(&name.to_ascii_lowercase())
            .cloned()
    }

    pub(super) fn allocate_storage_key(
        &self,
        master: &Connection,
        name: &str,
    ) -> Result<String, SqlError> {
        let key = name.to_ascii_lowercase();
        if let StorageMode::Directory(dir) = &self.mode
            && ordinary(&key)
            && key.len() <= 120
            && !master
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM __master_storage WHERE storage_key=?1)",
                    [&key],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(error)?
        {
            let main = format!("{key}.db");
            let group = format!("{key}__fg_");
            let io = |e: std::io::Error| SqlError::internal(e.to_string());
            for entry in fs::read_dir(dir).map_err(io)? {
                let file = entry
                    .map_err(io)?
                    .file_name()
                    .to_string_lossy()
                    .to_ascii_lowercase();
                if file.starts_with(&main) || file.starts_with(&group) {
                    return Ok(format!("~{}", Uuid::new_v4().simple()));
                }
            }
            return Ok(key);
        }
        Ok(format!("~{}", Uuid::new_v4().simple()))
    }
}
