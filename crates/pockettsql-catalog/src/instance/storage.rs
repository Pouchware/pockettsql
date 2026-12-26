use super::backup_file::StagedFile;
use super::*;

fn stored_position(seq: u64) -> Result<i64, SqlError> {
    i64::try_from(seq).map_err(|_| SqlError::internal("Archive sequence exceeds storage range"))
}

fn restore_position(conn: &Connection) -> Result<u64, SqlError> {
    conn.query_row("SELECT archive_seq FROM __sys_restore_position WHERE id=1", [], |r| r.get::<_, i64>(0))
        .and_then(|seq| u64::try_from(seq).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, seq)))
        .map_err(|e| SqlError::internal(format!("Missing or invalid backup archive position: {e}")))
}

impl Instance {
    pub fn advance_restore_position(conn: &Connection, seq: u64) -> Result<(), SqlError> {
        let changed = conn.execute(
            "UPDATE __sys_restore_position SET archive_seq=?1 WHERE id=1 AND archive_seq<?1", [stored_position(seq)?],
        ).map_err(|e| SqlError::internal(format!("Restore position update failed: {e}")))?;
        if changed != 1 {
            return Err(SqlError::internal("Invalid restore sequence"));
        }
        Ok(())
    }

    // VACUUM INTO and SQLite Backup copy only main. Validate the actual
    // snapshot, not a separate catalog read that can race concurrent DDL.
    pub(super) fn require_single_file_snapshot(conn: &Connection) -> Result<(), SqlError> {
        if !Self::catalog_filegroups(conn)?.is_empty() {
            return Err(SqlError::internal(
                "Single-file backup and restore do not support secondary filegroups.",
            ));
        }
        Ok(())
    }

