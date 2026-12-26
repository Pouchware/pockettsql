use super::backup_file::StagedFile;
use super::*;

fn failure(e: rusqlite::Error) -> SqlError {
    SqlError::internal(format!("Replication snapshot: {e}"))
}

enum Source<'a> {
    Replica(&'a [u8]),
    Migration(&'a Instance, bool),
}

struct Image {
    migration: Option<(i32, Option<String>)>,
    name: String,
    logical: String,
    storage: String,
    collation: &'static str,
    file: Option<StagedFile>,
}

impl Instance {
    pub fn restore_user_db_snapshot_bytes(&self, name: &str, bytes: &[u8]) -> Result<(), SqlError> {
        self.install_images([(name, Source::Replica(bytes))])
    }

    pub fn restore_user_db_snapshots(&self, images: &[(String, Vec<u8>)]) -> Result<(), SqlError> {
        self.install_images(
            images
                .iter()
                .map(|(name, bytes)| (name.as_str(), Source::Replica(bytes))),
        )
    }

    /// Publish one finalized offline import without exposing intermediate batches.
    pub fn install_migration(
        &self,
        name: &str,
        staged: &Instance,
        replace: bool,
    ) -> Result<(), SqlError> {
        self.install_images([(name, Source::Migration(staged, replace))])
    }

    fn install_images<'a>(
        &self,
        input: impl IntoIterator<Item = (&'a str, Source<'a>)>,
    ) -> Result<(), SqlError> {
        let _restore = self.acquire_restore()?;
        let mut images = Vec::new();
        let mut names = std::collections::HashSet::new();
        let result = (|| {
            for (name, source) in input {
                let logical = name.to_ascii_lowercase();
                if name.trim().is_empty()
                    || matches!(logical.as_str(), "master" | "tempdb" | "model" | "msdb")
                    || !names.insert(logical.clone())
                {
                    return Err(SqlError::internal(
                        "Invalid or duplicate replication snapshot database",
                    ));
                }
                let storage = format!("~{}", Uuid::new_v4().simple());
                let temp = match &self.mode {
                    StorageMode::Memory { .. } => std::env::temp_dir(),
                    StorageMode::Directory(dir) => dir.clone(),
                };
                let file = StagedFile::new(&temp.join("import.db"))?;
                let runtime = || Arc::new(RwLock::new(SessionRuntimeInfo::new(name, "sa")));
                let migration = match source {
                    Source::Replica(bytes) => {
                        file.write(bytes)?;
                        None
                    }
                    Source::Migration(stage, replace) => {
                        let previous = self.storage_key(name);
                        if previous.is_some() && !replace {
                            return Err(SqlError::database_already_exists(name));
                        }
                        let _pin = stage.pin_database(name)?;
                        let conn = stage.open_raw_db(name, runtime())?;
                        let mut out = Connection::open(file.path()).map_err(failure)?;
                        {
                            let copy =
                                rusqlite::backup::Backup::new(&conn, &mut out).map_err(failure)?;
                            copy.run_to_completion(256, Duration::from_millis(5), None)
                                .map_err(failure)?;
                        }
                        out.execute_batch("PRAGMA journal_mode=DELETE")
                            .map_err(failure)?;
                        out.close().map_err(|(_, e)| failure(e))?;
                        Some((stage.get_database_compat_level(name)?, previous))
                    }
                };
                let src =
                    Connection::open_with_flags(file.path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
                        .map_err(failure)?;
                register_sqlite_extensions(&src, runtime())
                    .map_err(|e| SqlError::internal(e.to_string()))?;
                let tx = src.unchecked_transaction().map_err(failure)?;
                Self::require_single_file_snapshot(&tx)?;
                let integrity: String = tx
                    .query_row("PRAGMA quick_check", [], |r| r.get(0))
                    .map_err(failure)?;
                if integrity != "ok" {
                    return Err(SqlError::internal(format!(
                        "Snapshot integrity failure: {integrity}"
                    )));
                }
                if crate::tde::is_database_encrypted(&tx)? {
                    return Err(SqlError::internal(
                        "Encrypted database replication snapshots are unsupported",
                    ));
                }
                images.push(Image {
                    migration,
                    name: name.into(),
                    logical,
                    storage: storage.clone(),
                    collation: stored_database_collation(&tx)?,
                    file: None,
                });
                if matches!(self.mode, StorageMode::Memory { .. }) {
                    let mut dst = self.open_storage_db(name, runtime(), storage, true)?;
                    let copy = rusqlite::backup::Backup::new(&tx, &mut dst).map_err(failure)?;
                    copy.run_to_completion(256, Duration::from_millis(5), None)
                        .map_err(failure)?;
                }
                drop(tx);
                drop(src);
                if let Some(image) = images.last_mut() {
                    image.file = Some(file);
                }
            }
            self.publish_images(&mut images)
        })();
        if result.is_err() {
            let mut anchors = self.mem_anchors.lock();
            for image in images {
                anchors.remove(&image.storage);
            }
        }
        result
    }

    // Readers take a database pin before looking up a storage key. Hold that
    // gate through catalog commit, map replacement and cache invalidation.
    fn publish_images(&self, images: &mut [Image]) -> Result<(), SqlError> {
        if images.is_empty() {
            return Ok(());
        }
        let phases = self.restoring_dbs.write();
        let _catalog = self.catalog_lock.lock();
        for image in images.iter() {
            if phases.contains_key(&image.logical) || self.has_database_users(&image.logical) {
                return Err(SqlError::new(
                    3101,
                    16,
                    1,
                    "Exclusive access could not be obtained because the database is in use.",
                ));
            }
            if self.is_user_db_marked_tde(&image.name)? {
                return Err(SqlError::internal(
                    "Cannot replace encrypted storage with a plaintext replica",
                ));
            }
        }
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new("master", "sa")));
        let master = self.open_raw_db("master", rt)?;
        let now = Utc::now()
            .naive_utc()
            .format("%Y-%m-%d %H:%M:%S%.3f")
            .to_string();
        let compat = self.sql_version().default_compat_level();
        for image in images.iter() {
            self.write_coordinator.close_db(&image.name);
            self.evict_checkpoint_conn(&image.name);
        }
        let mut keys = self.storage_keys.write();
        crate::schema::catalog_transaction(&master, |master| {
            for image in images.iter() {
                let level = if let Some((level, expected)) = &image.migration {
                    let current: Option<String> = master.query_row(
                        "SELECT storage_key FROM __master_databases JOIN __master_storage USING(database_id)
                         WHERE name=?1 COLLATE SQL_Latin1_General_CP1_CI_AS",
                        [&image.name], |row| row.get(0)).optional().map_err(failure)?;
                    if &current != expected || keys.get(&image.logical) != expected.as_ref() {
                        return Err(SqlError::internal("Migration target changed during import"));
                    }
                    if current.is_some() {
                        master.execute("UPDATE __master_databases SET compatibility_level=?1 WHERE name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS",params![level,image.name]).map_err(failure)?;
                    }
                    *level
                } else {
                    compat
                };
                if !keys.contains_key(&image.logical) {
                    master.execute("INSERT INTO __master_databases(name, create_date, compatibility_level) VALUES (?1,?2,?3)",
                        params![image.name,now,level]).map_err(failure)?;
                }
                let count = master
                    .execute(
                        "INSERT INTO __master_storage(database_id, storage_key)
                    SELECT database_id, ?1 FROM __master_databases WHERE name=?2 COLLATE SQL_Latin1_General_CP1_CI_AS
                    ON CONFLICT(database_id) DO UPDATE SET storage_key=excluded.storage_key",
                        params![image.storage, image.name],
                    )
                    .map_err(failure)?;
                self.record_collation(master, &image.name, image.collation)?;
                if count != 1 {
                    return Err(SqlError::internal("Missing replication target"));
                }
            }
            sync_databases_cache(master, &self.list_databases_from(master)?)?;
            // Durable images precede the single catalog commit. A crash before
            // commit can leave an unreferenced image, never a partial mapping.
            if let StorageMode::Directory(dir) = &self.mode {
                for image in images.iter_mut() {
                    let file = image
                        .file
                        .take()
                        .ok_or_else(|| SqlError::internal("Missing staged image"))?;
                    file.publish(&dir.join(format!("{}.db", image.storage)))?;
                }
            }
            Ok(())
        })?;
        for image in images {
            let key = &image.logical;
            if let Some(old) = keys.insert(key.clone(), image.storage.clone()) {
                self.mem_anchors.lock().remove(&old);
            }
            self.initialized_dbs.lock().remove(key);
            self.db_catalog_caches.write().remove(key);
            self.sequences.forget_database(key);
            self.log_backup_watermarks.write().remove(key);
            self.clear_query_store(key);
            self.bump_db_schema_version(key);
        }
        self.db_catalog_version.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}
