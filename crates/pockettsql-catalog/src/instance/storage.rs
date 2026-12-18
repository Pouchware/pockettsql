use super::*;

impl Instance {
    pub fn backup_database(&self, db_name: &str, dest_path: &str) -> Result<(), SqlError> {
        let canonical = self
            .resolve_database_name(db_name)?
            .ok_or_else(|| SqlError::database_not_found(db_name))?;
        let policy = self.file_io_policy.read().clone();
        let dest = resolve_sandboxed_path(
            policy.backup_dir.as_deref(),
            dest_path,
            policy.allow_file_io,
            true,
        )?;
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| SqlError::internal(format!("Cannot create backup directory: {e}")))?;
        }
        if dest.exists() {
            let _ = fs::remove_file(&dest);
        }
        let dest_str = dest.to_string_lossy().into_owned();
        let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(canonical.clone(), "sa")));
        let conn = self.open_raw_db(&canonical, rt)?;
        let backup_ts_ms = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT OR REPLACE INTO __sys_backup_meta (id, backup_ts_utc_ms) VALUES (1, ?1)",
            params![backup_ts_ms],
        )
        .map_err(|e| SqlError::internal(format!("Backup metadata update failed: {e}")))?;
        if crate::tde::is_database_encrypted(&conn)? {
            let mk = self.tde_master_key().ok_or_else(|| {
                SqlError::new(
                    33111,
                    16,
                    1,
                    "TDE database encryption is ON, but no --tde-master-key is configured on server.",
                )
            })?;
            let tmp_path = dest.with_extension(format!("tmp_{}.sqlite", Uuid::new_v4().simple()));
            let tmp_str = tmp_path.to_string_lossy().into_owned();
            conn.execute("VACUUM INTO ?1", params![tmp_str])
                .map_err(|e| SqlError::internal(format!("Backup failed: {e}")))?;
            let plain_bytes = fs::read(&tmp_path).map_err(|e| {
                let _ = fs::remove_file(&tmp_path);
                SqlError::internal(format!("Read temporary backup failed: {e}"))
            })?;
            let _ = fs::remove_file(&tmp_path);
            let enc_bytes = crate::tde::encrypt_tde_bytes(&mk, &plain_bytes)?;
            fs::write(&dest, enc_bytes)
                .map_err(|e| SqlError::internal(format!("Write encrypted backup failed: {e}")))?;
        } else {
            conn.execute("VACUUM INTO ?1", params![dest_str])
                .map_err(|e| SqlError::internal(format!("Backup failed: {e}")))?;
        }
        Ok(())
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
        let mut temp_plain_file: Option<PathBuf> = None;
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
                let tmp = std::env::temp_dir().join(format!(
                    "pockettsql_tde_restore_{}.db",
                    Uuid::new_v4().simple()
                ));
                fs::write(&tmp, plain)
                    .map_err(|e| SqlError::internal(format!("Failed writing decrypted backup: {e}")))?;
                temp_plain_file = Some(tmp.clone());
                tmp
            } else {
                src
            }
        };
        let restore_res = (|| -> Result<i64, SqlError> {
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

            self.write_coordinator.close_db(&canonical);
            let _guard = self.catalog_lock.lock();
            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(canonical.clone(), "sa")));
            let mut dst_conn = self.open_raw_db(&canonical, rt)?;
            {
                let backup = rusqlite::backup::Backup::new(&src_conn, &mut dst_conn)
                    .map_err(|e| SqlError::internal(format!("Restore init failed: {e}")))?;
                backup
                    .run_to_completion(256, Duration::from_millis(5), None)
                    .map_err(|e| SqlError::internal(format!("Restore copy failed: {e}")))?;
            }
            let backup_ts_ms: i64 = dst_conn
                .query_row(
                    "SELECT COALESCE((SELECT backup_ts_utc_ms FROM __sys_backup_meta WHERE id = 1), 0)",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let key = canonical.to_ascii_lowercase();
            let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
            let dbs = self.list_databases()?;
            sync_databases_cache(&dst_conn, &dbs)?;
            self.initialized_dbs.lock().insert(key, ver);
            self.clear_query_store(&canonical);
            self.bump_db_schema_version(&canonical);
            Ok(backup_ts_ms)
        })();
        if let Some(tmp) = temp_plain_file {
            let _ = fs::remove_file(tmp);
        }
        restore_res
    }

    pub fn backup_log(&self, db_name: &str, dest_path: &str) -> Result<usize, SqlError> {
        let canonical = self
            .resolve_database_name(db_name)?
            .ok_or_else(|| SqlError::database_not_found(db_name))?;
        let policy = self.file_io_policy.read().clone();
        let dest = resolve_sandboxed_path(
            policy.backup_dir.as_deref(),
            dest_path,
            policy.allow_file_io,
            true,
        )?;
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|e| SqlError::internal(format!("Cannot create log backup directory: {e}")))?;
        }
        let key = canonical.to_ascii_lowercase();
        let after_seq = *self.log_backup_watermarks.read().get(&key).unwrap_or(&0);
        let entries = self.wal_archiver().entries_after_seq(&canonical, after_seq)?;
        let max_seq = entries.iter().map(|e| e.seq).max().unwrap_or(after_seq);
        let count = entries.len();
        let json_entries: Vec<serde_json::Value> = entries
            .iter()
            .map(|e| {
                serde_json::json!({
                    "seq": e.seq,
                    "ts_utc_ms": e.ts_utc_ms,
                    "db": e.db,
                    "sql": e.sql,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "database": canonical,
            "from_seq": after_seq,
            "to_seq": max_seq,
            "entries": json_entries,
        })
        .to_string();
        fs::write(&dest, payload)
            .map_err(|e| SqlError::internal(format!("Write log backup failed: {e}")))?;
        self.log_backup_watermarks.write().insert(key, max_seq);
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
        let val: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
            SqlError::internal(format!("Invalid transaction log backup '{src_path}': {e}"))
        })?;
        let mut out = Vec::new();
        if let Some(arr) = val.get("entries").and_then(|x| x.as_array()) {
            for item in arr {
                let ts = item.get("ts_utc_ms").and_then(|x| x.as_i64()).unwrap_or(0);
                if let Some(limit) = stop_at_ms
                    && ts > limit
                {
                    continue;
                }
                let seq = item.get("seq").and_then(|x| x.as_u64()).unwrap_or(0);
                let db = item
                    .get("db")
                    .and_then(|x| x.as_str())
                    .unwrap_or(&canonical)
                    .to_string();
                let sql = item
                    .get("sql")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                out.push(crate::replication::WalEntry {
                    seq,
                    ts_utc_ms: ts,
                    db,
                    sql,
                });
            }
        }
        out.sort_by_key(|e| (e.seq, e.ts_utc_ms));
        Ok(out)
    }

    pub fn checkpoint_all_dbs(&self) -> usize {
        if !matches!(self.mode, StorageMode::Directory(_)) {
            return 0;
        }
        self.write_coordinator.shutdown_all();
        let Ok(dbs) = self.list_databases() else {
            return 0;
        };
        let mut count = 0usize;
        for (_, name, _, _) in dbs {
            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(name.clone(), "sa")));
            if let Ok(conn) = self.open_raw_db(&name, rt)
                && conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").is_ok()
            {
                count += 1;
            }
        }
        count
    }

    /// Epoch-gated non-blocking `PASSIVE` WAL checkpoint for Directory databases whose write epoch
    /// advanced since `last_epochs`. Promotes hot WAL pages into the lock-free `mmap` main `.db`
    /// B-tree without shutting down `WriteCoordinator` or stalling active readers/writers.
    pub fn passive_checkpoint_dirty_dbs(&self, last_epochs: &mut HashMap<String, u64>) -> usize {
        if !matches!(self.mode, StorageMode::Directory(_)) {
            return 0;
        }
        let dirty: Vec<(String, u64)> = {
            let guard = self.db_write_epochs.read();
            guard
                .iter()
                .filter_map(|(k, v)| {
                    let cur = v.load(Ordering::Acquire);
                    let prev = last_epochs.get(k).copied().unwrap_or(0);
                    (cur > prev).then(|| (k.clone(), cur))
                })
                .collect()
        };
        if dirty.is_empty() {
            return 0;
        }
        let StorageMode::Directory(dir) = &self.mode else {
            return 0;
        };
        // Skip this tick if a DDL / TDE / backup-restore operation holds `catalog_lock`
        // so background PASSIVE checkpoints never race with `PRAGMA journal_mode = DELETE`.
        let Some(_cat_guard) = self.catalog_lock.try_lock() else {
            return 0;
        };
        let mut count = 0usize;
        for (name, epoch) in dirty {
            let path = dir.join(format!("{}.db", name.to_ascii_lowercase()));
            if !path.exists() || crate::aes_vfs::is_registered_encrypted_path(&path) {
                continue;
            }
            if let Ok(conn) = Connection::open(&path)
                && conn.execute_batch("PRAGMA busy_timeout = 0;").is_ok()
                && let Ok((busy, log_frames, checkpointed)) = conn.query_row(
                    "PRAGMA wal_checkpoint(PASSIVE);",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                )
            {
                if busy == 0 && checkpointed >= log_frames {
                    last_epochs.insert(name, epoch);
                }
                if checkpointed > 0 {
                    count += 1;
                }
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
        for (_, name, _, _) in dbs {
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "master" | "tempdb" | "model" | "msdb"
            ) {
                continue;
            }
            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(name.clone(), "sa")));
            let conn = self.open_raw_db(&name, rt)?;
            let tmp = std::env::temp_dir().join(format!(
                "pockettsql_snap_out_{}_{}.db",
                sanitize_db_filename(&name),
                Uuid::new_v4().simple()
            ));
            let tmp_str = tmp.to_string_lossy().into_owned();
            let res = (|| -> Result<Vec<u8>, SqlError> {
                conn.execute("VACUUM INTO ?1", params![tmp_str])
                    .map_err(|e| SqlError::internal(format!("Snapshot export failed: {e}")))?;
                fs::read(&tmp)
                    .map_err(|e| SqlError::internal(format!("Snapshot read failed: {e}")))
            })();
            let _ = fs::remove_file(&tmp);
            out.push((name, res?));
        }
        Ok(out)
    }

    pub fn restore_user_db_snapshot_bytes(&self, db_name: &str, bytes: &[u8]) -> Result<(), SqlError> {
        if matches!(
            db_name.to_ascii_lowercase().as_str(),
            "master" | "tempdb" | "model" | "msdb"
        ) {
            return Ok(());
        }
        let tmp = std::env::temp_dir().join(format!(
            "pockettsql_snap_in_{}_{}.db",
            sanitize_db_filename(db_name),
            Uuid::new_v4().simple()
        ));
        fs::write(&tmp, bytes)
            .map_err(|e| SqlError::internal(format!("Snapshot temp write failed: {e}")))?;
        let res = (|| -> Result<(), SqlError> {
            let src_conn = Connection::open_with_flags(&tmp, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|e| SqlError::internal(format!("Snapshot open failed: {e}")))?;
            let src_rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(db_name, "sa")));
            register_sqlite_extensions(&src_conn, src_rt)
                .map_err(|e| SqlError::internal(format!("Snapshot init failed: {e}")))?;
            let integrity: String = src_conn
                .query_row("PRAGMA quick_check", [], |r| r.get(0))
                .map_err(|e| SqlError::internal(format!("Snapshot check failed: {e}")))?;
            if !integrity.eq_ignore_ascii_case("ok") {
                return Err(SqlError::internal(format!(
                    "Snapshot integrity failure: {integrity}"
                )));
            }
            let existing = self.resolve_database_name(db_name)?;
            let canonical = if let Some(name) = existing {
                name
            } else {
                self.create_database(db_name)?;
                db_name.to_string()
            };
            self.write_coordinator.close_db(&canonical);
            let _guard = self.catalog_lock.lock();
            let rt = Arc::new(RwLock::new(SessionRuntimeInfo::new(canonical.clone(), "sa")));
            let mut dst_conn = self.open_raw_db(&canonical, rt)?;
            {
                let backup = rusqlite::backup::Backup::new(&src_conn, &mut dst_conn)
                    .map_err(|e| SqlError::internal(format!("Snapshot copy init failed: {e}")))?;
                backup
                    .run_to_completion(256, Duration::from_millis(5), None)
                    .map_err(|e| SqlError::internal(format!("Snapshot copy failed: {e}")))?;
            }
            let key = canonical.to_ascii_lowercase();
            let ver = self.db_catalog_version.fetch_add(1, Ordering::AcqRel) + 1;
            let dbs = self.list_databases()?;
            sync_databases_cache(&dst_conn, &dbs)?;
            self.initialized_dbs.lock().insert(key, ver);
            Ok(())
        })();
        let _ = fs::remove_file(&tmp);
        res
    }
}