    pub fn backup_database(&self, db_name: &str, dest_path: &str) -> Result<(), SqlError> {
        let canonical = self
            .resolve_database_name(db_name)?
            .ok_or_else(|| SqlError::database_not_found(db_name))?;
        let _pin = self.pin_database(&canonical)?;
        let dest = self.backup_destination(dest_path)?;
        let snapshot = StagedFile::new(&dest)?;
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(canonical.clone(), "sa")));
        let conn = self.open_raw_db(&canonical, rt)?;
        let backup_ts_ms = chrono::Utc::now().timestamp_millis();
        let archive = self.wal_archiver();
        let position = archive.position()?;
        let path = snapshot.path().to_str()
            .ok_or_else(|| SqlError::internal("Backup path is not UTF-8"))?;
        conn.execute("VACUUM INTO ?1", params![path])
            .map_err(|e| SqlError::internal(format!("Backup failed: {e}")))?;
        if archive.position()? != position {
            return Err(SqlError::internal("WAL advanced during backup. Retry the snapshot."));
        }
        // Write metadata only to the private snapshot. Concurrent backups must
        // never overwrite one another's cutoffs on the live database.
        let encrypted_snapshot = {
            let copy = Connection::open_with_flags(snapshot.path(), OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(|e| SqlError::internal(format!("Open backup snapshot failed: {e}")))?;
            Self::require_single_file_snapshot(&copy)?;
            copy.execute_batch("CREATE TABLE IF NOT EXISTS __sys_restore_position (
                id INTEGER PRIMARY KEY CHECK(id=1), archive_seq INTEGER NOT NULL CHECK(archive_seq>=0)
            )").map_err(|e| SqlError::internal(format!("Backup position schema failed: {e}")))?;
            copy.execute("INSERT OR REPLACE INTO __sys_restore_position VALUES (1, ?1)", [stored_position(position)?])
                .and_then(|_| copy.execute(
                    "INSERT OR REPLACE INTO __sys_backup_meta (id, backup_ts_utc_ms) VALUES (1, ?1)",
                    params![backup_ts_ms],
                )).map_err(|e| SqlError::internal(format!("Backup metadata update failed: {e}")))?;
            crate::tde::is_database_encrypted(&copy)?
        };
        if encrypted_snapshot {
            let mk = self.tde_master_key().ok_or_else(|| {
                SqlError::new(
                    33111,
                    16,
                    1,
                    "TDE database encryption is ON, but no --tde-master-key is configured on server.",
                )
            })?;
            let plain_bytes = fs::read(snapshot.path())
                .map_err(|e| SqlError::internal(format!("Read temporary backup failed: {e}")))?;
            let enc_bytes = crate::tde::encrypt_tde_bytes(&mk, &plain_bytes)?;
            let encrypted = StagedFile::new(&dest)?;
            encrypted.write(&enc_bytes)?;
            encrypted.publish(&dest)
        } else {
            snapshot.publish(&dest)
        }
    }

    pub fn restore_database(
        &self,
        db_name: &str,
        src_path: &str,
        replace: bool,
    ) -> Result<(), SqlError> {
        let _ = self.restore_database_with_ts(db_name, src_path, replace)?;
        Ok(())
    }

    pub fn restore_database_with_ts(
        &self,
        db_name: &str,
        src_path: &str,
        replace: bool,
    ) -> Result<i64, SqlError> {
        let _restore = self.acquire_restore()?;
        let (ts, _) = self.restore_snapshot(db_name, src_path, replace, None)?;
        self.finish_restore(db_name, true)?;
        Ok(ts)
    }

    pub fn restore_snapshot(
        &self,
        db_name: &str,
        src_path: &str,
        replace: bool,
        stop_at_ms: Option<i64>,
    ) -> Result<(i64, u64), SqlError> {
        if matches!(
            db_name.to_ascii_lowercase().as_str(),
            "master" | "tempdb" | "model" | "msdb"
        ) {
            return Err(SqlError::internal(format!(
                "Cannot restore system database '{db_name}' in-place."
            )));
        }
        let policy = self.file_io_policy.read().clone();
        let src = resolve_sandboxed_path(
            policy.backup_dir.as_deref(),
            src_path,
            policy.allow_file_io,
            false,
        )?;
        let mut temp_plain_file = None;
        let open_path = {
            let mut prefix = [0u8; 8];
            let is_tde = fs::File::open(&src)
                .and_then(|mut f| {
                    use std::io::Read;
                    f.read_exact(&mut prefix)
                })
                .map(|_| &prefix == crate::tde::TDE_MAGIC)
                .unwrap_or(false);
            if is_tde {
                let enc = fs::read(&src).map_err(|e| {
                    SqlError::new(3201, 16, 1, format!("Cannot open backup device '{src_path}': {e}"))
                })?;
                let mk = self.tde_master_key();
                let plain = crate::tde::decrypt_tde_bytes(mk.as_deref(), &enc)?;
                let tmp = StagedFile::new(&std::env::temp_dir().join("restore.db"))?;
                tmp.write(&plain)?;
                let path = tmp.path().to_path_buf();
                temp_plain_file = Some(tmp);
                path
            } else {
                src
            }
        };
        let restore_res = (|| -> Result<(i64, u64), SqlError> {
            let src_conn =
                Connection::open_with_flags(&open_path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(
                    |e| {
                        SqlError::new(
                            3201,
                            16,
                            1,
                            format!("Cannot open backup device '{src_path}': {e}"),
                        )
                    },
                )?;
            let src_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(db_name, "sa")));
            register_sqlite_extensions(&src_conn, src_rt).map_err(|e| {
                SqlError::internal(format!("Failed to initialize backup connection: {e}"))
            })?;
            // Keep validation and the SQLite backup reader on one snapshot.
            let src_conn = src_conn.unchecked_transaction()
                .map_err(|e| SqlError::internal(format!("Open restore snapshot failed: {e}")))?;
            Self::require_single_file_snapshot(&src_conn)?;
            let integrity: String = src_conn
                .query_row("PRAGMA quick_check", [], |r| r.get(0))
                .map_err(|e| SqlError::internal(format!("Backup integrity check failed: {e}")))?;
            if !integrity.eq_ignore_ascii_case("ok") {
                return Err(SqlError::new(
                    3241,
                    16,
                    1,
                    format!("Backup file '{src_path}' failed integrity verification: {integrity}"),
                ));
            }

            let backup_ts_ms: i64 = src_conn.query_row(
                "SELECT backup_ts_utc_ms FROM __sys_backup_meta WHERE id=1 AND backup_ts_utc_ms>0",
                [], |r| r.get(0),
            ).map_err(|e| SqlError::internal(format!("Invalid full backup metadata: {e}")))?;
            let position = if stop_at_ms.is_some() {
                let seq = restore_position(&src_conn)?;
                if stop_at_ms.is_some_and(|stop| stop < backup_ts_ms)
                    || seq > self.wal_archiver().position()? {
                    return Err(SqlError::internal("Backup outside requested recovery range"));
                }
                seq
            } else {
                0
            };

            self.install_snapshot(db_name, &src_conn, replace)?;
            Ok((backup_ts_ms, position))
        })();
        drop(temp_plain_file);
        restore_res
    }

    // Caller holds acquire_restore through recovery or transition to NORECOVERY.
    fn install_snapshot(&self, db_name: &str, src_conn: &Connection, replace: bool) -> Result<(), SqlError> {
        let existing = self.resolve_database_name(db_name)?;
        if existing.is_some() && !replace {
            return Err(SqlError::new(
                3159,
                16,
                1,
                format!(
                    "Database '{db_name}' already exists. Specify WITH REPLACE to overwrite it."
                ),
            ));
        }
        let canonical = if let Some(name) = existing {
            name
        } else {
            self.create_database(db_name)?;
            db_name.to_string()
        };
        self.mark_restore_in_progress(&canonical)?;
        self.write_coordinator.close_db(&canonical);
        self.evict_checkpoint_conn(&canonical);
        let _guard = self.catalog_lock.lock();
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(canonical.clone(), "sa")));
        let mut dst_conn = self.open_raw_db(&canonical, rt)?;
        {
            let backup = rusqlite::backup::Backup::new(src_conn, &mut dst_conn)
                .map_err(|e| SqlError::internal(format!("Restore init failed: {e}")))?;
            backup
                .run_to_completion(256, Duration::from_millis(5), None)
                .map_err(|e| SqlError::internal(format!("Restore copy failed: {e}")))?;
        }
        let key = canonical.to_ascii_lowercase();
        let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
        let master = self.open_internal_master_db()?;
        self.record_collation(&master, &canonical, stored_database_collation(&dst_conn)?)?;
        let dbs = self.list_databases_from(&master)?;
        *self.databases_cache.write() = Some((ver, dbs.clone()));
        sync_databases_cache(&dst_conn, &dbs)?;
        self.initialized_dbs.lock().insert(key.clone(), ver);
        self.synced_servers_dbs.lock().remove(&key);
        self.clear_query_store(&canonical);
        self.bump_db_schema_version(&canonical);
        Ok(())
    }

    pub fn backup_log(&self, db_name: &str, dest_path: &str) -> Result<usize, SqlError> {
        let canonical = self
            .resolve_database_name(db_name)?
            .ok_or_else(|| SqlError::database_not_found(db_name))?;
        let _pin = self.pin_database(&canonical)?;
        let dest = self.backup_destination(dest_path)?;
        let mut watermarks = self.log_backup_watermarks.write();
        let key = canonical.to_ascii_lowercase();
        let after_seq = *watermarks.get(&key).unwrap_or(&0);
        let entries = self.wal_archiver().entries_after_seq(&canonical, after_seq)?;
        let max_seq = entries.iter().map(|e| e.seq).max().unwrap_or(after_seq);
        let count = entries.len();
        let payload = serde_json::to_vec(&crate::replication::LogBackup {
            database: canonical,
            from_seq: after_seq,
            to_seq: max_seq,
            entries,
        }).map_err(|e| SqlError::internal(format!("Serialize log backup failed: {e}")))?;
        let staged = StagedFile::new(&dest)?;
        staged.write(&payload)?;
        staged.publish(&dest)?;
        watermarks.insert(key, max_seq);
        Ok(count)
    }

    pub fn read_log_backup(
        &self,
        db_name: &str,
        src_path: &str,
        stop_at_ms: Option<i64>,
    ) -> Result<Vec<crate::replication::WalEntry>, SqlError> {
        let canonical = self
            .resolve_database_name(db_name)?
            .unwrap_or_else(|| db_name.to_string());
        self.check_restore_ready(&canonical)?;
        if !self.is_database_restoring(&canonical) {
            return Err(SqlError::new(
                3117,
                16,
                1,
                "The log or differential backup cannot be restored because no files are ready to rollforward.",
            ));
        }
        let policy = self.file_io_policy.read().clone();
        let src = resolve_sandboxed_path(
            policy.backup_dir.as_deref(),
            src_path,
            policy.allow_file_io,
            false,
        )?;
        let raw = fs::read_to_string(&src).map_err(|e| {
            SqlError::new(3201, 16, 1, format!("Cannot open backup device '{src_path}': {e}"))
        })?;
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(canonical.clone(), "sa")));
        let conn = self.open_raw_db(&canonical, rt)?;
        crate::replication::LogBackup::decode(&raw, &canonical, restore_position(&conn)?, stop_at_ms)
    }

    pub fn checkpoint_all_dbs(&self) -> usize {
        self.checkpoint_report().0
    }

    /// Shutdown is best effort. A busy reader leaves a recoverable WAL on
    /// disk and must not be reported as a successful truncation.
    pub fn checkpoint_report(&self) -> (usize, Vec<SqlError>) {
        let StorageMode::Directory(dir) = &self.mode else {
            return (0, Vec::new());
        };
        self.write_coordinator.shutdown_all();
        self.clear_checkpoint_conns();
        let dbs = match self.list_databases() {
            Ok(dbs) => dbs,
            Err(e) => return (0, vec![e]),
        };
        let mut count = 0;
        let mut failures = Vec::new();
        for (_, name, ..) in dbs {
            // Skip lazy system databases (e.g. untouched `msdb`/`model`/`tempdb`) that have no file on disk.
            if let Some(safe) = self.storage_key(&name)
                && !dir.join(format!("{safe}.db")).exists()
            {
                continue;
            }
            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(name.clone(), "sa")));
            let result = self.pin_database(&name).and_then(|_pin| {
                let _guard = self.catalog_lock.lock();
                let conn = self.open_raw_db(&name, rt)?;
                let _ = conn.busy_timeout(Duration::from_secs(1));
                let _ = self.sequences.save(&name.to_ascii_lowercase(), &conn, true);
                let busy = conn.busy_timeout(Duration::ZERO)
                    .and_then(|()| conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get::<_, i64>(0)))
                    .map_err(|e| SqlError::internal(format!("Checkpoint failed for '{name}': {e}")))?;
                if busy != 0 {
                    return Err(SqlError::internal(format!("Checkpoint busy for '{name}', WAL retained")));
                }
                Ok(())
            });
            match result {
                Ok(()) => count += 1,
                Err(e) => failures.push(e),
            }
        }
        (count, failures)
    }

    /// Epoch-gated non-blocking `PASSIVE` WAL checkpoint for Directory databases whose write epoch
    /// advanced since `last_epochs`. Reuses one persistent lightweight checkpoint `Connection` per
    /// DB (no UDF registration, `mmap_size = 0`, `cache_size = -64`, `journal_size_limit = 64 MiB`,
    /// `synchronous` matching `StorageConfig`) and coordinates reader snapshot expiry + writer-side
    /// wrap catch-up whenever WAL frames exceed `WAL_SOFT_CAP_FRAMES`.
    pub fn passive_checkpoint_dirty_dbs(&self, last_epochs: &mut HashMap<String, u64>) -> usize {
        if !matches!(self.mode, StorageMode::Directory(_)) {
            return 0;
        }
        let dirty: Vec<(String, u64)> = {
            let guard = self.db_write_epochs.read();
            guard
                .iter()
                .filter_map(|(k, v)| {
                    let cur = v.current.load(Ordering::Acquire);
                    let prev = last_epochs
                        .get(k)
                        .copied()
                        .unwrap_or_else(|| v.checkpointed.load(Ordering::Acquire));
                    (cur > prev).then(|| (k.clone(), cur))
                })
                .collect()
        };
        if dirty.is_empty() {
            return 0;
        }
        // Skip this tick if a DDL / TDE / backup-restore operation holds `catalog_lock`
        // so background PASSIVE checkpoints never race with `PRAGMA journal_mode = DELETE`.
        let Some(_cat_guard) = self.catalog_lock.try_lock() else {
            return 0;
        };
        let mut count = 0usize;
        let mut conns = self.checkpoint_conns.lock();
        for (name, epoch) in dirty {
            let Some(path) = self.parallel_read_db_path(&name) else {
                conns.remove(&name);
                continue;
            };
            let conn = match conns.entry(name.clone()) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    let Ok(c) = Connection::open_with_flags(
                        &path,
                        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    ) else {
                        continue;
                    };
                    unsafe {
                        let _ = rusqlite::ffi::sqlite3_db_config(
                            c.handle(),
                            rusqlite::ffi::SQLITE_DBCONFIG_LOOKASIDE,
                            std::ptr::null_mut::<std::ffi::c_void>(),
                            0 as std::ffi::c_int,
                            0 as std::ffi::c_int,
                        );
                    }
                    c.set_prepared_statement_cache_capacity(0);
                    // Use `synchronous = NORMAL` on the background checkpointer: WAL frames
                    // are still fsynced on every commit by `WriteCoordinator` (`FULL`), and
                    // SQLite's PASSIVE checkpoint still fsyncs the DB file before resetting
                    // the WAL — without paying double-fsync latency every 100 ms tick.
                    let pragmas = format!(
                        "PRAGMA synchronous = NORMAL; PRAGMA journal_size_limit = {}; PRAGMA cache_size = -64; PRAGMA mmap_size = 0; PRAGMA busy_timeout = 0;",
                        crate::writer::WAL_JOURNAL_SIZE_LIMIT_BYTES
                    );
                    if c.execute_batch(&pragmas).is_err() {
                        continue;
                    }
                    v.insert(c)
                }
            };
            let mut log_frames: std::ffi::c_int = 0;
            let mut ckpt_frames: std::ffi::c_int = 0;
            let rc = unsafe {
                rusqlite::ffi::sqlite3_wal_checkpoint_v2(
                    conn.handle(),
                    c"main".as_ptr(),
                    rusqlite::ffi::SQLITE_CHECKPOINT_PASSIVE,
                    &mut log_frames,
                    &mut ckpt_frames,
                )
            };
            if rc != rusqlite::ffi::SQLITE_OK && rc != rusqlite::ffi::SQLITE_BUSY {
                conns.remove(&name);
                continue;
            }
            if log_frames >= crate::writer::WAL_SOFT_CAP_FRAMES && ckpt_frames < log_frames {
                self.wal_reset_epoch.fetch_add(1, Ordering::Release);
                // Only ask WriteCoordinator for a quick between-batch wrap once the
                // background checkpointer has already backfilled almost all frames
                // (<= 1,024 trailing frames left, <5 ms) or as a hard backstop at 2x
                // soft cap (~128 MiB). Never stall the writer thread to copy 16k frames.
                let remaining = log_frames - ckpt_frames;
                if remaining <= 1_024 || log_frames >= crate::writer::WAL_SOFT_CAP_FRAMES * 2 {
                    self.write_coordinator.request_wal_wrap(&name);
                }
            }
            if rc == rusqlite::ffi::SQLITE_OK && log_frames >= 0 && ckpt_frames >= log_frames {
                last_epochs.insert(name.clone(), epoch);
                if let Some(entry) = self.db_write_epochs.read().get(&name) {
                    entry.checkpointed.fetch_max(epoch, Ordering::Release);
                }
            }
            if ckpt_frames > 0 {
                count += 1;
            }
        }
        count
    }

    pub fn total_disk_bytes(&self) -> u64 {
        let StorageMode::Directory(dir) = &self.mode else {
            return 0;
        };
        let Ok(entries) = fs::read_dir(dir) else {
            return 0;
        };
        let mut total = 0u64;
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && let Ok(meta) = entry.metadata()
            {
                total = total.saturating_add(meta.len());
            }
        }
        total
    }

    pub fn export_user_db_snapshots(&self) -> Result<Vec<(String, Vec<u8>)>, SqlError> {
        let dbs = self.list_databases()?;
        let mut out = Vec::new();
        for (_, name, ..) in dbs {
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "master" | "tempdb" | "model" | "msdb"
            ) {
                continue;
            }
            let _pin = self.pin_database(&name)?;
            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(name.clone(), "sa")));
            let conn = self.open_raw_db(&name, rt)?;
            let tmp = StagedFile::new(&std::env::temp_dir().join("export.db"))?;
            let path = tmp.path().to_str().ok_or_else(|| SqlError::internal("Invalid snapshot path"))?;
            conn.execute("VACUUM INTO ?1", [path])
                .map_err(|e| SqlError::internal(format!("Snapshot export failed: {e}")))?;
            let copy = Connection::open_with_flags(tmp.path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|e| SqlError::internal(format!("Snapshot open failed: {e}")))?;
            Self::require_single_file_snapshot(&copy)?;
            if crate::tde::is_database_encrypted(&copy)? {
                return Err(SqlError::internal("Encrypted database replication snapshots are unsupported"));
            }
            let bytes = fs::read(tmp.path())
                .map_err(|e| SqlError::internal(format!("Snapshot read failed: {e}")))?;
            out.push((name, bytes));
        }
        Ok(out)
    }
}
